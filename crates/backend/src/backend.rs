//! The backend runtime: a dedicated thread running tokio, processing
//! [`Command`]s and emitting [`Event`]s.

pub(crate) mod archive_reader;
pub(crate) mod batch_publish;
mod bulk_publish;
mod namespace_import;
mod routed_replay;
mod selected_replay;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use sift_core::config::{AuthMethod, NamespaceProfile, RetryConfig};
use sift_core::connection::{NamespaceConnection, TransportType, entra_endpoint};
use sift_core::message::OutboundMessage;
use sift_mgmt::{ManagementClient, SharedRetryConfig};
use tokio::sync::Mutex;

use tokio_util::sync::CancellationToken;

use crate::bridge::{
    BackendError, BackendHandle, Command, Disposition, EntityDescription, EntityInfo, EntityPath,
    Event, HeldDelivery, LockAction, LockEntry, LockOutcome, LockReport, MessageSource, MutationOp,
    NamespaceId, OpId, OpKind, OpSummary, ReceiveMode, RequestId,
};
use crate::peek_inspection::{self, InspectionError, InspectionPage};
use crate::sb_runtime::{
    ConnectionPurpose, SbRuntime, build_messages, from_peeked, single_attempt, stop_on_denial,
};

/// Batch size for purge/resubmit receive loops.
const OP_BATCH: u32 = 100;
/// Wait for each op batch; a full empty wait signals the queue is drained.
const OP_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
/// Consecutive empty batches before an op concludes the source is drained.
const OP_EMPTY_STREAK: u32 = 2;

/// Called after every event so the UI repaints promptly; the GUI passes
/// `egui::Context::request_repaint` without this crate depending on egui.
pub type RepaintFn = Arc<dyn Fn() + Send + Sync>;

/// How long a receive waits for messages before returning what it has.
const RECEIVE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// Includes waiting for an in-flight receiver operation to yield its mutex.
const CLEANUP_WAIT: std::time::Duration = std::time::Duration::from_secs(8);
const PUBLISH_SETUP_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Start the backend thread with default retry settings. Returns the command
/// handle and the event receiver the UI drains each frame.
#[must_use]
pub fn spawn(repaint: RepaintFn) -> (BackendHandle, crossbeam_channel::Receiver<Event>) {
    spawn_with_retry(repaint, RetryConfig::default())
}

/// Start the backend thread with an explicit initial retry policy for
/// read-only management `GET` requests.
#[must_use]
pub fn spawn_with_retry(
    repaint: RepaintFn,
    retry: RetryConfig,
) -> (BackendHandle, crossbeam_channel::Receiver<Event>) {
    spawn_backend(repaint, retry, false)
}

/// Start a backend for a bounded lock owner. SDK receive and session actions
/// are attempted once; management GET retry policy is unchanged.
#[must_use]
pub fn spawn_lock_owner(
    repaint: RepaintFn,
    retry: RetryConfig,
) -> (BackendHandle, crossbeam_channel::Receiver<Event>) {
    spawn_backend(repaint, retry, true)
}

fn spawn_backend(
    repaint: RepaintFn,
    retry: RetryConfig,
    lock_owner: bool,
) -> (BackendHandle, crossbeam_channel::Receiver<Event>) {
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (evt_tx, evt_rx) = crossbeam_channel::unbounded();

    std::thread::Builder::new()
        .name("sift-backend".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("failed to build the tokio runtime");
            runtime.block_on(run(
                cmd_rx,
                EventSink { evt_tx, repaint },
                retry,
                lock_owner,
            ));
        })
        .expect("failed to spawn the backend thread");

    (BackendHandle::new(cmd_tx), evt_rx)
}

async fn lease_request<T>(lock_owner: bool, operation: impl Future<Output = T>) -> T {
    if lock_owner {
        single_attempt(operation).await
    } else {
        operation.await
    }
}

/// Sends events to the UI and wakes it up.
#[derive(Clone)]
struct EventSink {
    evt_tx: crossbeam_channel::Sender<Event>,
    repaint: RepaintFn,
}

impl EventSink {
    fn send(&self, event: Event) {
        if self.evt_tx.send(event).is_ok() {
            (self.repaint)();
        }
    }
}

/// Everything held for one connected namespace.
struct NamespaceState {
    generation: RequestId,
    mgmt: Option<Arc<ManagementClient>>,
    conn: Arc<MessagingConnection>,
    /// AMQP runtime, opened at connect time for scoped profiles.
    sb: Option<Arc<Mutex<SbRuntime>>>,
    scope_verification: Option<crate::sb_runtime::ScopeVerification>,
    /// Stop dispatching held-delivery mutations when this connection is retired.
    lock_actions: CancellationToken,
}

struct MessagingConnection {
    auth: MessagingAuth,
    scope: Option<EntityPath>,
}

enum MessagingAuth {
    Sas(Box<NamespaceConnection>),
    Entra {
        namespace: String,
        transport: TransportType,
        credential: Arc<dyn azure_core::credentials::TokenCredential>,
    },
}

impl MessagingConnection {
    fn check_scope(&self, entity: &EntityPath) -> Result<(), BackendError> {
        crate::sb_runtime::check_scope(self.scope.as_ref(), entity)
    }

    async fn connect(&self, purpose: ConnectionPurpose) -> Result<SbRuntime, BackendError> {
        let mut runtime = match &self.auth {
            MessagingAuth::Sas(conn) => SbRuntime::connect(conn, purpose).await,
            MessagingAuth::Entra {
                namespace,
                transport,
                credential,
            } => {
                SbRuntime::connect_entra(namespace, *transport, Arc::clone(credential), purpose)
                    .await
            }
        }?;
        runtime.restrict_to(self.scope.clone());
        Ok(runtime)
    }
}

#[derive(Default)]
struct State {
    namespaces: HashMap<NamespaceId, NamespaceState>,
    pending_connections: HashMap<NamespaceId, (RequestId, CancellationToken)>,
    retired_cleanup: Vec<tokio::task::JoinHandle<()>>,
    /// Cancellation handles for in-flight long-running operations.
    ops: HashMap<OpId, (NamespaceId, CancellationToken)>,
    replay_destinations: HashMap<OpId, NamespaceId>,
}

impl State {
    fn cancel_namespace_ops(&self, namespace: NamespaceId) {
        if let Some(connected) = self.namespaces.get(&namespace) {
            connected.lock_actions.cancel();
        }
        for (op, (ns, token)) in &self.ops {
            if *ns == namespace || self.replay_destinations.get(op) == Some(&namespace) {
                token.cancel();
            }
        }
    }
}

type SharedState = Arc<Mutex<State>>;

async fn start_publish(
    sink: &EventSink,
    state: &SharedState,
    req: RequestId,
    ns: NamespaceId,
    target: EntityPath,
    messages: Vec<OutboundMessage>,
    enqueue_at: Option<time::OffsetDateTime>,
) {
    let conn = state
        .lock()
        .await
        .namespaces
        .get(&ns)
        .map(|n| n.conn.clone());
    let destination = target.clone();
    let count = messages.len();
    supervise_publish(
        sink.clone(),
        req,
        ns,
        target,
        count,
        move |started| async move {
            // Isolate writes from the namespace's shared reader and its SDK retry policy.
            let (mut runtime, outgoing) = prepare_publish(async {
                let outgoing = build_messages(&messages)?;
                let conn =
                    conn.ok_or_else(|| BackendError::new("Not connected to this namespace."))?;
                conn.check_scope(&destination)?;
                let mut runtime = conn.connect(ConnectionPurpose::Publish).await?;
                runtime.prepare_publish(&destination).await?;
                Ok((runtime, outgoing))
            })
            .await?;
            started.store(true, Ordering::Relaxed);
            let result = match enqueue_at {
                Some(at) => runtime.schedule(&destination, outgoing, at).await,
                None => runtime
                    .send(&destination, outgoing)
                    .await
                    .map(|_| Vec::new()),
            }
            .map_err(|error| unconfirmed_publish(&error.message));
            // Cleanup must not replace a broker outcome that we already received.
            tokio::spawn(async move { runtime.shutdown().await });
            result
        },
    );
}

async fn prepare_publish<T>(
    setup: impl Future<Output = Result<T, BackendError>>,
) -> Result<T, BackendError> {
    match tokio::time::timeout(PUBLISH_SETUP_WAIT, setup).await {
        Ok(result) => result.map_err(|error| publish_not_started(&error.message)),
        Err(_) => Err(publish_not_started("Opening the destination timed out.")),
    }
}

fn publish_not_started(detail: &str) -> BackendError {
    BackendError::new(format!("No messages were sent. {detail}"))
}

fn unconfirmed_publish(detail: &str) -> BackendError {
    BackendError::new(format!(
        "Delivery not confirmed. Check the destination before retrying; some messages may already have arrived. {detail}"
    ))
}

fn supervise_publish<F, Fut>(
    sink: EventSink,
    req: RequestId,
    ns: NamespaceId,
    target: EntityPath,
    count: usize,
    operation: F,
) where
    F: FnOnce(Arc<AtomicBool>) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Vec<i64>, BackendError>> + Send + 'static,
{
    let started = Arc::new(AtomicBool::new(false));
    let phase = Arc::clone(&started);
    let worker = tokio::spawn(async move { operation(phase).await });
    tokio::spawn(async move {
        let result = worker.await.unwrap_or_else(|error| {
            tracing::error!(?req, %ns, panicked = error.is_panic(), "publish task stopped");
            let detail = "The background operation stopped unexpectedly.";
            Err(if started.load(Ordering::Relaxed) {
                unconfirmed_publish(detail)
            } else {
                publish_not_started(detail)
            })
        });
        if let Err(error) = &result {
            tracing::error!("publish to '{target}' failed: {error}");
        }
        sink.send(Event::Sent {
            req,
            ns,
            target,
            count,
            result,
        });
    });
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn publish_failure_reports_once_and_future_work_survives() {
    let (evt_tx, events) = crossbeam_channel::unbounded();
    let (wake, mut ready) = tokio::sync::mpsc::unbounded_channel();
    let sink = EventSink {
        evt_tx,
        repaint: Arc::new(move || {
            let _ = wake.send(());
        }),
    };
    let ns = NamespaceId::new_v4();
    let target = EntityPath::Queue("fixture".into());
    for id in 1..=5 {
        supervise_publish(
            sink.clone(),
            RequestId(id),
            ns,
            target.clone(),
            1,
            move |started| async move {
                match id {
                    1 => Err(unconfirmed_publish("synthetic operation error")),
                    2 => {
                        started.store(true, Ordering::Relaxed);
                        tokio::task::yield_now().await;
                        panic!("synthetic worker unwind");
                    }
                    3 => prepare_publish(std::future::pending()).await,
                    4 => panic!("synthetic setup unwind"),
                    _ => Ok(Vec::new()),
                }
            },
        );
        tokio::time::timeout(
            PUBLISH_SETUP_WAIT + std::time::Duration::from_secs(5),
            ready.recv(),
        )
        .await
        .expect("worker reports a result")
        .expect("event wake");
        let Event::Sent { req, result, .. } = events.try_recv().expect("terminal event") else {
            panic!("expected publish completion event");
        };
        assert_eq!(req, RequestId(id));
        match id {
            1 => assert!(
                result
                    .expect_err("reported error")
                    .message
                    .contains("synthetic operation error")
            ),
            2 => assert!(
                result
                    .expect_err("reported unwind")
                    .message
                    .contains("Delivery not confirmed")
            ),
            3 => assert_eq!(
                result.expect_err("setup timed out").message,
                "No messages were sent. Opening the destination timed out."
            ),
            4 => assert!(
                result
                    .expect_err("setup unwind")
                    .message
                    .starts_with("No messages were sent.")
            ),
            _ => assert!(result.is_ok(), "later work still succeeds"),
        }
        assert!(events.is_empty());
    }
}

#[allow(clippy::too_many_lines)] // one match arm per command; splitting hurts readability
async fn run(
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<Command>,
    sink: EventSink,
    initial_retry: RetryConfig,
    lock_owner: bool,
) {
    let state: SharedState = Arc::default();
    let retry = SharedRetryConfig::new(initial_retry);
    let mut disconnect_cleanup = Vec::new();
    tracing::debug!("backend runtime started");

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            Command::Connect {
                req,
                profile,
                secret,
            } => {
                begin_connect(
                    &sink,
                    &state,
                    &retry,
                    req,
                    profile,
                    secret,
                    if lock_owner {
                        ConnectMode::LockOwner
                    } else {
                        ConnectMode::Standard
                    },
                )
                .await;
            }
            Command::SignIn { req, profile } => {
                begin_connect(
                    &sink,
                    &state,
                    &retry,
                    req,
                    profile,
                    sift_core::secrets::SecretString::default(),
                    ConnectMode::Interactive,
                )
                .await;
            }
            Command::Disconnect { ns } => {
                let removed = {
                    let mut guard = state.lock().await;
                    if let Some((_, token)) = guard.pending_connections.remove(&ns) {
                        token.cancel();
                    }
                    guard.cancel_namespace_ops(ns);
                    guard.namespaces.remove(&ns)
                };
                if let Some(NamespaceState { sb: Some(sb), .. }) = removed {
                    disconnect_cleanup
                        .retain(|task: &tokio::task::JoinHandle<()>| !task.is_finished());
                    disconnect_cleanup.push(tokio::spawn(close_runtime(sb)));
                }
                tracing::info!(%ns, "disconnected");
                sink.send(Event::Disconnected { ns });
            }
            Command::ListQueues { req, ns } => {
                spawn_op(&sink, &state, ns, move |client, sink| async move {
                    let result = match client {
                        Ok(client) => client.list_queues().await.map_err(Into::into),
                        Err(error) => Err(error),
                    };
                    sink.send(Event::Queues { req, ns, result });
                });
            }
            Command::ListTopics { req, ns } => {
                spawn_op(&sink, &state, ns, move |client, sink| async move {
                    let result = match client {
                        Ok(client) => client.list_topics().await.map_err(Into::into),
                        Err(error) => Err(error),
                    };
                    sink.send(Event::Topics { req, ns, result });
                });
            }
            Command::ListSubscriptions { req, ns, topic } => {
                spawn_op(&sink, &state, ns, move |client, sink| async move {
                    let result = match client {
                        Ok(client) => client.list_subscriptions(&topic).await.map_err(Into::into),
                        Err(error) => Err(error),
                    };
                    sink.send(Event::Subscriptions {
                        req,
                        ns,
                        topic,
                        result,
                    });
                });
            }
            Command::ListRules {
                req,
                ns,
                topic,
                subscription,
            } => {
                spawn_op(&sink, &state, ns, move |client, sink| async move {
                    let result = match client {
                        Ok(client) => client
                            .list_rules(&topic, &subscription)
                            .await
                            .map_err(Into::into),
                        Err(error) => Err(error),
                    };
                    sink.send(Event::Rules {
                        req,
                        ns,
                        topic,
                        subscription,
                        result,
                    });
                });
            }
            Command::GetEntity { req, ns, path } => {
                spawn_op(&sink, &state, ns, move |client, sink| async move {
                    let result = match client {
                        Ok(client) => get_entity(&client, &path).await,
                        Err(error) => Err(error),
                    };
                    sink.send(Event::Entity {
                        req,
                        ns,
                        path,
                        result,
                    });
                });
            }
            Command::CreateEntity { req, ns, desc } => {
                mutate(&sink, &state, ns, req, MutationOp::Created, desc, None).await;
            }
            Command::UpdateEntity { req, ns, desc } => {
                mutate(&sink, &state, ns, req, MutationOp::Updated, desc, None).await;
            }
            Command::ReplaceReviewedRule {
                req,
                ns,
                original,
                draft,
            } => {
                mutate(
                    &sink,
                    &state,
                    ns,
                    req,
                    MutationOp::Updated,
                    EntityDescription::Rule(*draft),
                    Some(MutationGuard::ReviewedRule(original)),
                )
                .await;
            }
            Command::UpdateEntityIfStatusUnchanged { req, ns, desc } => {
                let expected = desc.status().map(MutationGuard::Status);
                mutate(&sink, &state, ns, req, MutationOp::Updated, desc, expected).await;
            }
            Command::GetEntityForWrite { ns, path, reply } => {
                let client = management_client_for(&state, ns).await;
                tokio::spawn(async move {
                    let result = match client {
                        Ok(client) => get_entity_for_write(&client, &path).await,
                        Err(error) => Err(error),
                    };
                    let _ = reply.try_send(result);
                });
            }
            Command::UpdateEntityAtRevision {
                req,
                ns,
                desc,
                revision,
            } => {
                let client = management_client_for(&state, ns).await;
                let sink = sink.clone();
                tokio::spawn(async move {
                    let path = desc.path();
                    let result = match client {
                        Ok(client) => update_at_revision(&client, desc, &revision).await.map(Some),
                        Err(error) => Err(error),
                    };
                    sink.send(Event::Mutated {
                        req,
                        ns,
                        op: MutationOp::Updated,
                        path,
                        result,
                    });
                });
            }
            Command::DeleteEntityAtRevision {
                req,
                ns,
                path,
                revision,
            } => {
                let client = management_client_for(&state, ns).await;
                let sink = sink.clone();
                tokio::spawn(async move {
                    let result = match client {
                        Ok(client) => client
                            .delete_at(&revision)
                            .await
                            .map(|()| None)
                            .map_err(Into::into),
                        Err(error) => Err(error),
                    };
                    sink.send(Event::Mutated {
                        req,
                        ns,
                        op: MutationOp::Deleted,
                        path,
                        result,
                    });
                });
            }
            Command::DeleteEntity { req, ns, path } => {
                spawn_op(&sink, &state, ns, move |client, sink| async move {
                    let result = match client {
                        Ok(client) => delete_entity(&client, &path).await.map(|()| None),
                        Err(error) => Err(error),
                    };
                    log_mutation(MutationOp::Deleted, &path, &result);
                    sink.send(Event::Mutated {
                        req,
                        ns,
                        op: MutationOp::Deleted,
                        path,
                        result,
                    });
                });
            }
            Command::PeekMessages {
                req,
                ns,
                source,
                from_seq,
                count,
            } => {
                let (sink, state) = (sink.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    let result = Box::pin(peek_rows(&state, ns, None, &source, from_seq, count))
                        .await
                        .map(|rows| rows.iter().map(from_peeked).collect());
                    if let Err(e) = &result {
                        tracing::error!("peek from '{source}' failed: {e}");
                    }
                    sink.send(Event::Messages {
                        completed_at: time::OffsetDateTime::now_utc(),
                        req,
                        ns,
                        source,
                        from_seq,
                        received: false,
                        result,
                    });
                });
            }
            Command::OpenArchive(session) => {
                tokio::spawn(Box::pin(archive_reader::run(Arc::clone(&state), session)));
            }
            Command::InspectMessages {
                req,
                generation,
                ns,
                source,
                from_seq,
                count,
                payload_budget,
                reply,
            } => {
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let result = Box::pin(stop_on_denial(peek_rows(
                        &state,
                        ns,
                        Some(generation),
                        &source,
                        from_seq,
                        count,
                    )))
                    .await
                    .map_err(InspectionError::Broker)
                    .and_then(|rows| peek_inspection::project(&rows, count, payload_budget));
                    let _ = reply.try_send(InspectionPage {
                        req,
                        ns,
                        source,
                        from_seq,
                        result,
                    });
                });
            }
            Command::ReceiveMessages {
                req,
                ns,
                source,
                mode,
                count,
            } => {
                let (sink, state) = (sink.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    let result = match runtime_for(&state, ns).await {
                        Ok(rt) => {
                            let mut rt = rt.lock().await;
                            if lock_owner {
                                let had_receiver = rt.has_delivery_receiver(&source);
                                let result =
                                    rt.receive_once(&source, mode, count, RECEIVE_WAIT).await;
                                if had_receiver && !rt.has_delivery_receiver(&source) {
                                    sink.send(Event::LocksInvalidated {
                                        req,
                                        ns,
                                        source: source.clone(),
                                    });
                                }
                                result
                            } else {
                                rt.receive(&source, mode, count, RECEIVE_WAIT).await
                            }
                        }
                        Err(e) => Err(e),
                    };
                    match &result {
                        Ok(messages) => {
                            tracing::info!("received {} messages from '{source}'", messages.len());
                        }
                        Err(e) => tracing::error!("receive from '{source}' failed: {e}"),
                    }
                    sink.send(Event::Messages {
                        completed_at: time::OffsetDateTime::now_utc(),
                        req,
                        ns,
                        source,
                        from_seq: None,
                        received: true,
                        result,
                    });
                });
            }
            Command::ActOnLocks {
                req,
                ns,
                source,
                selected,
                action,
            } => {
                // Held deliveries can only be used on the existing runtime;
                // never reconnect or open another receiver to mutate a lock.
                let connection = state
                    .lock()
                    .await
                    .namespaces
                    .get(&ns)
                    .and_then(|namespace| {
                        Some((namespace.sb.clone()?, namespace.lock_actions.clone()))
                    });
                let sink = sink.clone();
                tokio::spawn(async move {
                    let mut seen = HashSet::with_capacity(selected.len());
                    let mut entries = Vec::with_capacity(selected.len());
                    let validation = action.validate(&source);
                    for delivery in selected {
                        if !seen.insert(delivery.clone()) {
                            continue;
                        }
                        let outcome = match (&connection, &validation) {
                            (_, Err(error)) => LockOutcome::NotAttempted(error.message.clone()),
                            (Some((runtime, cancellation)), Ok(())) => {
                                try_lock_action(runtime, cancellation, &source, &delivery, &action)
                                    .await
                            }
                            (None, Ok(())) => LockOutcome::Unavailable(
                                "There is no active receiver connection for this namespace.".into(),
                            ),
                        };
                        entries.push(LockEntry { delivery, outcome });
                    }
                    sink.send(Event::LocksFinished {
                        req,
                        ns,
                        source,
                        report: LockReport { action, entries },
                    });
                });
            }
            Command::SendMessages {
                req,
                ns,
                target,
                messages,
            } => {
                start_publish(&sink, &state, req, ns, target, messages, None).await;
            }
            Command::AdvancedBulk(job) => job.start(&state).await,
            Command::SendImportedBatch {
                op,
                route,
                target,
                batch,
                progress,
            } => {
                batch_publish::start(&sink, &state, op, route, target, batch, progress).await;
            }
            Command::StatelessWrite {
                op,
                route,
                target,
                write,
                phase,
            } => {
                let connected = state
                    .lock()
                    .await
                    .namespaces
                    .get(&route.ns)
                    .filter(|namespace| namespace.generation == route.generation)
                    .map(|namespace| {
                        (
                            namespace.conn.clone(),
                            namespace.sb.clone(),
                            namespace.lock_actions.clone(),
                        )
                    });
                let sink = sink.clone();
                tokio::spawn(async move {
                    use crate::{StatelessReceipt as Receipt, StatelessWrite as Write};
                    let worker_phase = phase.clone();
                    let destination = target.clone();
                    let worker = tokio::spawn(async move {
                        let Some((connection, runtime, cancellation)) = connected else {
                            return Receipt::NotSent;
                        };
                        if let Write::Complete { source, delivery } = write {
                            let Some(runtime) = runtime else {
                                return Receipt::NotSent;
                            };
                            let mut runtime = runtime.lock().await;
                            if cancellation.is_cancelled() || !worker_phase.begin(None) {
                                return Receipt::NotSent;
                            }
                            let receipt = match runtime
                                .act_on_lock(
                                    &source,
                                    &delivery,
                                    &LockAction::Settle(Disposition::Complete),
                                )
                                .await
                            {
                                LockOutcome::Settled => Receipt::Completed,
                                LockOutcome::Submitted => Receipt::Submitted,
                                LockOutcome::Uncertain(_) | LockOutcome::ReceiverLost(_) => {
                                    Receipt::Unknown {
                                        destination_id: None,
                                    }
                                }
                                _ => Receipt::NotSent,
                            };
                            worker_phase.finish(&receipt);
                            return receipt;
                        }
                        let setup = prepare_publish(async {
                            let mut runtime =
                                Box::pin(connection.connect(ConnectionPurpose::Publish)).await?;
                            runtime.prepare_publish(&destination).await?;
                            Ok(runtime)
                        })
                        .await;
                        let Ok(mut runtime) = setup else {
                            return Receipt::NotSent;
                        };
                        let receipt =
                            Box::pin(runtime.stateless_write(&destination, write, &worker_phase))
                                .await;
                        worker_phase.finish(&receipt);
                        tokio::spawn(async move { runtime.shutdown().await });
                        receipt
                    });
                    let receipt = worker
                        .await
                        .unwrap_or_else(|_| phase.stop().unwrap_or(Receipt::NotSent));
                    sink.send(Event::StatelessWriteFinished {
                        op,
                        route,
                        target,
                        receipt,
                    });
                });
            }
            Command::ScheduleMessages {
                req,
                ns,
                target,
                messages,
                enqueue_at,
            } => {
                start_publish(&sink, &state, req, ns, target, messages, Some(enqueue_at)).await;
            }
            Command::CancelScheduled {
                req,
                ns,
                target,
                sequence_number,
            } => {
                let (sink, state) = (sink.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    let result = match runtime_for(&state, ns).await {
                        Ok(rt) => {
                            rt.lock()
                                .await
                                .cancel_scheduled(&target, sequence_number)
                                .await
                        }
                        Err(e) => Err(e),
                    };
                    if let Err(e) = &result {
                        tracing::error!("cancel scheduled on '{target}' failed: {e}");
                    }
                    sink.send(Event::ScheduledCancelled {
                        req,
                        ns,
                        target,
                        sequence_number,
                        result,
                    });
                });
            }
            Command::ReceiveDeferred {
                req,
                ns,
                source,
                sequence_numbers,
            } => {
                let (sink, state) = (sink.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    let result = match runtime_for(&state, ns).await {
                        Ok(rt) => {
                            let mut rt = rt.lock().await;
                            let had_receiver = rt.has_delivery_receiver(&source);
                            let result = rt.receive_deferred(&source, sequence_numbers).await;
                            if had_receiver && !rt.has_delivery_receiver(&source) {
                                sink.send(Event::LocksInvalidated {
                                    req,
                                    ns,
                                    source: source.clone(),
                                });
                            }
                            result
                        }
                        Err(e) => Err(e),
                    };
                    if let Err(e) = &result {
                        tracing::error!("receive deferred from '{source}' failed: {e}");
                    }
                    sink.send(Event::Messages {
                        completed_at: time::OffsetDateTime::now_utc(),
                        req,
                        ns,
                        source,
                        from_seq: None,
                        received: true,
                        result,
                    });
                });
            }
            Command::BrowseSession {
                req,
                ns,
                source,
                session_id,
                count,
            } => {
                let (sink, state) = (sink.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    let result = match runtime_for(&state, ns).await {
                        Ok(rt) => {
                            let mut rt = rt.lock().await;
                            lease_request(lock_owner, rt.browse_session(&source, session_id, count))
                                .await
                        }
                        Err(e) => Err(e),
                    };
                    match &result {
                        Ok(s) => tracing::info!(
                            "browsed session '{}' on '{source}' ({} message(s))",
                            s.session_id,
                            s.messages.len()
                        ),
                        Err(e) => tracing::error!("browse session on '{source}' failed: {e}"),
                    }
                    sink.send(Event::Session {
                        req,
                        ns,
                        source,
                        result,
                    });
                });
            }
            Command::ReceiveSession {
                req,
                ns,
                source,
                lease_id,
                count,
                sequence_numbers,
            } => {
                let (sink, state) = (sink.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    let result = match runtime_for(&state, ns).await {
                        Ok(rt) => {
                            let mut rt = rt.lock().await;
                            lease_request(
                                lock_owner,
                                rt.receive_session(
                                    &source,
                                    lease_id,
                                    count,
                                    sequence_numbers,
                                    RECEIVE_WAIT,
                                    !lock_owner,
                                ),
                            )
                            .await
                        }
                        Err(e) => Err(e),
                    };
                    sink.send(Event::Session {
                        req,
                        ns,
                        source,
                        result,
                    });
                });
            }
            Command::RenewSession {
                req,
                ns,
                source,
                lease_id,
                lock_token,
            } => {
                let (sink, state) = (sink.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    let result = match runtime_for(&state, ns).await {
                        Ok(rt) => {
                            let mut rt = rt.lock().await;
                            lease_request(
                                lock_owner,
                                rt.renew_session(&source, lease_id, lock_token),
                            )
                            .await
                        }
                        Err(e) => Err(e),
                    };
                    sink.send(Event::Session {
                        req,
                        ns,
                        source,
                        result,
                    });
                });
            }
            Command::SessionState {
                req,
                target,
                change,
            } => {
                let (sink, state) = (sink.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    // A state operation must use the existing held receiver,
                    // never connect to a replacement namespace to run it.
                    let runtime = state
                        .lock()
                        .await
                        .namespaces
                        .get(&target.ns)
                        .and_then(|namespace| namespace.sb.clone());
                    let result = if let Some(runtime) = runtime {
                        let mut runtime = runtime.lock().await;
                        lease_request(lock_owner, runtime.session_state(&target, change)).await
                    } else {
                        Err(
                            BackendError::new("the session is no longer held; accept it again")
                                .into(),
                        )
                    };
                    sink.send(Event::SessionState {
                        req,
                        target,
                        result,
                    });
                });
            }
            Command::SettleSessionMessage {
                req,
                ns,
                source,
                lease_id,
                lock_token,
                disposition,
            } => {
                let (sink, state) = (sink.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    let result = match runtime_for(&state, ns).await {
                        Ok(rt) => {
                            let mut rt = rt.lock().await;
                            lease_request(
                                lock_owner,
                                rt.settle_session(
                                    &source,
                                    lease_id,
                                    &lock_token,
                                    disposition.clone(),
                                ),
                            )
                            .await
                        }
                        Err(e) => Err(e),
                    };
                    sink.send(Event::SessionSettled {
                        req,
                        ns,
                        source,
                        lease_id,
                        lock_token,
                        disposition,
                        result,
                    });
                });
            }
            Command::ReleaseSession {
                ns,
                source,
                lease_id,
            } => {
                let (state, sink) = (Arc::clone(&state), sink.clone());
                tokio::spawn(async move {
                    // Cleanup must not create a new AMQP connection.
                    let rt = state
                        .lock()
                        .await
                        .namespaces
                        .get(&ns)
                        .and_then(|nss| nss.sb.clone());
                    if let Some(rt) = rt {
                        rt.lock().await.release_session(&source, lease_id).await;
                        (sink.repaint)();
                    }
                });
            }
            Command::ExportNamespace { req, ns, path } => {
                spawn_op(&sink, &state, ns, move |client, sink| async move {
                    let result = match client {
                        Ok(client) => export_namespace(&client, &path).await,
                        Err(error) => Err(error),
                    };
                    sink.send(Event::NamespaceTransfer { req, ns, result });
                });
            }
            Command::ReadNamespaceExport { ns, reply } => {
                let client = management_client_for(&state, ns).await;
                tokio::spawn(async move {
                    let result = match client {
                        Ok(client) => sift_mgmt::transfer::export(&client)
                            .await
                            .map_err(Into::into),
                        Err(error) => Err(error),
                    };
                    let _ = reply.try_send(result);
                });
            }
            Command::ReadNamespaceImportReview {
                ns,
                export,
                policy,
                reply,
            } => {
                let client = management_client_for(&state, ns).await;
                tokio::spawn(async move {
                    let result = match client {
                        Ok(client) => sift_mgmt::transfer::review_import(&client, &export, policy)
                            .await
                            .map_err(Into::into),
                        Err(error) => Err(error),
                    };
                    let _ = reply.try_send(result);
                });
            }
            Command::ApplyNamespaceImport {
                ns,
                review,
                deadline,
                reply,
            } => {
                let client = management_client_for(&state, ns).await;
                tokio::spawn(async move {
                    let result = match client {
                        Ok(client) => sift_mgmt::transfer::apply_reviewed_import(
                            &client,
                            *review,
                            Some(deadline),
                        )
                        .await
                        .map_err(Into::into),
                        Err(error) => Err(error),
                    };
                    let _ = reply.try_send(result);
                });
            }
            Command::ReviewNamespaceImport {
                req,
                ns,
                generation,
                path,
                policy,
            } => {
                let (sink, state) = (sink.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    let result = namespace_import::review(&state, ns, generation, path, policy)
                        .await
                        .map(Box::new);
                    sink.send(Event::NamespaceImportReviewed { req, result });
                });
            }
            Command::ApplyReviewedNamespaceImport { req, review } => {
                let (sink, state) = (sink.clone(), Arc::clone(&state));
                tokio::spawn(async move {
                    let result = namespace_import::apply(&state, *review).await;
                    sink.send(Event::NamespaceImportApplied { req, result });
                });
            }
            Command::StartPurge { op, ns, source } => {
                start_op(&sink, &state, ns, op, OpKind::Purge, source, None).await;
            }
            Command::StartResubmit {
                op,
                ns,
                source,
                target,
            } => {
                start_op(
                    &sink,
                    &state,
                    ns,
                    op,
                    OpKind::Resubmit,
                    source,
                    Some(target),
                )
                .await;
            }
            Command::ReplaySelected {
                op,
                ns,
                source,
                selected,
            } => {
                selected_replay::start(&sink, &state, op, ns, source, selected).await;
            }
            Command::ReplayRouted {
                op,
                source,
                plan,
                progress,
            } => {
                routed_replay::start(&sink, &state, op, source, plan, progress, lock_owner).await;
            }
            Command::CancelOp(op) => {
                if let Some((_, token)) = state.lock().await.ops.get(&op) {
                    tracing::info!("cancelling operation {op:?}");
                    token.cancel();
                }
            }
            Command::UpdateRetryConfig(config) => {
                let effective = config.clamped();
                retry.set(effective);
                tracing::debug!(
                    count = effective.count,
                    backoff_ms = effective.backoff_ms,
                    "updated management read-only retry policy"
                );
            }
            Command::Shutdown => break,
        }
    }
    let runtimes = {
        let mut guard = state.lock().await;
        for (_, token) in guard.ops.values() {
            token.cancel();
        }
        for (_, token) in guard.pending_connections.values() {
            token.cancel();
        }
        for namespace in guard.namespaces.values() {
            namespace.lock_actions.cancel();
        }
        guard.pending_connections.clear();
        disconnect_cleanup.append(&mut guard.retired_cleanup);
        std::mem::take(&mut guard.namespaces)
            .into_values()
            .filter_map(|ns| ns.sb)
            .collect::<Vec<_>>()
    };
    for runtime in runtimes {
        disconnect_cleanup.push(tokio::spawn(close_runtime(runtime)));
    }
    for task in disconnect_cleanup {
        let _ = task.await;
    }
    tracing::debug!("backend runtime stopped");
}

pub(crate) async fn try_lock_action(
    runtime: &Mutex<SbRuntime>,
    cancellation: &CancellationToken,
    source: &MessageSource,
    delivery: &HeldDelivery,
    action: &LockAction,
) -> LockOutcome {
    let runtime = tokio::select! {
        biased;
        () = cancellation.cancelled() => None,
        mut runtime = runtime.lock() => {
            if cancellation.is_cancelled() {
                None
            } else {
                // Never interrupt an attempt once begun.
                Some(runtime.act_on_lock(source, delivery, action).await)
            }
        }
    };
    runtime.unwrap_or_else(|| {
        LockOutcome::NotAttempted(
            "The namespace disconnected before this delivery was attempted.".into(),
        )
    })
}

async fn close_runtime(runtime: Arc<Mutex<SbRuntime>>) {
    if tokio::time::timeout(CLEANUP_WAIT, async {
        runtime.lock().await.shutdown().await;
    })
    .await
    .is_err()
    {
        tracing::warn!("AMQP cleanup exceeded its deadline");
    }
}

/// Spawn a purge or resubmit operation on a dedicated AMQP connection (so a
/// long drain never blocks the shared runtime's mutex), reporting progress and
/// honoring cancellation.
async fn start_op(
    sink: &EventSink,
    state: &SharedState,
    ns: NamespaceId,
    op: OpId,
    kind: OpKind,
    source: MessageSource,
    target: Option<EntityPath>,
) {
    let (sink, state) = (sink.clone(), Arc::clone(state));
    let token = CancellationToken::new();
    let target_label = source.to_string();

    let conn = {
        let mut guard = state.lock().await;
        let Some(nss) = guard.namespaces.get(&ns) else {
            sink.send(Event::OpFinished {
                op,
                ns,
                result: Err(BackendError::new("not connected to this namespace")),
                cancelled: false,
            });
            return;
        };
        let conn = nss.conn.clone();
        // Register in command order so a following Cancel or Disconnect can
        // stop this operation before its task starts.
        guard.ops.insert(op, (ns, token.clone()));
        sink.send(Event::OpProgress {
            op,
            ns,
            kind,
            done: 0,
            target: target_label.clone(),
        });
        conn
    };

    let progress = sink.clone();
    let worker = tokio::spawn(async move {
        run_op(
            &conn,
            op,
            ns,
            kind,
            &source,
            target.as_ref(),
            &token,
            &progress,
        )
        .await
    });
    tokio::spawn(async move {
        let (result, cancelled) =
            match worker.await.unwrap_or_else(|error| {
                tracing::error!(?op, %ns, panicked = error.is_panic(), "bulk task stopped");
                Err(BackendError::new(
                    "The background operation stopped. Refresh the source and check the destination before retrying.",
                ))
            }) {
                Ok((summary, cancelled)) => (Ok(summary), cancelled),
                Err(error) => (Err(error), false),
            };
        state.lock().await.ops.remove(&op);

        match &result {
            Ok(summary) => tracing::info!(
                "{} finished: {} messages from '{target_label}'{}",
                kind.verb(),
                summary.processed,
                if cancelled { " (cancelled)" } else { "" }
            ),
            Err(e) => tracing::error!("{} of '{target_label}' failed: {e}", kind.verb()),
        }
        sink.send(Event::OpFinished {
            op,
            ns,
            result,
            cancelled,
        });
    });
}

#[allow(clippy::too_many_arguments)] // internal orchestration helper
async fn run_op(
    conn: &MessagingConnection,
    op: OpId,
    ns: NamespaceId,
    kind: OpKind,
    source: &MessageSource,
    target: Option<&EntityPath>,
    token: &CancellationToken,
    sink: &EventSink,
) -> Result<(OpSummary, bool), BackendError> {
    source.require_receivable()?;
    conn.check_scope(&source.entity)?;
    if let Some(target) = target {
        conn.check_scope(target)?;
    }
    if kind == OpKind::Resubmit && source.replay_destination().as_ref() != target {
        return Err(BackendError::new(
            "Resubmit requires the regular dead-letter source and its replay destination.",
        ));
    }
    let mut processed: u64 = 0;
    let target_label = source.to_string();
    let purpose = match kind {
        OpKind::Purge => ConnectionPurpose::Standard,
        OpKind::Resubmit => ConnectionPurpose::Publish,
    };
    let runtime = tokio::select! {
        biased;
        () = token.cancelled() => None,
        result = conn.connect(purpose) => Some(result?),
    };
    let cancelled = if let Some(mut rt) = runtime {
        let outcome = async {
            let mut empty_streak = 0;
            while empty_streak < OP_EMPTY_STREAK {
                // Neither operation should consume anything while waiting for
                // delivery. Cancel at the next message boundary, never midway
                // through sending and settling a resubmitted message.
                let batch = tokio::select! {
                    biased;
                    () = token.cancelled() => return Ok(true),
                    result = rt.receive(source, ReceiveMode::PeekLock, OP_BATCH, OP_WAIT) => result?,
                };
                if batch.is_empty() {
                    empty_streak += 1;
                    continue;
                }
                empty_streak = 0;
                for message in batch {
                    if token.is_cancelled() {
                        return Ok(true);
                    }
                    let lock = message.lock_token.as_deref().ok_or_else(|| {
                        BackendError::new("the broker did not lock a message for the bulk operation")
                    })?;
                    if let Some(target) = target {
                        if !rt.resubmit_locked(source, target, lock, token).await? {
                            return Ok(true);
                        }
                    } else {
                        rt.complete_bulk_delivery(source, lock).await?;
                    }
                    processed += 1;
                }
                if !token.is_cancelled() {
                    sink.send(Event::OpProgress {
                        op,
                        ns,
                        kind,
                        done: processed,
                        target: target_label.clone(),
                    });
                }
            }
            Ok(false)
        }
        .await;
        close_drain(outcome, rt.shutdown()).await?
    } else {
        true
    };

    Ok((
        OpSummary {
            kind,
            processed,
            target: target_label,
        },
        cancelled,
    ))
}

/// Keep the processing outcome even if a cancel arrives during link teardown.
async fn close_drain(
    outcome: Result<bool, BackendError>,
    cleanup: impl Future<Output = ()>,
) -> Result<bool, BackendError> {
    cleanup.await;
    outcome
}

/// Look up the namespace's management client and run `op` on a fresh task.
fn spawn_op<F, Fut>(sink: &EventSink, state: &SharedState, ns: NamespaceId, op: F)
where
    F: FnOnce(Result<Arc<ManagementClient>, BackendError>, EventSink) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send,
{
    let (sink, state) = (sink.clone(), Arc::clone(state));
    tokio::spawn(async move {
        op(management_client_for(&state, ns).await, sink).await;
    });
}

async fn management_client_for(
    state: &SharedState,
    ns: NamespaceId,
) -> Result<Arc<ManagementClient>, BackendError> {
    management_client_at_generation(state, ns, None).await
}

async fn management_client_at_generation(
    state: &SharedState,
    ns: NamespaceId,
    generation: Option<RequestId>,
) -> Result<Arc<ManagementClient>, BackendError> {
    let guard = state.lock().await;
    let namespace = guard
        .namespaces
        .get(&ns)
        .filter(|namespace| generation.is_none_or(|generation| namespace.generation == generation))
        .ok_or_else(|| BackendError::new("Not connected to this namespace."))?;
    namespace.mgmt.clone().ok_or_else(|| {
        BackendError::new(
            "Namespace and entity management are unavailable on a messaging-only connection.",
        )
    })
}

/// Get the namespace's AMQP runtime, establishing the connection on first use.
async fn runtime_for(
    state: &SharedState,
    ns: NamespaceId,
) -> Result<Arc<Mutex<SbRuntime>>, BackendError> {
    runtime_at_generation(state, ns, None).await
}

async fn runtime_at_generation(
    state: &SharedState,
    ns: NamespaceId,
    generation: Option<RequestId>,
) -> Result<Arc<Mutex<SbRuntime>>, BackendError> {
    let conn = {
        let guard = state.lock().await;
        let Some(nss) = guard
            .namespaces
            .get(&ns)
            .filter(|nss| generation.is_none_or(|expected| nss.generation == expected))
        else {
            return Err(BackendError::new("not connected to this namespace"));
        };
        if let Some(sb) = &nss.sb {
            return Ok(Arc::clone(sb));
        }
        Arc::clone(&nss.conn)
    };

    let runtime = Arc::new(Mutex::new(conn.connect(ConnectionPurpose::Standard).await?));
    let result = {
        let mut guard = state.lock().await;
        match guard.namespaces.get_mut(&ns) {
            Some(nss) if Arc::ptr_eq(&conn, &nss.conn) => {
                // Another task may have created this generation's runtime.
                if let Some(existing) = &nss.sb {
                    Ok(Arc::clone(existing))
                } else {
                    nss.sb = Some(Arc::clone(&runtime));
                    Ok(Arc::clone(&runtime))
                }
            }
            _ => Err(BackendError::new(
                "The namespace connection changed. Try the operation again.",
            )),
        }
    };
    if !result
        .as_ref()
        .is_ok_and(|selected| Arc::ptr_eq(selected, &runtime))
    {
        runtime.lock().await.shutdown().await;
    }
    result
}

enum MutationGuard {
    Status(sift_mgmt::EntityStatus),
    ReviewedRule(Box<sift_mgmt::RuleInfo>),
}

async fn mutate(
    sink: &EventSink,
    state: &SharedState,
    ns: NamespaceId,
    req: RequestId,
    op: MutationOp,
    desc: EntityDescription,
    guard: Option<MutationGuard>,
) {
    // Capture the connection when dispatching the command, and always send
    // its terminal reply so the UI can release the write reservation.
    let client = management_client_for(state, ns).await;
    let sink = sink.clone();
    tokio::spawn(async move {
        let path = desc.path();
        let result = async {
            let client = client?;
            // Atom PUT includes Status even when the editor didn't change it.
            if let Some(MutationGuard::Status(expected)) = guard
                && get_entity(&client, &path).await?.status() != Some(expected)
            {
                return Err(BackendError::new(
                    "The entity status changed. Reopen the editor with the latest status before saving.",
                ));
            }
            let reviewed = match &guard {
                Some(MutationGuard::ReviewedRule(rule)) => Some(&rule.properties),
                _ => None,
            };
            apply_mutation(&client, op, desc, reviewed).await.map(Some)
        }.await;
        log_mutation(op, &path, &result);
        sink.send(Event::Mutated {
            req,
            ns,
            op,
            path,
            result,
        });
    });
}

fn log_mutation(
    op: MutationOp,
    path: &EntityPath,
    result: &Result<Option<EntityInfo>, BackendError>,
) {
    match result {
        Ok(_) => tracing::info!("{op:?} {} '{path}'", path.kind()),
        Err(e) => tracing::error!("{op:?} {} '{path}' failed: {e}", path.kind()),
    }
}

async fn apply_mutation(
    client: &ManagementClient,
    op: MutationOp,
    desc: EntityDescription,
    reviewed: Option<&sift_mgmt::RuleProperties>,
) -> Result<EntityInfo, BackendError> {
    let update = op == MutationOp::Updated;
    Ok(match desc {
        EntityDescription::Queue(p) => EntityInfo::Queue(if update {
            client.update_queue(&p).await?
        } else {
            client.create_queue(&p).await?
        }),
        EntityDescription::Topic(p) => EntityInfo::Topic(if update {
            client.update_topic(&p).await?
        } else {
            client.create_topic(&p).await?
        }),
        EntityDescription::Subscription(p) => EntityInfo::Subscription(if update {
            client.update_subscription(&p).await?
        } else {
            client.create_subscription(&p).await?
        }),
        EntityDescription::Rule(p) => {
            use crate::bridge::ManagementFailure;

            p.filter
                .validate()
                .map_err(|error| BackendError::management(ManagementFailure::Rejected, error))?;
            if update {
                // Rules require replacement. Capture the current rule first,
                // and restore it if creation of the replacement fails.
                let read = || async {
                    Ok(client
                        .list_rules(&p.topic, &p.subscription)
                        .await?
                        .into_iter()
                        .find(|rule| rule.properties.name == p.name))
                };
                let snapshot = || async { read().await.map_err(crate::rule_edit::snapshot_error) };
                let saved = snapshot().await?;
                if let Some(reviewed) = reviewed
                    && saved.as_ref().map(|rule| &rule.properties) != Some(reviewed)
                {
                    return Err(BackendError::management(
                        ManagementFailure::RuleStale,
                        "The reviewed rule changed or disappeared. Refresh before editing.",
                    ));
                }
                let original = saved.ok_or_else(|| {
                    BackendError::management(
                        ManagementFailure::NotFound,
                        format!("rule '{}' was not found; refresh before editing", p.name),
                    )
                })?;
                if original.properties == p {
                    EntityInfo::Rule(original)
                } else {
                    // DELETE is unconditional. Refuse a changed snapshot before
                    // dispatch, without claiming this closes the race atomically.
                    if !matches!(snapshot().await?, Some(current) if current.properties == original.properties)
                    {
                        return Err(BackendError::management(
                            ManagementFailure::RuleStale,
                            "The saved rule changed or disappeared. Refresh before editing.",
                        ));
                    }
                    EntityInfo::Rule(
                        crate::rule_edit::replace(
                            original.properties,
                            p.clone(),
                            || client.delete_rule(&p.topic, &p.subscription, &p.name),
                            |properties| async move { client.create_rule(&properties).await },
                            read,
                        )
                        .await?,
                    )
                }
            } else {
                EntityInfo::Rule(client.create_rule(&p).await?)
            }
        }
    })
}

async fn get_entity(
    client: &ManagementClient,
    path: &EntityPath,
) -> Result<EntityInfo, BackendError> {
    Ok(match path {
        EntityPath::Queue(name) => EntityInfo::Queue(client.get_queue(name).await?),
        EntityPath::Topic(name) => EntityInfo::Topic(client.get_topic(name).await?),
        EntityPath::Subscription { topic, name } => {
            EntityInfo::Subscription(client.get_subscription(topic, name).await?)
        }
        EntityPath::Rule {
            topic,
            subscription,
            name,
        } => {
            let rules = client.list_rules(topic, subscription).await?;
            let rule = rules
                .into_iter()
                .find(|r| &r.properties.name == name)
                .ok_or_else(|| BackendError::new(format!("rule '{name}' was not found")))?;
            EntityInfo::Rule(rule)
        }
    })
}

async fn get_entity_for_write(
    client: &ManagementClient,
    path: &EntityPath,
) -> Result<(EntityInfo, sift_mgmt::EntityRevision), BackendError> {
    let (info, revision) = match path {
        EntityPath::Queue(name) => {
            let (info, revision) = client.get_queue_for_write(name).await?;
            (EntityInfo::Queue(info), revision)
        }
        EntityPath::Topic(name) => {
            let (info, revision) = client.get_topic_for_write(name).await?;
            (EntityInfo::Topic(info), revision)
        }
        EntityPath::Subscription { topic, name } => {
            let (info, revision) = client.get_subscription_for_write(topic, name).await?;
            (EntityInfo::Subscription(info), revision)
        }
        EntityPath::Rule { .. } => {
            return Err(BackendError::new(
                "Conditional topology writes are unavailable for rules.",
            ));
        }
    };
    if info.path() != *path {
        return Err(BackendError::new(
            "The service returned a different entity than requested.",
        ));
    }
    Ok((info, revision))
}

async fn update_at_revision(
    client: &ManagementClient,
    description: EntityDescription,
    revision: &sift_mgmt::EntityRevision,
) -> Result<EntityInfo, BackendError> {
    Ok(match description {
        EntityDescription::Queue(properties) => {
            EntityInfo::Queue(client.update_queue_at(&properties, revision).await?)
        }
        EntityDescription::Topic(properties) => {
            EntityInfo::Topic(client.update_topic_at(&properties, revision).await?)
        }
        EntityDescription::Subscription(properties) => {
            EntityInfo::Subscription(client.update_subscription_at(&properties, revision).await?)
        }
        EntityDescription::Rule(_) => {
            return Err(BackendError::new(
                "Conditional topology writes are unavailable for rules.",
            ));
        }
    })
}

async fn delete_entity(client: &ManagementClient, path: &EntityPath) -> Result<(), BackendError> {
    match path {
        EntityPath::Queue(name) => client.delete_queue(name).await?,
        EntityPath::Topic(name) => client.delete_topic(name).await?,
        EntityPath::Subscription { topic, name } => {
            client.delete_subscription(topic, name).await?;
        }
        EntityPath::Rule {
            topic,
            subscription,
            name,
        } => client.delete_rule(topic, subscription, name).await?,
    }
    Ok(())
}

async fn export_namespace(
    client: &ManagementClient,
    path: &std::path::Path,
) -> Result<String, BackendError> {
    let export = sift_mgmt::transfer::export(client).await?;
    let json = serde_json::to_string_pretty(&export)
        .map_err(|e| BackendError::new(format!("could not serialize export: {e}")))?;
    tokio::fs::write(path, json)
        .await
        .map_err(|e| BackendError::new(format!("could not write {}: {e}", path.display())))?;
    Ok(format!(
        "exported {} entities to {}",
        export.entity_count(),
        path.display()
    ))
}

async fn peek_rows(
    state: &SharedState,
    ns: NamespaceId,
    generation: Option<RequestId>,
    source: &MessageSource,
    from_seq: Option<i64>,
    count: u32,
) -> Result<Vec<azservicebus::ServiceBusPeekedMessage>, BackendError> {
    let runtime = runtime_at_generation(state, ns, generation).await?;
    let reconnect = async {
        let connection = state
            .lock()
            .await
            .namespaces
            .get(&ns)
            .filter(|namespace| {
                namespace
                    .sb
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &runtime))
            })
            .map(|namespace| namespace.conn.clone())
            .ok_or_else(|| BackendError::new("the namespace has disconnected"))?;
        Box::pin(connection.connect(ConnectionPurpose::Standard)).await
    };
    runtime
        .lock()
        .await
        .peek_raw(source, from_seq, count, Box::pin(reconnect))
        .await
}

#[allow(clippy::too_many_lines)] // Validate both authentication paths before publishing one connection.
async fn connect(
    profile: &NamespaceProfile,
    secret: &sift_core::secrets::SecretString,
    retry: SharedRetryConfig,
    previous_runtime: Option<Arc<Mutex<SbRuntime>>>,
) -> Result<(sift_mgmt::NamespaceInfo, NamespaceState), BackendError> {
    let (client, auth, scope, host) = match profile.auth {
        AuthMethod::ConnectionString => {
            if profile.data_scope.is_some() {
                return Err(BackendError::new(
                    "For SAS profiles, set the entity path in the connection string.",
                ));
            }
            let mut conn = NamespaceConnection::parse(secret.expose())
                .map_err(|e| BackendError::new(e.to_string()))?;
            conn.transport = profile.transport;
            if let Some(cloud) = profile.cloud {
                entra_endpoint(conn.endpoint.as_str(), Some(cloud)).map_err(BackendError::new)?;
            }
            let scope = conn
                .data_scope(profile.sas_entity_is_topic)
                .map_err(|e| BackendError::new(e.to_string()))?;
            profile
                .validate_scope_session(scope.as_ref())
                .map_err(BackendError::new)?;
            let host = conn.fully_qualified_namespace.clone();
            let client = if scope.is_none() {
                Some(ManagementClient::new(&conn)?.with_shared_retry(retry))
            } else {
                None
            };
            for warning in &conn.warnings {
                tracing::warn!("{warning}");
            }
            (client, MessagingAuth::Sas(Box::new(conn)), scope, host)
        }
        AuthMethod::AzureAd { .. } | AuthMethod::ServicePrincipal { .. } => {
            let endpoint = profile.endpoint.as_ref().ok_or_else(|| {
                BackendError::new("Enter a namespace host for this Entra ID profile.")
            })?;
            let (endpoint, cloud) =
                entra_endpoint(endpoint.as_str(), profile.cloud).map_err(BackendError::new)?;
            let scope = profile.data_scope.clone();
            profile
                .validate_scope_session(scope.as_ref())
                .map_err(BackendError::new)?;
            if let Some(scope) = &scope {
                scope
                    .validate()
                    .map_err(|e| BackendError::new(e.to_string()))?;
            }
            let host = endpoint.host_str().unwrap_or_default().to_owned();
            let credential = entra_credential(profile, cloud, secret).await?;
            let client = if scope.is_none() {
                Some(
                    ManagementClient::new_with_credential(&endpoint, Arc::clone(&credential))?
                        .with_shared_retry(retry),
                )
            } else {
                None
            };
            let conn = MessagingAuth::Entra {
                namespace: host.clone(),
                transport: profile.transport,
                credential,
            };
            (client, conn, scope, host)
        }
    };
    let conn = Arc::new(MessagingConnection {
        auth,
        scope: scope.map(EntityPath::from),
    });
    let (info, sb, scope_verification) = if let Some(entity) = &conn.scope {
        if let Some(previous) = previous_runtime {
            // A named-session probe needs the exact old lease to be released.
            // Other probes can proceed if the old runtime is busy.
            let runtime = if profile.scope_session_id.is_some() {
                tokio::time::timeout(CLEANUP_WAIT, previous.lock_owned())
                    .await
                    .ok()
            } else {
                previous.try_lock_owned().ok()
            };
            if let Some(mut runtime) = runtime {
                let entity = entity.clone();
                tokio::spawn(async move { runtime.release_session_for_probe(entity).await })
                    .await
                    .map_err(|_| BackendError::new("Releasing the previous session failed."))?;
            }
        }
        let mut runtime = tokio::time::timeout(
            PUBLISH_SETUP_WAIT,
            conn.connect(ConnectionPurpose::Standard),
        )
        .await
        .map_err(|_| BackendError::new("Opening the scoped AMQP connection timed out."))??;
        let verification = runtime
            .verify_entity(entity, profile.scope_session_id.as_deref())
            .await?;
        (
            sift_mgmt::NamespaceInfo {
                name: host,
                ..Default::default()
            },
            Some(Arc::new(Mutex::new(runtime))),
            Some(verification),
        )
    } else {
        let client = client
            .as_ref()
            .ok_or_else(|| BackendError::new("Missing namespace management connection."))?;
        let mut info = client.get_namespace_info().await.map_err(|error| {
            let forbidden = matches!(error, sift_mgmt::MgmtError::Forbidden { .. });
            let mut error = BackendError::from(error);
            if forbidden {
                let hint = if matches!(profile.auth, AuthMethod::ConnectionString) {
                    " To try messaging on a known entity, use an entity-scoped SAS connection string."
                } else {
                    " To try messaging on a known entity, select its queue, topic, or subscription under Access."
                };
                error.message.push_str(hint);
            }
            error
        })?;
        info.namespace_host = crate::archive::namespace_host(&host);
        (info, None, None)
    };
    Ok((
        info,
        NamespaceState {
            generation: RequestId(0),
            mgmt: client.map(Arc::new),
            conn,
            sb,
            scope_verification,
            lock_actions: CancellationToken::new(),
        },
    ))
}

async fn entra_credential(
    profile: &NamespaceProfile,
    cloud: sift_core::connection::AzureCloud,
    secret: &sift_core::secrets::SecretString,
) -> Result<Arc<dyn azure_core::credentials::TokenCredential>, BackendError> {
    use sift_mgmt::auth;
    let (credential, help) = match &profile.auth {
        AuthMethod::AzureAd { tenant_id } => {
            auth::check_cli_cloud(cloud)
                .await
                .map_err(BackendError::new)?;
            (
                auth::cloud_cli(tenant_id.clone(), cloud),
                auth::SIGN_IN_HELP,
            )
        }
        AuthMethod::ServicePrincipal {
            tenant_id,
            client_id,
        } => {
            if profile.cloud.is_none()
                || tenant_id.is_nil()
                || client_id.is_nil()
                || secret.is_empty()
            {
                return Err(BackendError::new(
                    "Select an Azure cloud and enter a tenant ID, client ID, and service principal secret.",
                ));
            }
            (
                auth::service_principal(
                    cloud,
                    &tenant_id.to_string(),
                    client_id.to_string(),
                    secret,
                ),
                auth::PRINCIPAL_HELP,
            )
        }
        AuthMethod::ConnectionString => unreachable!("matched Entra methods only"),
    };
    let credential = credential.map_err(|_| BackendError::new(help))?;
    credential
        .get_token(&[auth::SERVICE_BUS_SCOPE], None)
        .await
        .map_err(|_| BackendError::new(help))?;
    Ok(credential)
}

/// Publish a validated candidate and its event in one generation-checked
/// critical section. No cancellable await follows publication, and the old
/// runtime's cleanup remains tracked through application shutdown.
async fn finish_connect(
    sink: &EventSink,
    state: &SharedState,
    req: RequestId,
    ns: NamespaceId,
    profile_name: &str,
    candidate: Result<(sift_mgmt::NamespaceInfo, NamespaceState), BackendError>,
) {
    let mut guard = state.lock().await;
    if !guard
        .pending_connections
        .get(&ns)
        .is_some_and(|(current, token)| *current == req && !token.is_cancelled())
    {
        return;
    }
    guard.pending_connections.remove(&ns);
    // The authenticated generation still needs this proof after event delivery.
    let scope = candidate.as_ref().ok().and_then(|(_, namespace)| {
        namespace
            .conn
            .scope
            .clone()
            .zip(namespace.scope_verification.clone())
    });
    let result = candidate.map(|(info, mut namespace)| {
        namespace.generation = req;
        guard.cancel_namespace_ops(ns);
        if let Some(NamespaceState {
            sb: Some(runtime), ..
        }) = guard.namespaces.insert(ns, namespace)
        {
            guard.retired_cleanup.retain(|task| !task.is_finished());
            guard
                .retired_cleanup
                .push(tokio::spawn(close_runtime(runtime)));
        }
        info
    });
    match &result {
        Ok(info) => tracing::info!(namespace = %info.name, profile = %profile_name, "connected"),
        Err(error) => tracing::error!(profile = %profile_name, %error, "connection failed"),
    }
    match (scope, result) {
        (Some((entity, verification)), Ok(info)) => sink.send(Event::ConnectedEntity {
            req,
            ns,
            host: info.name,
            entity,
            session_id: verification.session_id,
            requires_session: verification.requires_session,
        }),
        (_, result) => sink.send(Event::Connected { req, ns, result }),
    }
}

enum ConnectMode {
    Standard,
    Interactive,
    LockOwner,
}

async fn begin_connect(
    sink: &EventSink,
    state: &SharedState,
    retry: &SharedRetryConfig,
    req: RequestId,
    profile: NamespaceProfile,
    secret: sift_core::secrets::SecretString,
    mode: ConnectMode,
) {
    let cancellation = CancellationToken::new();
    let previous_runtime = {
        let mut guard = state.lock().await;
        if let Some((_, previous)) = guard
            .pending_connections
            .insert(profile.id, (req, cancellation.clone()))
        {
            previous.cancel();
        }
        guard
            .namespaces
            .get(&profile.id)
            .and_then(|namespace| namespace.sb.clone())
    };
    let (sink, state, retry) = (sink.clone(), Arc::clone(state), retry.clone());
    tokio::spawn(async move {
        let ns = profile.id;
        let result = tokio::select! {
            () = cancellation.cancelled() => Err(BackendError::new("Connection cancelled.")),
            result = async {
                if matches!(mode, ConnectMode::Interactive) {
                    let endpoint = profile.endpoint.as_ref()
                        .ok_or_else(|| BackendError::new("Enter a namespace host before signing in."))?;
                    let (_, cloud) = entra_endpoint(endpoint.as_str(), profile.cloud).map_err(BackendError::new)?;
                    sift_mgmt::auth::check_cli_cloud(cloud).await.map_err(BackendError::new)?;
                    sign_in(&profile.auth).await?;
                }
                let candidate = connect(&profile, &secret, retry, previous_runtime).await?;
                if matches!(mode, ConnectMode::LockOwner) && candidate.1.scope_verification.as_ref().is_some_and(|verification| !verification.receive_verified) {
                    return Err(BackendError::new("Unauthorized: a verified receive link is required."));
                }
                Ok(candidate)
            } => result,
        };
        finish_connect(&sink, &state, req, ns, &profile.name, result).await;
    });
}

/// Launch the Azure CLI's supported browser sign-in flow without exposing its
/// output (which may contain account or token data) to application logs.
async fn sign_in(auth: &AuthMethod) -> Result<(), BackendError> {
    let AuthMethod::AzureAd { tenant_id } = auth else {
        return Err(BackendError::new(
            "Select Microsoft Entra ID authentication first.",
        ));
    };
    sift_mgmt::auth::validate_tenant(tenant_id.as_deref()).map_err(BackendError::new)?;
    let mut command = sift_mgmt::auth::azure_cli_command()
        .map_err(|_| BackendError::new(sift_mgmt::auth::SIGN_IN_HELP))?;
    command.args(["login", "--allow-no-subscriptions", "--output", "none"]);
    command
        .env("AZURE_CORE_LOGIN_EXPERIENCE_V2", "off")
        .env("AZURE_CORE_ENABLE_BROKER_ON_WINDOWS", "false");
    if let Some(tenant) = tenant_id {
        command.args(["--tenant", tenant]);
    }
    command
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let status = tokio::time::timeout(std::time::Duration::from_mins(5), command.status())
        .await
        .map_err(|_| BackendError::new("Sign-in timed out. Choose Sign in to try again."))?
        .map_err(|_| {
            BackendError::new(
                "Azure CLI was not found. Install Azure CLI 2.54 or newer to sign in.",
            )
        })?;
    if !status.success() {
        return Err(BackendError::new(
            "Sign-in did not finish. Check the browser and your tenant, then try again.",
        ));
    }
    Ok(())
}

#[cfg(all(test, any(unix, windows)))]
mod sign_in_contract;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn disconnected_management_operations_still_send_terminal_results() {
        let (backend, events) = spawn(Arc::new(|| {}));
        let ns = NamespaceId::new_v4();
        let update = backend.next_request();
        let import = backend.next_request();
        backend.send(Command::UpdateEntityIfStatusUnchanged {
            req: update,
            ns,
            desc: EntityDescription::Queue(sift_mgmt::QueueProperties::default()),
        });
        backend.send(Command::ReviewNamespaceImport {
            req: import,
            ns,
            generation: RequestId(0),
            policy: sift_mgmt::ImportPolicy::Overwrite,
            path: "unused.json".into(),
        });
        let mut finished = Vec::new();
        for _ in 0..2 {
            let event = events
                .recv_timeout(Duration::from_secs(3))
                .expect("terminal reply");
            match event {
                Event::Mutated {
                    req,
                    ns: target,
                    result: Err(_),
                    ..
                } => {
                    assert_eq!(target, ns);
                    finished.push(req);
                }
                Event::NamespaceImportReviewed {
                    req,
                    result: Err(_),
                } => finished.push(req),
                _ => panic!("unexpected event: {event:?}"),
            }
        }
        assert!(finished.contains(&update) && finished.contains(&import));
        backend.send(Command::Shutdown);
    }

    fn sink() -> (EventSink, crossbeam_channel::Receiver<Event>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        (
            EventSink {
                evt_tx: tx,
                repaint: Arc::new(|| {}),
            },
            rx,
        )
    }

    fn candidate(name: &str) -> (sift_mgmt::NamespaceInfo, NamespaceState) {
        let connection = NamespaceConnection::parse(
            "Endpoint=sb://test.servicebus.windows.net/;SharedAccessKeyName=test;SharedAccessKey=dGVzdA==",
        )
        .expect("test connection parses");
        (
            sift_mgmt::NamespaceInfo {
                name: name.into(),
                ..Default::default()
            },
            NamespaceState {
                generation: RequestId(0),
                mgmt: Some(Arc::new(
                    ManagementClient::new(&connection).expect("client builds"),
                )),
                conn: Arc::new(MessagingConnection {
                    auth: MessagingAuth::Sas(Box::new(connection)),
                    scope: None,
                }),
                sb: None,
                scope_verification: None,
                lock_actions: CancellationToken::new(),
            },
        )
    }

    #[tokio::test]
    async fn desktop_namespace_import_invalidates_changed_bytes_and_connection_generation() {
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback");
        let address = listener.local_addr().expect("local address");
        let connection = NamespaceConnection::parse(&format!(
            "Endpoint=sb://127.0.0.1:1;SharedAccessKeyName=test;SharedAccessKey=dGVzdA==;\
             UseDevelopmentEmulator=true;ManagementEndpoint=http://{address}/"
        ))
        .expect("emulator fixture");
        let state: SharedState = Arc::default();
        let ns = NamespaceId::new_v4();
        let mut namespace = candidate("fixture").1;
        namespace.mgmt = Some(Arc::new(
            ManagementClient::new(&connection).expect("management client"),
        ));
        namespace.conn = Arc::new(MessagingConnection {
            auth: MessagingAuth::Sas(Box::new(connection)),
            scope: None,
        });
        state.lock().await.namespaces.insert(ns, namespace);
        let peer = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().expect("review request");
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("read timeout");
                let mut input = BufReader::new(&stream).lines();
                assert!(
                    input
                        .next()
                        .expect("GET")
                        .expect("line")
                        .starts_with("GET /orders?")
                );
                for header in input {
                    if header.expect("header").is_empty() {
                        break;
                    }
                }
                write!(
                    stream,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .expect("missing queue");
            }
            listener
        });
        let dir = tempfile::tempdir().expect("fixture directory");
        let path = dir.path().join("review.json");
        let contents = r#"{"sift_export_version":1,"queues":[{"name":"orders"}]}"#;
        std::fs::write(&path, contents).expect("input");
        for change_file in [true, false] {
            let reviewed = namespace_import::review(
                &state,
                ns,
                RequestId(0),
                path.clone(),
                sift_mgmt::ImportPolicy::Skip,
            )
            .await
            .expect("review");
            assert!(reviewed.review().can_apply());
            assert_eq!(
                reviewed.review().rows()[0].decision,
                sift_mgmt::transfer::ImportDecision::Create
            );
            if change_file {
                // Even semantically identical JSON must not reuse a byte approval.
                std::fs::write(&path, format!("{contents}\n")).expect("changed file");
            } else {
                state
                    .lock()
                    .await
                    .namespaces
                    .get_mut(&ns)
                    .expect("connected")
                    .generation = RequestId(1);
            }
            let error = tokio::time::timeout(
                Duration::from_secs(5),
                namespace_import::apply(&state, reviewed),
            )
            .await
            .expect("prompt refusal")
            .expect_err("must invalidate review");
            assert!(error.message.contains(if change_file {
                "file changed"
            } else {
                "Not connected"
            }));
        }
        let listener = peer.join().expect("only review GETs");
        listener
            .set_nonblocking(true)
            .expect("check queued requests");
        assert_eq!(
            listener.accept().expect_err("no writes").kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn a_cancel_during_cleanup_does_not_change_the_drain_outcome() {
        let token = CancellationToken::new();
        let (closing, may_cancel) = tokio::sync::oneshot::channel();
        let (cancelled, resume_cleanup) = tokio::sync::oneshot::channel();
        let cleanup = async {
            closing.send(()).expect("observe cleanup");
            resume_cleanup
                .await
                .expect("cancel while closing the links");
            assert!(token.is_cancelled());
        };
        let cancel = async {
            may_cancel.await.expect("drain has ended");
            token.cancel();
            cancelled.send(()).expect("cleanup is waiting");
        };
        let (outcome, ()) = tokio::join!(close_drain(Ok(false), cleanup), cancel);
        assert!(!outcome.expect("drained successfully"));
        assert!(
            close_drain(Ok(true), std::future::ready(()))
                .await
                .expect("cancelled before the drain ended")
        );
        assert_eq!(
            close_drain(
                Err(BackendError::new("settlement failed")),
                std::future::ready(())
            )
            .await
            .expect_err("failure stays a failure")
            .message,
            "settlement failed"
        );
    }

    #[tokio::test]
    async fn validated_connection_is_published_with_its_matching_event() {
        let state: SharedState = Arc::default();
        let ns = NamespaceId::new_v4();
        let req = RequestId(1);
        state
            .lock()
            .await
            .pending_connections
            .insert(ns, (req, CancellationToken::new()));
        let (sink, events) = sink();
        let (info, namespace) = candidate("current");
        let connection = Arc::clone(&namespace.conn);

        finish_connect(&sink, &state, req, ns, "test", Ok((info, namespace))).await;

        let guard = state.lock().await;
        assert!(!guard.pending_connections.contains_key(&ns));
        assert!(Arc::ptr_eq(&guard.namespaces[&ns].conn, &connection));
        assert!(matches!(
            events.try_recv(),
            Ok(Event::Connected { req: actual_req, ns: actual_ns, result: Ok(info) })
                if actual_req == req && actual_ns == ns && info.name == "current"
        ));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn explicit_route_refuses_a_scoped_endpoint_in_either_direction() {
        use crate::{
            ReplayMode, ReplayPatch, ReplayPlan, ReplayProgress, ReplayScope, ReplayTarget,
            RouteConnection,
        };

        let state: SharedState = Arc::default();
        let scoped_ns = NamespaceId::new_v4();
        let open_ns = NamespaceId::new_v4();
        let entity = EntityPath::Queue("orders".into());
        let (_, mut scoped) = candidate("scoped");
        scoped.mgmt = None;
        Arc::get_mut(&mut scoped.conn).unwrap().scope = Some(entity.clone());
        let (_, open) = candidate("open");
        state
            .lock()
            .await
            .namespaces
            .extend([(scoped_ns, scoped), (open_ns, open)]);
        let (sink, events) = sink();
        let route = |ns| RouteConnection {
            ns,
            generation: RequestId(0),
        };
        for (source, destination) in [(scoped_ns, open_ns), (open_ns, scoped_ns)] {
            routed_replay::start(
                &sink,
                &state,
                OpId(1),
                MessageSource::dead_letter(entity.clone()),
                ReplayPlan {
                    source_connection: route(source),
                    target: ReplayTarget {
                        connection: route(destination),
                        entity: entity.clone(),
                    },
                    scope: ReplayScope::All,
                    mode: ReplayMode::Move,
                    patch: ReplayPatch::default(),
                },
                ReplayProgress::default(),
                false,
            )
            .await;
            assert!(
                matches!(events.try_recv(), Ok(Event::ReplayFinished { result: Err(error), .. })
                if error.message.contains("requires namespace management"))
            );
        }
        assert!(state.lock().await.ops.is_empty());
    }

    #[tokio::test]
    async fn service_principal_rejects_wrong_cloud_or_entity_before_authentication() {
        use sift_core::connection::{AzureCloud, DataScope};
        use sift_core::secrets::SecretString;
        let mut profile = NamespaceProfile::new_connection_string("offline".into());
        profile.auth = AuthMethod::ServicePrincipal {
            tenant_id: uuid::Uuid::from_u128(1),
            client_id: uuid::Uuid::from_u128(2),
        };
        profile.endpoint = Some("sb://orders.servicebus.windows.net/".parse().unwrap());
        profile.data_scope = Some(DataScope::Queue {
            name: "../outside".into(),
        });
        for (cloud, expected) in [
            (AzureCloud::China, "does not match"),
            (AzureCloud::Public, "EntityPath"),
        ] {
            profile.cloud = Some(cloud);
            let result = tokio::time::timeout(
                Duration::from_secs(1),
                connect(
                    &profile,
                    &SecretString::from("dummy-principal"),
                    SharedRetryConfig::default(),
                    None,
                ),
            )
            .await
            .unwrap();
            let Err(error) = result else {
                panic!("invalid profile connected");
            };
            assert!(error.message.contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn superseded_success_cannot_publish_before_the_newest_failure() {
        let state: SharedState = Arc::default();
        let ns = NamespaceId::new_v4();
        let stale_req = RequestId(1);
        let current_req = RequestId(2);
        state
            .lock()
            .await
            .pending_connections
            .insert(ns, (current_req, CancellationToken::new()));
        let (sink, events) = sink();

        finish_connect(&sink, &state, stale_req, ns, "test", Ok(candidate("stale"))).await;
        {
            let guard = state.lock().await;
            assert!(!guard.namespaces.contains_key(&ns));
            assert_eq!(guard.pending_connections[&ns].0, current_req);
        }
        assert!(events.try_recv().is_err());

        finish_connect(
            &sink,
            &state,
            current_req,
            ns,
            "test",
            Err(BackendError::new("latest attempt failed")),
        )
        .await;
        let guard = state.lock().await;
        assert!(!guard.namespaces.contains_key(&ns));
        assert!(!guard.pending_connections.contains_key(&ns));
        assert!(matches!(
            events.try_recv(),
            Ok(Event::Connected { req, result: Err(_), .. }) if req == current_req
        ));
    }

    #[tokio::test]
    async fn connected_entity_keeps_session_proof_for_bulk_preflight() {
        use crate::bulk::tests::{SAMPLE, profile};
        use crate::bulk::{Limits, StopReason, review};
        let p = profile();
        let ns = p.id;
        let req = RequestId(42);
        let state: SharedState = Arc::default();
        let (sink, events) = sink();
        let mut scoped = candidate("scoped");
        scoped.1.mgmt = None;
        let conn = Arc::get_mut(&mut scoped.1.conn).expect("unshared");
        conn.scope = Some(EntityPath::Queue("orders".into()));
        scoped.1.scope_verification = Some(crate::sb_runtime::ScopeVerification {
            requires_session: true,
            receive_verified: true,
            session_id: Some("sample".into()),
        });
        state
            .lock()
            .await
            .pending_connections
            .insert(ns, (req, CancellationToken::new()));
        finish_connect(&sink, &state, req, ns, "fixture", Ok(scoped)).await;
        assert!(matches!(
            events.try_recv(),
            Ok(Event::ConnectedEntity {
                requires_session: true,
                ..
            })
        ));
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join("manifest");
        let input = SAMPLE.replace(
            r#""alias":"events","body""#,
            r#""alias":"orders","session_id":"sample","body""#,
        );
        std::fs::write(&path, &input).expect("manifest");
        let plan = review(&p, &path, None, Limits::default(), None, || false).expect("plan");
        assert_eq!(plan.groups()[0].count, 2);
        let route = crate::RouteConnection {
            ns,
            generation: req,
        };
        let receipt = dir.path().join("receipts");
        let (job, monitor) = plan
            .approve(&p, &["orders".into()], route, &receipt)
            .expect("approval");
        job.start_with(&state, |_, _| panic!("publisher must not start"))
            .await;
        let report = monitor.poll().expect("result").expect("stopped");
        assert_eq!(report.reason, Some(StopReason::Unavailable));
        assert_eq!((report.sent, report.not_started), (0, 2));

        let valid = input.replace(r#""id":"one""#, r#""id":"one","session_id":"sample""#);
        std::fs::write(&path, valid).expect("session manifest");
        let plan = review(&p, &path, None, Limits::default(), None, || false).expect("plan");
        let receipt = dir.path().join("valid");
        let (job, _monitor) = plan
            .approve(&p, &["orders".into()], route, &receipt)
            .expect("approval");
        let mut launched = false;
        job.start_with(&state, |job, _| {
            assert_eq!(job.plan.groups()[0].count, 2);
            launched = true;
        })
        .await;
        assert!(launched);
    }

    #[tokio::test]
    async fn only_a_successful_reconnect_cancels_the_replaced_namespaces_operations() {
        let state: SharedState = Arc::default();
        let ns = NamespaceId::new_v4();
        let other = NamespaceId::new_v4();
        let (sink, _) = sink();
        let own_op = CancellationToken::new();
        let other_op = CancellationToken::new();
        let failed = RequestId(1);
        {
            let mut guard = state.lock().await;
            guard.namespaces.insert(ns, candidate("current").1);
            guard.ops.insert(OpId(1), (ns, own_op.clone()));
            guard.ops.insert(OpId(2), (other, other_op.clone()));
            guard
                .pending_connections
                .insert(ns, (failed, CancellationToken::new()));
        }
        finish_connect(
            &sink,
            &state,
            failed,
            ns,
            "test",
            Err(BackendError::new("reconnect failed")),
        )
        .await;
        assert!(!own_op.is_cancelled());

        let success = RequestId(2);
        state
            .lock()
            .await
            .pending_connections
            .insert(ns, (success, CancellationToken::new()));
        finish_connect(&sink, &state, success, ns, "test", Ok(candidate("new"))).await;
        assert!(own_op.is_cancelled());
        assert!(!other_op.is_cancelled());
    }

    #[tokio::test]
    async fn cancelled_or_disconnected_attempt_cannot_replace_a_connection() {
        let state: SharedState = Arc::default();
        let ns = NamespaceId::new_v4();
        let req = RequestId(1);
        let token = CancellationToken::new();
        token.cancel();
        let (_, existing) = candidate("existing");
        let connection = Arc::clone(&existing.conn);
        {
            let mut guard = state.lock().await;
            guard.namespaces.insert(ns, existing);
            guard.pending_connections.insert(ns, (req, token));
        }
        let (sink, events) = sink();

        finish_connect(&sink, &state, req, ns, "test", Ok(candidate("cancelled"))).await;
        assert!(Arc::ptr_eq(
            &state.lock().await.namespaces[&ns].conn,
            &connection
        ));
        assert!(events.try_recv().is_err());

        {
            let mut guard = state.lock().await;
            guard.pending_connections.remove(&ns);
            guard.namespaces.remove(&ns);
        }
        finish_connect(
            &sink,
            &state,
            req,
            ns,
            "test",
            Ok(candidate("disconnected")),
        )
        .await;
        assert!(!state.lock().await.namespaces.contains_key(&ns));
        assert!(events.try_recv().is_err());
    }

    fn spawn_scripted_http(
        replies: Vec<(&'static str, &'static str)>,
    ) -> (
        std::net::SocketAddr,
        Arc<std::sync::Mutex<Vec<String>>>,
        std::thread::JoinHandle<()>,
    ) {
        use std::collections::VecDeque;
        use std::io::{BufRead as _, BufReader, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = Arc::clone(&recorded);
        let server = std::thread::spawn(move || {
            let mut queue = VecDeque::from(replies);
            while let Some((status, body)) = queue.pop_front() {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req_line = String::new();
                reader.read_line(&mut req_line).unwrap();
                log.lock().unwrap().push(req_line.trim_end().to_owned());
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                }
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });
        (addr, recorded, server)
    }

    #[test]
    fn live_retry_config_update_applies_to_reads_only_and_never_retries_deletes() {
        const NS_ATOM: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<entry xmlns="http://www.w3.org/2005/Atom">
  <title>live-retry</title>
  <content type="application/xml">
    <NamespaceInfo xmlns="http://schemas.microsoft.com/netservices/2010/10/servicebus/connect">
      <Name>live-retry</Name>
    </NamespaceInfo>
  </content>
</entry>"#;
        const EMPTY_FEED: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom"></feed>"#;

        let (addr, recorded, server) = spawn_scripted_http(vec![
            ("200 OK", NS_ATOM),
            ("503 Service Unavailable", "busy-no-retry"),
            ("503 Service Unavailable", "busy-retried"),
            ("200 OK", EMPTY_FEED),
            ("503 Service Unavailable", "delete-never-retried"),
        ]);

        let (backend, events) = spawn_with_retry(
            Arc::new(|| {}),
            RetryConfig {
                count: 0,
                backoff_ms: RetryConfig::MIN_BACKOFF_MS,
            },
        );
        let profile = NamespaceProfile::new_connection_string("retry-check".into());
        let ns = profile.id;
        let secret = sift_core::secrets::SecretString::from(format!(
            "Endpoint=sb://127.0.0.1:5673;SharedAccessKeyName=dev;SharedAccessKey=devkey;\
             UseDevelopmentEmulator=true;ManagementEndpoint=http://{addr}/"
        ));

        let connect_req = backend.next_request();
        backend.send(Command::Connect {
            req: connect_req,
            profile,
            secret,
        });
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(Event::Connected { req, result: Ok(_), .. }) if req == connect_req
        ));

        // Initial count = 0: ListQueues fails on the single 503 without retrying.
        let list_fail_req = backend.next_request();
        backend.send(Command::ListQueues {
            req: list_fail_req,
            ns,
        });
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(Event::Queues { req, result: Err(_), .. }) if req == list_fail_req
        ));

        // Update retry settings live on the running backend.
        backend.send(Command::UpdateRetryConfig(RetryConfig {
            count: 2,
            backoff_ms: RetryConfig::MIN_BACKOFF_MS,
        }));
        let list_ok_req = backend.next_request();
        backend.send(Command::ListQueues {
            req: list_ok_req,
            ns,
        });
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(Event::Queues { req, result: Ok(queues), .. }) if req == list_ok_req && queues.is_empty()
        ));

        // Mutating DELETE must never auto-retry even while count = 2.
        let delete_req = backend.next_request();
        backend.send(Command::DeleteEntity {
            req: delete_req,
            ns,
            path: EntityPath::Queue("orders".into()),
        });
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(Event::Mutated { req, result: Err(_), .. }) if req == delete_req
        ));

        backend.send(Command::Shutdown);
        server.join().unwrap();

        let requests = recorded.lock().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(requests[0].starts_with("GET /$namespaceinfo"));
        assert!(requests[1].starts_with("GET /$Resources/queues"));
        assert!(requests[2].starts_with("GET /$Resources/queues"));
        assert!(requests[3].starts_with("GET /$Resources/queues"));
        assert!(requests[4].starts_with("DELETE /orders"));
    }
}
