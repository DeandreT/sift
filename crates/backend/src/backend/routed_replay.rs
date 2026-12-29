use std::collections::HashSet;
use std::sync::Arc;

use sift_mgmt::{EntityStatus, ManagementClient};
use tokio_util::sync::CancellationToken;

use super::{
    ConnectionPurpose, EventSink, MessagingConnection, OP_BATCH, OP_EMPTY_STREAK, OP_WAIT,
    SharedState, prepare_publish,
};
use crate::bridge::{
    BackendError, EntityInfo, EntityPath, Event, MessageSource, OpId, ReceiveMode, ReplayEntry,
    ReplayOutcome, ReplayReport, ReplaySelection,
};
use crate::replay_route::fill_unattempted;
use crate::sb_runtime::SbRuntime;
use crate::{ReplayMode, ReplayPlan, ReplayProgress, ReplayScope, ReplayTarget};

fn finish(
    source: MessageSource,
    plan: ReplayPlan,
    mut entries: Vec<ReplayEntry>,
    stopped: Option<String>,
) -> Result<ReplayReport, BackendError> {
    let stopped = match plan.scope {
        ReplayScope::Selected(selected) => {
            let reason = stopped
                .as_deref()
                .unwrap_or("Replay did not attempt this delivery.");
            fill_unattempted(&mut entries, &selected, reason);
            None
        }
        ReplayScope::All | ReplayScope::BoundedDrain(_) | ReplayScope::BoundedResubmit(_)
            if entries.is_empty() =>
        {
            if let Some(reason) = stopped {
                return Err(BackendError::new(reason));
            }
            None
        }
        ReplayScope::All | ReplayScope::BoundedDrain(_) | ReplayScope::BoundedResubmit(_) => {
            stopped
        }
    };
    Ok(ReplayReport {
        source,
        destination: plan.target.entity,
        entries,
        stopped,
    })
}

fn authorize_route(
    origin: &super::NamespaceState,
    destination: &super::NamespaceState,
    source: &MessageSource,
    plan: &ReplayPlan,
) -> Result<(), BackendError> {
    if origin.mgmt.is_some() && destination.mgmt.is_some() {
        return Ok(());
    }
    if matches!(plan.scope, ReplayScope::BoundedResubmit(_))
        && plan.source_connection == plan.target.connection
        && matches!(&source.entity, EntityPath::Queue(_))
        && origin.conn.scope.as_ref() == Some(&source.entity)
        && plan.target.entity == source.entity
    {
        return Ok(());
    }
    Err(BackendError::new(
        "Explicitly routed replay requires namespace management access.",
    ))
}

pub(super) async fn start(
    sink: &EventSink,
    state: &SharedState,
    op: OpId,
    source: MessageSource,
    plan: ReplayPlan,
    progress: ReplayProgress,
    verify_receiver: bool,
) {
    let verify_receiver = verify_receiver || !plan.patch.bodies.is_empty();
    let ns = plan.source_connection.ns;
    let cancellation = CancellationToken::new();
    let connections = async {
        validate(&source, &plan)?;
        let mut state = state.lock().await;
        let connected = |identity: crate::RouteConnection| {
            state
                .namespaces
                .get(&identity.ns)
                .filter(|connection| connection.generation == identity.generation)
        };
        let changes = || {
            BackendError::new(
                "A replay connection changed. Choose the destination and confirm again.",
            )
        };
        let origin = connected(plan.source_connection).ok_or_else(changes)?;
        let destination = connected(plan.target.connection).ok_or_else(changes)?;
        authorize_route(origin, destination, &source, &plan)?;
        let origin = (origin.sb.clone(), origin.conn.clone());
        let publisher = (destination.mgmt.clone(), destination.conn.clone());
        state.ops.insert(op, (ns, cancellation.clone()));
        state
            .replay_destinations
            .insert(op, plan.target.connection.ns);
        Ok::<_, BackendError>((origin, publisher))
    }
    .await;
    let ((held_reader, source_connection), (management, connection)) = match connections {
        Ok(connections) => connections,
        Err(error) => {
            sink.send(Event::ReplayFinished {
                op,
                ns,
                result: Err(error),
            });
            return;
        }
    };

    let (sink, state) = (sink.clone(), Arc::clone(state));
    let (worker_source, worker_plan) = (source.clone(), plan.clone());
    let worker_progress = progress.clone();
    let worker_sink = sink.clone();
    let worker = tokio::spawn(async move {
        let entity = &worker_plan.target.entity;
        let mut publisher = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled()),
            result = Box::pin(prepare_publish(prepare_destination(management.as_deref(), &connection, entity))) => result?,
        };
        let sender = publisher.sender(entity).await?;
        // The SDK's connect, receive, and disposition futures are large in
        // debug builds. Keep the routed worker's nested operation off the stack.
        let replay = DeliveryRunner {
            source: &worker_source,
            plan: &worker_plan,
            progress: &worker_progress,
        };
        let result = Box::pin(replay.run(
            held_reader.as_deref(),
            &source_connection,
            sender,
            &cancellation,
            || {
                if verify_receiver {
                    worker_sink.send(Event::LocksInvalidated {
                        req: crate::RequestId(op.0),
                        ns,
                        source: worker_source.clone(),
                    });
                }
            },
            verify_receiver,
        ))
        .await;
        tokio::spawn(async move { publisher.shutdown().await });
        result
    });

    tokio::spawn(async move {
        let stop = match worker.await {
            Ok(result) => result.err().map(|error| error.message),
            Err(error) => {
                tracing::error!(?op, %ns, panicked = error.is_panic(), "routed replay worker stopped");
                Some("Replay stopped unexpectedly.".into())
            }
        };
        let result = finish(source, plan, progress.snapshot(), stop);
        {
            let mut state = state.lock().await;
            state.ops.remove(&op);
            state.replay_destinations.remove(&op);
        }
        sink.send(Event::ReplayFinished { op, ns, result });
    });
}

async fn prepare_destination(
    management: Option<&ManagementClient>,
    connection: &MessagingConnection,
    entity: &EntityPath,
) -> Result<SbRuntime, BackendError> {
    if let Some(management) = management {
        let actual = read_destination(management, entity).await?;
        if &actual.path() != entity
            || matches!(
                actual.status(),
                Some(EntityStatus::Disabled | EntityStatus::SendDisabled)
            )
        {
            return Err(BackendError::new(
                "The chosen destination no longer matches a send-enabled queue or topic.",
            ));
        }
    }
    let mut publisher = connection.connect(ConnectionPurpose::Publish).await?;
    publisher.prepare_publish(entity).await?;
    Ok(publisher)
}

async fn read_destination(
    management: &ManagementClient,
    entity: &EntityPath,
) -> Result<EntityInfo, BackendError> {
    match entity {
        EntityPath::Queue(name) => Ok(EntityInfo::Queue(management.get_queue_once(name).await?)),
        EntityPath::Topic(name) => Ok(EntityInfo::Topic(management.get_topic_once(name).await?)),
        _ => Err(BackendError::new(
            "A replay destination must be a queue or topic.",
        )),
    }
}

fn validate(source: &MessageSource, plan: &ReplayPlan) -> Result<(), BackendError> {
    if source.replay_destination().is_none() || !ReplayTarget::valid_entity(&plan.target.entity) {
        return Err(BackendError::new(
            "Choose one queue or topic as the destination for a dead-letter source.",
        ));
    }
    match &plan.scope {
        ReplayScope::All | ReplayScope::BoundedDrain(_) | ReplayScope::BoundedResubmit(_)
            if plan.mode == ReplayMode::Copy =>
        {
            return Err(BackendError::new(
                "Copy requires a selection of held messages.",
            ));
        }
        ReplayScope::Selected(selected) => {
            let unique: HashSet<_> = selected.iter().map(|entry| &entry.lock_token).collect();
            if selected.is_empty() || unique.len() != selected.len() {
                return Err(BackendError::new(
                    "Select one or more distinct dead-letter deliveries.",
                ));
            }
        }
        ReplayScope::BoundedResubmit(_)
            if plan.target.connection != plan.source_connection
                || source.replay_destination().as_ref() != Some(&plan.target.entity) =>
        {
            return Err(BackendError::new(
                "Resubmit must use the source's default destination.",
            ));
        }
        ReplayScope::BoundedDrain(0) | ReplayScope::BoundedResubmit(0) => {
            return Err(BackendError::new("A drain requires a positive limit."));
        }
        ReplayScope::All | ReplayScope::BoundedDrain(_) | ReplayScope::BoundedResubmit(_) => {}
    }
    plan.patch
        .validate_scope(&plan.scope)
        .map_err(BackendError::new)?;
    plan.patch.validate().map_err(BackendError::new)
}

struct DeliveryRunner<'a> {
    source: &'a MessageSource,
    plan: &'a ReplayPlan,
    progress: &'a ReplayProgress,
}

impl DeliveryRunner<'_> {
    async fn run(
        &self,
        held_reader: Option<&tokio::sync::Mutex<SbRuntime>>,
        source_connection: &MessagingConnection,
        sender: &mut azservicebus::ServiceBusSender,
        cancellation: &CancellationToken,
        lost: impl Fn(),
        verify_receiver: bool,
    ) -> Result<(), BackendError> {
        if let ReplayScope::Selected(selected) = &self.plan.scope {
            let runtime = held_reader.ok_or_else(|| {
                lost();
                BackendError::new(
                    "The original receiver is no longer connected. No messages were sent.",
                )
            })?;
            if !self.plan.patch.bodies.is_empty() {
                let reader = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return Err(cancelled()),
                    reader = runtime.lock() => reader,
                };
                reader.check_corrections(self.source, selected, &self.plan.patch)?;
            }
            for selection in selected {
                if self.progress.is_stopped() {
                    return Err(cancelled());
                }
                let mut runtime = tokio::select! {
                    biased;
                    () = cancellation.cancelled() => return Err(cancelled()),
                    runtime = runtime.lock() => runtime,
                };
                if verify_receiver
                    && !runtime
                        .verify_replay_receiver(self.source, selection.sequence_number)
                        .await
                {
                    lost();
                    return Err(BackendError::new(
                        "The original receiver is no longer available. No further messages were sent.",
                    ));
                }
                if cancellation.is_cancelled() || self.progress.is_stopped() {
                    return Err(cancelled());
                }
                let outcome = self.attempt(&mut runtime, sender, selection).await;
                if matches!(
                    outcome,
                    ReplayOutcome::PublishUncertain { .. }
                        | ReplayOutcome::PublishedNotCompleted { .. }
                        | ReplayOutcome::Published {
                            completion_requested: false,
                            ..
                        }
                ) {
                    return Err(BackendError::new(
                        "Replay stopped at the first uncertain delivery.",
                    ));
                }
            }
            return Ok(());
        }

        // Use a separate PeekLock receiver for the drain; it never borrows the
        // operator's held deliveries or the destination connection's credentials.
        let mut reader = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled()),
            result = Box::pin(prepare_publish(source_connection.connect(ConnectionPurpose::Publish))) => result?,
        };
        let result = self.drain(&mut reader, sender, cancellation).await;
        reader.shutdown().await;
        result
    }

    async fn attempt(
        &self,
        reader: &mut SbRuntime,
        sender: &mut azservicebus::ServiceBusSender,
        selection: &ReplaySelection,
    ) -> ReplayOutcome {
        let outcome = Box::pin(reader.route_held(
            self.source,
            selection,
            sender,
            self.plan.mode,
            &self.plan.patch,
            |outcome| self.progress.enter_phase(selection, outcome),
        ))
        .await;
        self.progress.record(selection, outcome.clone());
        outcome
    }

    async fn drain(
        &self,
        reader: &mut SbRuntime,
        sender: &mut azservicebus::ServiceBusSender,
        cancellation: &CancellationToken,
    ) -> Result<(), BackendError> {
        let mut empty_streak = 0;
        let mut seen = HashSet::new();
        let mut remaining = match self.plan.scope {
            ReplayScope::BoundedDrain(limit) | ReplayScope::BoundedResubmit(limit) => Some(limit),
            _ => None,
        };
        while empty_streak < OP_EMPTY_STREAK {
            if remaining == Some(0) {
                return Ok(());
            }
            let count = remaining.map_or(OP_BATCH, |n| n.min(OP_BATCH));
            let batch = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Err(cancelled()),
                result = reader.receive(self.source, ReceiveMode::PeekLock, count, OP_WAIT) => result?,
            };
            if batch.len() > count as usize {
                return Err(BackendError::new(
                    "The broker exceeded the bounded receive count.",
                ));
            }
            if batch.is_empty() {
                empty_streak += 1;
                continue;
            }
            empty_streak = 0;
            for message in batch {
                if cancellation.is_cancelled() || self.progress.is_stopped() {
                    return Err(cancelled());
                }
                if !seen.insert(message.sequence_number) {
                    return Err(BackendError::new(
                        "A delivery reappeared during the drain. It was not sent twice.",
                    ));
                }
                let selection = ReplaySelection {
                    sequence_number: message.sequence_number,
                    lock_token: message.lock_token.ok_or_else(|| {
                        BackendError::new("The broker did not lock a delivery for replay.")
                    })?,
                };
                let outcome = self.attempt(reader, sender, &selection).await;
                if let Some(left) = &mut remaining {
                    *left -= 1;
                }
                if !matches!(
                    outcome,
                    ReplayOutcome::Completed { .. }
                        | ReplayOutcome::Published {
                            completion_requested: true,
                            ..
                        }
                ) {
                    return Err(BackendError::new(
                        "The drain stopped at the first failed or uncertain delivery. Later deliveries were not published.",
                    ));
                }
            }
        }
        Ok(())
    }
}

fn cancelled() -> BackendError {
    BackendError::new("Replay stopped before attempting the next delivery.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ReplayPatch, RouteConnection};

    #[test]
    fn interrupted_selection_keeps_previous_receipts_and_marks_only_the_in_flight_attempt_uncertain()
     {
        let connection = RouteConnection {
            ns: uuid::Uuid::nil(),
            generation: crate::RequestId(1),
        };
        let selected: Vec<_> = (1..=3)
            .map(|id| ReplaySelection {
                sequence_number: id,
                lock_token: id.to_string(),
            })
            .collect();
        let progress = ReplayProgress::default();
        progress.record(
            &selected[0],
            ReplayOutcome::Completed {
                destination_id: "finished".into(),
            },
        );
        assert!(progress.enter_phase(
            &selected[1],
            ReplayOutcome::PublishedNotCompleted {
                destination_id: "published".into(),
                reason: "worker stopped during completion".into(),
                source_receiver_lost: false,
            }
        ));
        let snapshot = progress.stop_and_snapshot(&selected);
        assert!(matches!(
            snapshot[0].outcome,
            ReplayOutcome::Completed { .. }
        ));
        assert!(matches!(
            snapshot[1].outcome,
            ReplayOutcome::PublishedNotCompleted { .. }
        ));
        assert!(matches!(snapshot[2].outcome, ReplayOutcome::Failed { .. }));
        assert!(!progress.enter_phase(
            &selected[2],
            ReplayOutcome::Completed {
                destination_id: "late".into()
            }
        ));
        let report = finish(
            MessageSource::dead_letter(EntityPath::Queue("origin".into())),
            ReplayPlan {
                source_connection: connection,
                target: ReplayTarget {
                    connection,
                    entity: EntityPath::Queue("dest".into()),
                },
                scope: ReplayScope::Selected(selected),
                mode: ReplayMode::Move,
                patch: ReplayPatch::default(),
            },
            progress.snapshot(),
            Some("interrupted".into()),
        )
        .expect("partial outcome report");
        assert_eq!(report.entries.len(), 3);
        assert!(matches!(
            report.entries[0].outcome,
            ReplayOutcome::Completed { .. }
        ));
        assert!(matches!(
            report.entries[1].outcome,
            ReplayOutcome::PublishedNotCompleted { .. }
        ));
        assert!(matches!(
            report.entries[2].outcome,
            ReplayOutcome::Failed { .. }
        ));
    }
}
