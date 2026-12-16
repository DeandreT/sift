//! One dedicated no-retry publisher per lane. The blocking coordinator owns
//! the spool and journal; Tokio workers never wait on disk or a UI response.
use std::future::Future;
use std::time::Duration;

use azservicebus::ServiceBusMessage;
use sift_mgmt::EntityStatus;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::{ConnectionPurpose, SbRuntime, SharedState, get_entity};
use crate::bulk::{Job, StopReason};
use crate::sb_runtime::to_service_bus_message;
use crate::{EntityInfo, EntityPath};

const STALE: StopReason = StopReason::Unavailable;

impl Job {
    pub(super) async fn start(self: Box<Self>, state: &SharedState) {
        self.start_with(state, Self::launch).await;
    }

    pub(super) async fn start_with(
        self: Box<Self>,
        state: &SharedState,
        launch: impl FnOnce(Box<Self>, &super::NamespaceState),
    ) {
        let guard = state.lock().await;
        let Some(entry) = guard
            .namespaces
            .get(&self.route.ns)
            .filter(|entry| entry.generation == self.route.generation)
        else {
            self.finish(Some(STALE));
            return;
        };
        if entry.mgmt.is_none() {
            let Some(proof) = &entry.scope_verification else {
                self.finish(Some(STALE));
                return;
            };
            if self.plan.groups().iter().any(|group| {
                entry.conn.scope.as_ref() != Some(&group.path)
                    || proof.requires_session && group.missing_session
            }) {
                self.finish(Some(STALE));
                return;
            }
        }
        launch(self, entry);
    }

    fn launch(self: Box<Self>, entry: &super::NamespaceState) {
        let connection = entry.conn.clone();
        let mgmt = entry.mgmt.clone();
        let retired = entry.lock_actions.clone();
        tokio::spawn(async move {
            let deadline = Duration::from_millis(self.plan.limits.timeout_ms);
            let prepare = async {
                for group in self.plan.groups() {
                    connection.check_scope(&group.path).map_err(|_| STALE)?;
                    if let Some(client) = &mgmt {
                        let entity = get_entity(client, &group.path).await.map_err(|_| STALE)?;
                        if entity.path() != group.path
                            || !matches!(
                                entity.status(),
                                Some(EntityStatus::Active | EntityStatus::ReceiveDisabled)
                            )
                            || group.missing_session
                                && matches!(entity, EntityInfo::Queue(q) if q.properties.requires_session)
                        {
                            return Err(STALE);
                        }
                    }
                }
                let mut lanes = Vec::new();
                for _ in 0..self.plan.limits.workers {
                    let mut runtime = connection
                        .connect(ConnectionPurpose::Publish)
                        .await
                        .map_err(|_| STALE)?;
                    for target in self.plan.targets() {
                        runtime.prepare_publish(target).await.map_err(|_| STALE)?;
                    }
                    lanes.push(runtime);
                }
                Ok(lanes)
            };
            let result = tokio::select! {
                biased;
                () = self.cancel.cancelled() => Err(StopReason::Cancelled),
                () = retired.cancelled() => Err(StopReason::Retired),
                result = tokio::time::timeout(deadline, prepare) => result.unwrap_or(Err(STALE)),
            };
            match result {
                Err(reason) => self.finish(Some(reason)),
                Ok(lanes) => {
                    tokio::task::spawn_blocking(move || coordinate(*self, lanes, &retired));
                }
            }
        });
    }
}

#[cfg(test)]
mod tests;

trait Lane: Send + 'static {
    fn publish(
        &mut self,
        path: &EntityPath,
        message: ServiceBusMessage,
    ) -> impl Future<Output = bool> + Send;

    fn close(self);
}

impl Lane for SbRuntime {
    async fn publish(&mut self, path: &EntityPath, message: ServiceBusMessage) -> bool {
        self.send(path, vec![message]).await.is_ok()
    }

    fn close(mut self) {
        tokio::spawn(async move { self.shutdown().await });
    }
}

fn coordinate<L: Lane>(mut job: Job, mut lanes: Vec<L>, retired: &CancellationToken) {
    let outcome = run(&mut job, &mut lanes, retired);
    job.finish(outcome.err());
    for lane in lanes {
        lane.close();
    }
}

#[derive(PartialEq, Eq)]
enum Effect {
    Sent,
    Unknown,
    NotStarted,
}

async fn attempt<L: Lane>(
    mut lane: L,
    path: EntityPath,
    message: ServiceBusMessage,
    timeout: Duration,
    cancel: CancellationToken,
    retired: CancellationToken,
) -> (L, Effect) {
    if cancel.is_cancelled() || retired.is_cancelled() {
        return (lane, Effect::NotStarted);
    }
    let mut started = false;
    let accepted = tokio::select! {
        biased;
        () = cancel.cancelled() => false,
        () = retired.cancelled() => false,
        result = tokio::time::timeout(timeout, async {
            started = true;
            lane.publish(&path, message).await
        }) => matches!(result, Ok(true)),
    };
    let effect = if accepted {
        Effect::Sent
    } else if started {
        Effect::Unknown
    } else {
        Effect::NotStarted
    };
    (lane, effect)
}

fn active(job: &Job, retired: &CancellationToken) -> Result<(), StopReason> {
    if job.cancel.is_cancelled() {
        return Err(StopReason::Cancelled);
    }
    if retired.is_cancelled() {
        return Err(StopReason::Retired);
    }
    Ok(())
}

fn run<L: Lane>(
    job: &mut Job,
    lanes: &mut Vec<L>,
    retired: &CancellationToken,
) -> Result<(), StopReason> {
    let limits = job.plan.limits;
    let timeout = Duration::from_millis(limits.timeout_ms);
    let mut position = 0;
    while position < job.plan.rows().len() {
        active(job, retired)?;
        if !job.plan.current() {
            return Err(STALE);
        }
        let mut wave = Vec::new();
        let mut remaining = limits.in_flight;
        while wave.len() < lanes.len() && position < job.plan.rows().len() {
            let row = &job.plan.rows()[position];
            if row.error.is_some() {
                position += 1;
                continue;
            }
            if row.bytes > remaining {
                break;
            }
            remaining -= row.bytes;
            let path = job.plan.groups()[row.target].path.clone();
            let frame = job
                .plan
                .thaw(position)
                .map_err(|_| StopReason::Incomplete)?;
            let message = to_service_bus_message(&frame).map_err(|_| STALE)?;
            wave.push((position, path, message));
            position += 1;
        }
        if wave.is_empty() {
            break;
        }
        // Crash between writing intent and acknowledgement is always ambiguous.
        for (index, _, _) in &wave {
            job.mark(*index, "unknown")
                .map_err(|_| StopReason::Journal)?;
        }
        job.sync().map_err(|_| StopReason::Journal)?;
        #[cfg(test)]
        if let Some(hook) = job.after_intent {
            hook(job, retired);
        }
        job.report.not_started -= wave.len();
        job.report.unknown += wave.len();
        let mut tasks = JoinSet::new();
        for (index, path, message) in wave {
            let lane = lanes.pop().ok_or(STALE)?;
            let work = attempt(
                lane,
                path,
                message,
                timeout,
                job.cancel.clone(),
                retired.clone(),
            );
            tasks.spawn(async move { (index, work.await) });
        }
        let handle = tokio::runtime::Handle::current();
        let mut journal = Ok(());
        while let Some(result) = handle.block_on(tasks.join_next()) {
            if let Ok((index, (lane, effect))) = result {
                lanes.push(lane);
                let status = match effect {
                    Effect::Sent => {
                        job.report.sent += 1;
                        "sent"
                    }
                    Effect::NotStarted => {
                        job.report.not_started += 1;
                        "not_started"
                    }
                    Effect::Unknown => continue,
                };
                job.report.unknown -= 1;
                journal = journal.and_then(|()| job.mark(index, status));
            }
        }
        journal.map_err(|_| StopReason::Journal)?;
        job.sync().map_err(|_| StopReason::Journal)?;
        if job.report.unknown > 0 {
            return Err(StopReason::Unknown);
        }
        if job.report.not_started > 0 {
            active(job, retired)?;
        }
    }
    Ok(())
}
