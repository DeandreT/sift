use super::{
    ConnectionPurpose, EventSink, MessagingConnection, SbRuntime, SharedState, prepare_publish,
};
use crate::bridge::{
    BackendError, EntityPath, Event, MessageSource, NamespaceId, OpId, ReplayEntry, ReplayOutcome,
    ReplayReport, ReplaySelection,
};
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

pub(super) async fn start(
    sink: &EventSink,
    state: &SharedState,
    op: OpId,
    ns: NamespaceId,
    source: MessageSource,
    selected: Vec<ReplaySelection>,
) {
    let Some(destination) = source.replay_destination().filter(|_| !selected.is_empty()) else {
        sink.send(Event::ReplayFinished {
            op,
            ns,
            result: Err(BackendError::new(
                "Select at least one delivery from a dead-letter queue.",
            )),
        });
        return;
    };
    let cancellation = CancellationToken::new();
    let connection = {
        let mut guard = state.lock().await;
        // Capture the existing receiver generation. Connecting a new runtime could
        // never recover the locks from the preview's original deliveries.
        let connection = guard
            .namespaces
            .get(&ns)
            .and_then(|nss| Some((nss.conn.clone(), Arc::clone(nss.sb.as_ref()?))));
        if connection.is_some() {
            guard.ops.insert(op, (ns, cancellation.clone()));
        }
        connection
    };

    let (sink, state) = (sink.clone(), Arc::clone(state));
    let (outcomes, mut received) = mpsc::unbounded_channel();
    let (worker_source, worker_destination, worker_selected) =
        (source.clone(), destination.clone(), selected.clone());
    let worker = tokio::spawn(async move {
        let (connection, runtime) = connection.ok_or_else(|| {
            BackendError::new(
                "The original receiver is no longer connected. No messages were sent.",
            )
        })?;
        run(
            &runtime,
            &connection,
            &worker_source,
            &worker_destination,
            &worker_selected,
            &cancellation,
            outcomes,
        )
        .await
    });

    tokio::spawn(async move {
        let result = worker.await;
        let mut outcomes = std::iter::from_fn(|| received.try_recv().ok());
        let (interrupted, reason) = match result {
            Ok(Ok(())) => (false, "Replay did not attempt this delivery.".into()),
            Ok(Err(error)) => (false, error.message),
            Err(error) => {
                tracing::error!(?op, %ns, panicked = error.is_panic(), "selective replay task stopped");
                (true, "The replay operation stopped unexpectedly.".into())
            }
        };
        let mut current_may_have_started = interrupted;
        let entries = selected
            .into_iter()
            .map(|selection| {
                let outcome = outcomes.next().unwrap_or_else(|| {
                    if std::mem::take(&mut current_may_have_started) {
                        ReplayOutcome::Ambiguous {
                            destination_id: None,
                            publication_confirmed: false,
                            reason: reason.clone(),
                        }
                    } else {
                        ReplayOutcome::Failed {
                            reason: reason.clone(),
                        }
                    }
                });
                ReplayEntry { selection, outcome }
            })
            .collect();
        state.lock().await.ops.remove(&op);
        sink.send(Event::ReplayFinished {
            op,
            ns,
            result: Ok(ReplayReport {
                source,
                destination,
                entries,
                stopped: None,
            }),
        });
    });
}

async fn run(
    runtime: &Mutex<SbRuntime>,
    connection: &MessagingConnection,
    source: &MessageSource,
    destination: &EntityPath,
    selected: &[ReplaySelection],
    cancellation: &CancellationToken,
    outcomes: mpsc::UnboundedSender<ReplayOutcome>,
) -> Result<(), BackendError> {
    let mut publisher = tokio::select! {
        biased;
        () = cancellation.cancelled() => return Err(cancelled()),
        result = prepare_publish(async {
            connection.check_scope(&source.entity)?;
            connection.check_scope(destination)?;
            let mut publisher = connection.connect(ConnectionPurpose::Publish).await?;
            publisher.prepare_publish(destination).await?;
            Ok(publisher)
        }) => result?,
    };
    let sender = publisher.sender(destination).await?;
    for entry in selected {
        let mut runtime = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled()),
            runtime = runtime.lock() => runtime,
        };
        // Never interrupt a delivery once publish has started.
        let outcome = runtime.replay_held(source, entry, sender).await;
        let _ = outcomes.send(outcome);
    }
    tokio::spawn(async move { publisher.shutdown().await });
    Ok(())
}

fn cancelled() -> BackendError {
    BackendError::new("Replay stopped before attempting this delivery.")
}
