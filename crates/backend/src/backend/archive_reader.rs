//! An archive owns a separate connection and zero-prefetch receiver. Never
//! cancel a future on the namespace runtime or reuse an interrupted link.

use std::sync::Arc;
use std::time::Instant;

use azservicebus::ServiceBusReceiver;
use fe2o3_amqp_types::messaging::annotations::AnnotationKey;
use serde_amqp::Value;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::{ConnectionPurpose, State};
use crate::archive::reader::{PAGE_BYTES, Page, ReadSession, Rows, Stop};
use crate::peek_inspection::{self, InspectionError};

async fn interruptible<T>(
    until: Instant,
    cancel: &CancellationToken,
    work: impl Future<Output = Result<T, Stop>>,
) -> Result<T, Stop> {
    if Instant::now() >= until {
        return Err(Stop::TimeLimit);
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Stop::Cancelled),
        () = tokio::time::sleep_until(until.into()) => Err(Stop::TimeLimit),
        result = work => result,
    }
}

pub(super) async fn run(state: Arc<Mutex<State>>, mut session: ReadSession) {
    let Some((first, reply)) = session.requests.recv().await else {
        return;
    };
    let until = session.until;
    let cancel = &session.cancelled;
    let open = async {
        let guard = state.lock().await;
        let ns = guard
            .namespaces
            .get(&session.route.ns)
            .filter(|ns| ns.generation == session.route.generation)
            .ok_or(Stop::SourceError)?;
        let host = match &ns.conn.auth {
            super::MessagingAuth::Sas(conn) => &conn.fully_qualified_namespace,
            super::MessagingAuth::Entra { namespace, .. } => namespace,
        };
        if crate::archive::namespace_host(host).as_ref() != Some(&session.namespace_host) {
            return Err(Stop::SourceError);
        }
        ns.conn
            .check_scope(&session.source.entity)
            .map_err(|_| Stop::SourceError)?;
        Ok((Arc::clone(&ns.conn), ns.lock_actions.clone()))
    };
    let (conn, retired) = match interruptible(until, cancel, open).await {
        Ok(pair) => pair,
        Err(stop) => {
            let _ = reply.try_send(Err(stop));
            return;
        }
    };
    let mut pending = Some(reply);
    let work = async {
        let mut runtime = Box::pin(conn.connect(ConnectionPurpose::Standard))
            .await
            .map_err(|_| Stop::SourceError)?;
        let mut receiver = Box::pin(runtime.create_receiver(&session.source))
            .await
            .map_err(|_| Stop::SourceError)?;
        let mut page = first;
        loop {
            let rows = read(&mut receiver, page, until, session.metadata_only).await?;
            if let Some(tx) = pending.take() {
                tx.try_send(Ok(rows)).map_err(|_| Stop::Cancelled)?;
            }
            let Some((next, tx)) = session.requests.recv().await else {
                return Ok(());
            };
            pending = Some(tx);
            page = next;
        }
    };
    let result = while_connected(&retired, interruptible(until, cancel, work)).await;
    if let (Some(tx), Err(stop)) = (pending, result) {
        let _ = tx.try_send(Err(stop));
    }
}

async fn while_connected(
    retired: &CancellationToken,
    work: impl Future<Output = Result<(), Stop>>,
) -> Result<(), Stop> {
    tokio::select! {
        biased;
        () = retired.cancelled() => Err(Stop::SourceError),
        result = work => result,
    }
}

fn validate(sequences: impl Iterator<Item = Option<i64>>, mut from: i64) -> Result<(), Stop> {
    let mut end = false;
    for sequence in sequences {
        let seq = sequence.ok_or(Stop::InvalidPage)?;
        if end || seq < from {
            return Err(Stop::InvalidPage);
        }
        end = seq == i64::MAX;
        from = seq.saturating_add(1);
    }
    Ok(())
}

pub(crate) async fn read(
    receiver: &mut ServiceBusReceiver,
    mut page: Page,
    until: Instant,
    metadata_only: bool,
) -> Rows {
    loop {
        let remaining = until
            .checked_duration_since(Instant::now())
            .ok_or(Stop::TimeLimit)?;
        let count = i32::try_from(page.count).map_err(|_| Stop::InvalidLimits)?;
        let rows = receiver
            .peek_evidence(page.from, count, remaining)
            .await
            .map_err(|_| Stop::SourceError)?
            .ok_or(Stop::InvalidPage)?;
        let sequences = rows.iter().map(|row| {
            let annotations = row.raw_amqp_message().message_annotations.as_ref()?;
            match annotations.get(&"x-opt-sequence-number" as &dyn AnnotationKey)? {
                Value::Long(sequence) => Some(*sequence),
                _ => None,
            }
        });
        validate(sequences, page.from)?;
        let projected =
            peek_inspection::project_page(&rows, page.count, Some(PAGE_BYTES), !metadata_only);
        match projected {
            Ok(rows) => return Ok(rows),
            Err(InspectionError::PayloadBudgetExceeded) if page.count > 1 => page.count /= 2,
            Err(InspectionError::PayloadBudgetExceeded) => return Err(Stop::UnsupportedBody),
            Err(_) => return Err(Stop::InvalidPage),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn archive_cancel_before_dispatch_and_during_a_stall_releases_reader() {
        let runtime = Mutex::new(0);
        let until = Instant::now() + Duration::from_secs(10);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let queued = async {
            *runtime.lock().await += 1;
            Ok(())
        };
        assert_eq!(
            interruptible(until, &cancel, queued).await,
            Err(Stop::Cancelled)
        );
        for timeout in [false, true] {
            let cancel = CancellationToken::new();
            let stalled = async {
                let mut guard = runtime.lock().await;
                *guard += 1;
                if !timeout {
                    cancel.cancel();
                }
                std::future::pending::<Result<(), Stop>>().await
            };
            let deadline = Instant::now() + Duration::from_millis(100);
            let result = interruptible(deadline, &cancel, stalled).await;
            let expected = if timeout {
                Stop::TimeLimit
            } else {
                Stop::Cancelled
            };
            assert_eq!(result, Err(expected));
            let uses = *runtime.try_lock().expect("runtime reusable");
            assert_eq!(uses, 1 + i32::from(timeout));
        }
    }

    #[tokio::test]
    async fn retirement_drops_stalled_work_without_waiting_for_the_deadline() {
        let retired = CancellationToken::new();
        let reader = Mutex::new(());
        let stalled = async {
            let _guard = reader.lock().await;
            retired.cancel();
            std::future::pending().await
        };
        let work = while_connected(&retired, stalled);
        let result = tokio::time::timeout(Duration::from_secs(2), work)
            .await
            .expect("retirement wakes reader");
        assert_eq!(result, Err(Stop::SourceError));
        assert!(reader.try_lock().is_ok());
    }

    #[test]
    fn archive_mixed_invalid_sequences_fail_before_projection() {
        for invalid in [None, Some(-1), Some(1)] {
            let mixed = [Some(1), invalid, Some(3)];
            assert_eq!(validate(mixed.into_iter(), 0), Err(Stop::InvalidPage));
        }
    }
}
