use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use azservicebus::amqp::error::TryAddMessageError;
use azservicebus::{
    CreateMessageBatchOptions, ServiceBusMessage, ServiceBusMessageBatch, ServiceBusSender,
};
use fe2o3_amqp_types::messaging::message::__private::Serializable;
use sift_core::message_batch::ImportedBatch;
use tokio_util::sync::CancellationToken;

use super::{ConnectionPurpose, EventSink, SharedState, prepare_publish};
use crate::bridge::{BackendError, BatchSendReport, EntityPath, Event, NamespaceId, OpId};
use crate::sb_runtime::to_service_bus_message;

const CHUNK_ROWS: usize = 32;
const CHUNK_BYTES: u64 = 1024 * 1024;

pub(super) async fn start(
    sink: &EventSink,
    state: &SharedState,
    op: OpId,
    ns: NamespaceId,
    target: EntityPath,
    batch: ImportedBatch,
) {
    let count = batch.items().len();
    let cancellation = CancellationToken::new();
    let connection = {
        let mut state = state.lock().await;
        let connection = state.namespaces.get(&ns).map(|entry| entry.conn.clone());
        if connection.is_some() {
            state.ops.insert(op, (ns, cancellation.clone()));
        }
        connection
    };
    let progress = Arc::new(Progress::default());
    let worker_progress = Arc::clone(&progress);
    let destination = target.clone();
    let worker = tokio::spawn(async move {
        let connection =
            connection.ok_or_else(|| BackendError::new("Not connected to this namespace."))?;
        let mut runtime = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Err(cancelled()),
            result = prepare_publish(async {
                connection.check_scope(&destination)?;
                let mut runtime = connection.connect(ConnectionPurpose::Publish).await?;
                runtime.prepare_publish(&destination).await?;
                Ok(runtime)
            }) => result?,
        };
        let result = async {
            let sender = runtime.sender(&destination).await?;
            send_prepared(sender, batch, &cancellation, &worker_progress).await
        }
        .await;
        tokio::spawn(async move { runtime.shutdown().await });
        result
    });

    let (sink, state) = (sink.clone(), Arc::clone(state));
    tokio::spawn(async move {
        let detail = match worker.await {
            Ok(result) => result.err().map(|error| error.message),
            Err(error) => {
                tracing::error!(?op, %ns, panicked = error.is_panic(), "imported send task stopped");
                Some("The batch send stopped unexpectedly.".into())
            }
        };
        state.lock().await.ops.remove(&op);
        let report = progress.report(count, detail);
        tracing::info!(?op, %ns, %target, sent = report.sent, unknown = report.unknown,
            not_sent = report.not_sent, "imported send finished");
        sink.send(Event::BatchSendFinished {
            op,
            ns,
            target,
            report,
        });
    });
}

async fn send_prepared(
    sender: &mut ServiceBusSender,
    batch: ImportedBatch,
    token: &CancellationToken,
    progress: &Progress,
) -> Result<(), BackendError> {
    // Negotiate and validate every record before making the first transfer.
    let chunks = pack(sender, batch, token)?;
    deliver(
        sender,
        chunks.into_iter().map(|chunk| (chunk.len(), chunk)),
        token,
        progress,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn test_prepared_link(
    sender: &mut ServiceBusSender,
    batch: ImportedBatch,
) -> BatchSendReport {
    let total = batch.items().len();
    let progress = Progress::default();
    let detail = send_prepared(sender, batch, &CancellationToken::new(), &progress)
        .await
        .err()
        .map(|error| error.message);
    progress.report(total, detail)
}

#[derive(Debug, Default)]
struct Progress {
    accepted: AtomicUsize,
    in_flight: AtomicUsize,
}

impl Progress {
    fn report(&self, total: usize, detail: Option<String>) -> BatchSendReport {
        let sent = self.accepted.load(Relaxed);
        let unknown = self.in_flight.load(Relaxed);
        BatchSendReport {
            sent,
            unknown,
            not_sent: total - sent - unknown,
            detail,
        }
    }
}

trait SendChunk<T> {
    fn publish(&mut self, chunk: T) -> impl Future<Output = Result<(), TransferError>> + Send;
}

enum Chunk {
    Single(Box<ServiceBusMessage>),
    Batch(ServiceBusMessageBatch),
}

impl Chunk {
    fn len(&self) -> usize {
        match self {
            Self::Single(_) => 1,
            Self::Batch(batch) => batch.len(),
        }
    }
}

enum TransferError {
    Rejected(BackendError),
    Unknown(BackendError),
}

impl SendChunk<Chunk> for ServiceBusSender {
    async fn publish(&mut self, chunk: Chunk) -> Result<(), TransferError> {
        let result = match chunk {
            Chunk::Single(message) => self.send_message(*message).await,
            Chunk::Batch(batch) => self.send_message_batch(batch).await,
        };
        result.map_err(|error| {
            // SDK 0.25.1 hides AmqpSendError behind a transparent private
            // wrapper. Recognize only the specific Rejected disposition
            // prefix emitted by its pinned formatter, never remote text.
            let rejected = error
                .get_ref()
                .is_some_and(|source| source.to_string().starts_with("Rejceted: Rejected {"));
            if rejected {
                TransferError::Rejected(BackendError::new(format!(
                    "Broker rejected the transfer. {error}"
                )))
            } else {
                TransferError::Unknown(BackendError::new(format!("AMQP: {error}")))
            }
        })
    }
}

async fn deliver<T>(
    sender: &mut impl SendChunk<T>,
    chunks: impl IntoIterator<Item = (usize, T)>,
    token: &CancellationToken,
    progress: &Progress,
) -> Result<(), BackendError> {
    for (count, chunk) in chunks {
        if token.is_cancelled() {
            return Err(cancelled());
        }
        progress.in_flight.store(count, Relaxed);
        // Let an in-flight delivery resolve. Transport errors/timeout leave
        // that chunk unknown; the publisher has no SDK or application retries.
        match sender.publish(chunk).await {
            Ok(()) => {
                progress.in_flight.store(0, Relaxed);
                progress.accepted.fetch_add(count, Relaxed);
            }
            Err(TransferError::Rejected(error)) => {
                progress.in_flight.store(0, Relaxed);
                return Err(error);
            }
            Err(TransferError::Unknown(error)) => return Err(error),
        }
    }
    Ok(())
}

fn cancelled() -> BackendError {
    BackendError::new("Cancelled. No further messages were attempted.")
}

fn pack(
    sender: &ServiceBusSender,
    batch: ImportedBatch,
    token: &CancellationToken,
) -> Result<Vec<Chunk>, BackendError> {
    let create = |limit| {
        sender
            .create_message_batch(CreateMessageBatchOptions {
                max_size_in_bytes: limit,
            })
            .map_err(|error| BackendError::new(error.to_string()))
    };
    let negotiated = create(None)?.max_size_in_bytes();
    let limit = negotiated.min(CHUNK_BYTES);
    // azservicebus 0.25.1 counts the first embedded AMQP Data wrapper, but
    // omits the wrappers of subsequent messages (up to 8 bytes each).
    let rows = if limit < 512 { 1 } else { CHUNK_ROWS };
    let room = limit - ((rows - 1) as u64 * 8);
    let bounded = || create((room < negotiated).then_some(room));
    let mut chunks = Vec::new();
    let mut chunk = bounded()?;
    let mut route = None;
    for item in batch.into_items() {
        if token.is_cancelled() {
            return Err(cancelled());
        }
        let location = item.location;
        let outgoing = item.message;
        let wire = to_service_bus_message(&outgoing)
            .map_err(|error| BackendError::new(format!("{location}: {error}")))?;
        // A batch has one envelope; keep messages for different partitions,
        // sessions or scheduled times in separate, ordered transfers.
        let next_route = (
            outgoing.partition_key,
            outgoing.session_id,
            outgoing.scheduled_enqueue_time,
        );
        if !chunk.is_empty() && (chunk.len() == rows || route.as_ref() != Some(&next_route)) {
            chunks.push(Chunk::Batch(std::mem::replace(&mut chunk, bounded()?)));
        }
        route = Some(next_route);
        let wire = match chunk.try_add_message(wire) {
            Ok(()) => continue,
            Err(TryAddMessageError::BatchFull(wire)) => wire,
            Err(error) => return Err(BackendError::new(format!("{location}: {error}"))),
        };
        if !chunk.is_empty() {
            chunks.push(Chunk::Batch(std::mem::replace(&mut chunk, bounded()?)));
        }
        match chunk.try_add_message(wire) {
            Ok(()) => {}
            Err(TryAddMessageError::BatchFull(wire)) => {
                // The SDK sizes even a one-row batch inside an envelope.
                // Measure the bare message for the separate single transfer.
                let size = serde_amqp::serialized_size(&Serializable(wire.raw_amqp_message()))
                    .map_err(|error| BackendError::new(format!("{location}: {error}")))?;
                if size as u64 > limit {
                    return Err(BackendError::new(format!(
                        "{location}: encoded message is {size} bytes (transfer limit: {limit} bytes)"
                    )));
                }
                chunks.push(Chunk::Single(Box::new(wire)));
            }
            Err(error) => {
                return Err(BackendError::new(format!(
                    "{location}: {error} (batch limit: {limit} bytes)"
                )));
            }
        }
    }
    if !chunk.is_empty() {
        chunks.push(Chunk::Batch(chunk));
    }
    Ok(chunks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct TestPublisher {
        attempts: Vec<u8>,
        fail_at: Option<u8>,
        cancel: Option<CancellationToken>,
    }

    impl SendChunk<u8> for TestPublisher {
        async fn publish(&mut self, chunk: u8) -> Result<(), TransferError> {
            self.attempts.push(chunk);
            if let Some(token) = &self.cancel {
                token.cancel();
            }
            tokio::task::yield_now().await;
            if self.fail_at == Some(chunk) {
                return Err(TransferError::Unknown(BackendError::new("transport lost")));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn failed_chunk_is_unknown_and_later_chunks_are_never_attempted() {
        let progress = Progress::default();
        let mut sender = TestPublisher {
            fail_at: Some(2),
            ..TestPublisher::default()
        };
        let error = deliver(
            &mut sender,
            [(32, 1), (12, 2), (1, 3)],
            &CancellationToken::new(),
            &progress,
        )
        .await
        .unwrap_err();
        assert_eq!(sender.attempts, [1, 2]);
        assert_eq!(
            progress.report(45, Some(error.message)),
            BatchSendReport {
                sent: 32,
                unknown: 12,
                not_sent: 1,
                detail: Some("transport lost".into()),
            },
        );
    }

    #[tokio::test]
    async fn cancellation_awaits_current_acknowledgment_and_stops_before_next_chunk() {
        let progress = Progress::default();
        let token = CancellationToken::new();
        let mut sender = TestPublisher {
            cancel: Some(token.clone()),
            ..TestPublisher::default()
        };
        let error = deliver(&mut sender, [(32, 1), (3, 2)], &token, &progress)
            .await
            .unwrap_err();
        assert_eq!(sender.attempts, [1]);
        assert_eq!(
            progress.report(35, Some(error.message)),
            BatchSendReport {
                sent: 32,
                unknown: 0,
                not_sent: 3,
                detail: Some("Cancelled. No further messages were attempted.".into()),
            },
        );
    }
}
