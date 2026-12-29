//! Runtime messaging over azservicebus: namespace-scoped AMQP connections,
//! cached senders/receivers per entity, and a registry of peek-locked
//! messages so the UI can settle them later by lock token.

mod lock_actions;
#[cfg(test)]
mod messaging_auth_tests;
mod properties;
mod resubmit;

use std::collections::HashMap;
use std::future::Future;

use azservicebus::authorization::{
    AzureNamedKeyCredential, AzureSasCredential, SharedAccessCredential,
};
use azservicebus::client::service_bus_client::WithCustomRetryPolicy;
use azservicebus::receiver::DeadLetterOptions;
use azservicebus::{
    ServiceBusClient, ServiceBusClientOptions, ServiceBusMessage, ServiceBusReceiveMode,
    ServiceBusReceiver, ServiceBusReceiverOptions, ServiceBusSender, ServiceBusSenderOptions,
    ServiceBusSessionReceiver, ServiceBusSessionReceiverOptions, SubQueue,
};
use fe2o3_amqp_types::messaging::ApplicationProperties;
use sift_core::body::{DecodedBody, decode};
use sift_core::connection::{Credential, NamespaceConnection, TransportType};
use sift_core::message::{MessageState, OutboundMessage, SiftMessage};
use tokio_util::sync::CancellationToken;

use crate::bridge::{
    BackendError, Disposition, EntityPath, MessageSource, ReceiveMode, ReplayOutcome,
    ReplaySelection, SessionSettlement, SessionSnapshot, SessionState, SessionStateChange,
    SessionStateError, SessionStateTarget,
};
use crate::{ReplayMode, ReplayPatch};
use lock_actions::RuntimeRetry;
pub(crate) use lock_actions::{single_attempt, stop_on_denial};

/// A disconnected broker must not leave cleanup holding the namespace mutex.
const CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
const PROBE_WAIT: std::time::Duration = std::time::Duration::from_secs(12);
const PEEK_ATTACH_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
const SESSION_STATE_WAIT: std::time::Duration = std::time::Duration::from_secs(8);
const SESSION_STATE_SERVER_WAIT: std::time::Duration = std::time::Duration::from_secs(7);

async fn read_session_state(
    receiver: &mut ServiceBusSessionReceiver,
) -> Result<SessionState, BackendError> {
    let state = tokio::time::timeout(SESSION_STATE_WAIT, receiver.session_state_bytes())
        .await
        .map_err(|_| BackendError::new("Reading session state timed out."))?
        .map_err(amqp_err)?;
    Ok(state.map_or(SessionState::Missing, |bytes| {
        SessionState::Present(bytes.into())
    }))
}

struct HeldSession {
    lease_id: uuid::Uuid,
    receiver: ServiceBusSessionReceiver,
    state: SessionState,
    locked: HashMap<String, SessionDelivery>,
    /// Includes peeked rows as well as deliveries held in `locked`.
    messages: Vec<SiftMessage>,
}

struct SessionDelivery {
    message: azservicebus::ServiceBusReceivedMessage,
    via_management: bool,
}

impl HeldSession {
    fn check(&self, lease_id: uuid::Uuid) -> Result<(), BackendError> {
        check_session_lease(
            self.lease_id,
            lease_id,
            self.receiver.session_locked_until(),
        )
    }

    fn snapshot(&self) -> SessionSnapshot {
        let locked_until = self.receiver.session_locked_until();
        let mut messages = self.messages.clone();
        // Materialize the current deadline for deliveries that have no
        // independent constraint. Keep distinct broker deadlines unchanged.
        for row in &mut messages {
            if row.lock_token.is_some() && row.locked_until.is_none() {
                row.locked_until = Some(locked_until);
            }
        }
        SessionSnapshot {
            lease_id: self.lease_id,
            session_id: self.receiver.session_id().to_owned(),
            locked_until,
            state: self.state.clone(),
            messages,
        }
    }
}

/// Peek-locked messages waiting for the UI to settle them.
struct LockedMessage {
    source: MessageSource,
    message: azservicebus::ServiceBusReceivedMessage,
    /// Deferred deliveries are completed by a request that awaits a broker reply.
    management_settlement: bool,
    /// An uncertain Copy leaves the original settleable, but disarms replay
    /// of this delivery until the operator reconciles and obtains another lock.
    copy_unconfirmed: bool,
}

/// One namespace's AMQP state. All operations take `&mut self` because the
/// azservicebus client and links do; callers hold this behind a tokio Mutex.
///
/// Receivers are always opened in peek-lock mode — azservicebus's
/// receive-and-delete path errors with `LockTokenNotFound` on brokers that
/// don't return a lock token for pre-settled deliveries, so sift implements
/// receive-and-delete as peek-lock followed by an immediate complete.
pub struct SbRuntime {
    client: ServiceBusClient<RuntimeRetry>,
    scope: Option<EntityPath>,
    receivers: HashMap<MessageSource, ServiceBusReceiver>,
    peekers: HashMap<MessageSource, ServiceBusReceiver>,
    senders: HashMap<String, ServiceBusSender>,
    locked: HashMap<String, LockedMessage>,
    sessions: HashMap<MessageSource, HeldSession>,
    shutting_down: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum ConnectionPurpose {
    Standard,
    Publish,
}

#[derive(Clone, Debug)]
pub(crate) struct ScopeVerification {
    pub session_id: Option<String>,
    pub receive_verified: bool,
    pub requires_session: bool,
}

fn client_options(transport: TransportType, purpose: ConnectionPurpose) -> ServiceBusClientOptions {
    let mut options = ServiceBusClientOptions {
        transport_type: match transport {
            TransportType::AmqpTcp => azservicebus::ServiceBusTransportType::AmqpTcp,
            TransportType::AmqpWebSockets => azservicebus::ServiceBusTransportType::AmqpWebSocket,
        },
        ..Default::default()
    };
    if matches!(purpose, ConnectionPurpose::Publish) {
        // azservicebus 0.25.1 marks a rejected send envelope Settled, then
        // returns Ok on retry. Retry options are client-wide; keep ordinary
        // reads and ordinary management operations on the default. Do not
        // replay a publish whose outcome could already have reached the broker.
        options.retry_options.max_retries = 0;
    }
    options
}

impl SbRuntime {
    pub async fn connect_entra(
        namespace: &str,
        transport: TransportType,
        credential: std::sync::Arc<dyn azure_core::credentials::TokenCredential>,
        purpose: ConnectionPurpose,
    ) -> Result<Self, BackendError> {
        let options = client_options(transport, purpose);
        let client = ServiceBusClient::with_custom_retry_policy::<RuntimeRetry>()
            .new_from_token_credential(namespace, credential, options)
            .await
            .map_err(amqp_err)?;
        Ok(Self {
            client,
            scope: None,
            receivers: HashMap::new(),
            peekers: HashMap::new(),
            senders: HashMap::new(),
            locked: HashMap::new(),
            sessions: HashMap::new(),
            shutting_down: false,
        })
    }

    pub async fn connect(
        conn: &NamespaceConnection,
        purpose: ConnectionPurpose,
    ) -> Result<Self, BackendError> {
        let options = client_options(conn.transport, purpose);
        let client = if conn.use_development_emulator {
            if conn.transport != TransportType::AmqpTcp {
                return Err(BackendError::new(
                    "Local Service Bus emulators require AMQP over TCP.",
                ));
            }
            // azservicebus's connection-string constructors extract only the host.
            // Pass the full authority here so a disposable broker can use a mapped port.
            let authority = format!(
                "{}:{}",
                conn.fully_qualified_namespace,
                conn.endpoint.port().unwrap_or(5672)
            );
            match &conn.credential {
                Credential::SasKey { key_name, key } => {
                    let key = AzureNamedKeyCredential::new(key_name.clone(), key.expose());
                    if let Some(path) = &conn.entity_path {
                        let resource = format!("amqp://{}/{path}", conn.fully_qualified_namespace)
                            .to_ascii_lowercase();
                        let credential =
                            SharedAccessCredential::try_from_named_key_credential(key, resource)
                                .map_err(|_| {
                                    BackendError::new(
                                        "Could not create an entity-scoped SAS credential.",
                                    )
                                })?;
                        WithCustomRetryPolicy::<RuntimeRetry>::unsecured()
                            .new_from_credential(authority, credential, options)
                            .await
                    } else {
                        WithCustomRetryPolicy::<RuntimeRetry>::unsecured()
                            .new_from_named_key_credential(authority, key, options)
                            .await
                    }
                }
                Credential::SasToken(token) => {
                    WithCustomRetryPolicy::<RuntimeRetry>::unsecured()
                        .new_from_sas_credential(
                            authority,
                            AzureSasCredential::new(token.expose()),
                            options,
                        )
                        .await
                }
            }
        } else if let (Some(path), Credential::SasKey { key_name, key }) =
            (&conn.entity_path, &conn.credential)
        {
            // The SDK's plain named-key constructor signs the namespace.
            // Keep the token audience on EntityPath even for a root policy key.
            let resource = format!(
                "{}://{}/{path}",
                options.transport_type.url_scheme(),
                conn.fully_qualified_namespace
            )
            .to_ascii_lowercase();
            let key = AzureNamedKeyCredential::new(key_name.clone(), key.expose());
            let credential = SharedAccessCredential::try_from_named_key_credential(key, resource)
                .map_err(|_| {
                BackendError::new("Could not create an entity-scoped SAS credential.")
            })?;
            ServiceBusClient::with_custom_retry_policy::<RuntimeRetry>()
                .new_from_credential(&conn.fully_qualified_namespace, credential, options)
                .await
        } else if let Credential::SasToken(token) = &conn.credential {
            ServiceBusClient::with_custom_retry_policy::<RuntimeRetry>()
                .new_from_sas_credential(
                    &conn.fully_qualified_namespace,
                    AzureSasCredential::new(token.expose()),
                    options,
                )
                .await
        } else {
            ServiceBusClient::with_custom_retry_policy::<RuntimeRetry>()
                .new_from_connection_string(conn.amqp_connection_string().expose(), options)
                .await
        }
        .map_err(amqp_err)?;
        tracing::info!(namespace = %conn.fully_qualified_namespace, "AMQP connection established");
        Ok(Self {
            client,
            scope: None,
            receivers: HashMap::new(),
            peekers: HashMap::new(),
            senders: HashMap::new(),
            locked: HashMap::new(),
            sessions: HashMap::new(),
            shutting_down: false,
        })
    }

    pub(crate) fn restrict_to(&mut self, scope: Option<EntityPath>) {
        self.scope = scope;
    }

    pub(crate) fn check_scope(&self, entity: &EntityPath) -> Result<(), BackendError> {
        check_scope(self.scope.as_ref(), entity)
    }

    /// An AMQP connection and even CBS acceptance alone do not verify a grant.
    /// Require a messaging link with zero prefetch; never transfer a message.
    pub(crate) async fn verify_entity(
        &mut self,
        entity: &EntityPath,
        session_id: Option<&str>,
    ) -> Result<ScopeVerification, BackendError> {
        let mut requires_session = session_id.is_some();
        let session_id = match entity {
            EntityPath::Subscription { .. } => {
                self.verify_receiver(entity, session_id, &mut requires_session)
                    .await
            }
            EntityPath::Topic(_) => self.verify_sender(entity).await.map(|()| None),
            EntityPath::Queue(_) => {
                match self.verify_receiver(entity, session_id, &mut requires_session).await {
                    Ok(session) => Ok(session),
                    Err(receive_error) => {
                        self.verify_sender(entity).await.map(|()| None).map_err(|send_error| {
                            BackendError::new(format!(
                                "Neither messaging link could open. Receive: {receive_error} Send: {send_error}"
                            ))
                        })
                    }
                }
            }
            EntityPath::Rule { .. } => {
                Err(BackendError::new("Rules are not messaging destinations."))
            }
        }?;
        Ok(ScopeVerification {
            receive_verified: session_id.is_some()
                || self.has_delivery_receiver(&MessageSource::main(entity.clone())),
            session_id,
            requires_session,
        })
    }

    async fn verify_receiver(
        &mut self,
        entity: &EntityPath,
        session_id: Option<&str>,
        requires_session: &mut bool,
    ) -> Result<Option<String>, BackendError> {
        if session_id.is_some() {
            return self.verify_session(entity, session_id).await.map(Some);
        }
        let source = MessageSource::main(entity.clone());
        let result = tokio::time::timeout(PROBE_WAIT, self.receiver(&source))
            .await
            .map_err(|_| BackendError::new("Opening the receive link timed out."))?;
        match result {
            Ok(_) => Ok(None),
            Err(error) if needs_session_link(&error.message) => {
                *requires_session = true;
                self.verify_session(entity, None).await.map(Some)
            }
            Err(error) => Err(error),
        }
    }

    async fn verify_session(
        &mut self,
        entity: &EntityPath,
        session_id: Option<&str>,
    ) -> Result<String, BackendError> {
        let receiver = tokio::time::timeout(
            PROBE_WAIT,
            self.open_session_receiver(entity, session_id.map(str::to_owned)),
        ).await.map_err(|_| BackendError::new(
            "Opening a session timed out. Supply an available session ID or reconnect when there is an unlocked session with messages."
        ))??;
        let session = receiver.session_id().to_owned();
        tokio::time::timeout(CLOSE_WAIT, receiver.dispose())
            .await
            .map_err(|_| BackendError::new("Releasing the verified session timed out."))?
            .map_err(amqp_err)?;
        Ok(session)
    }

    async fn verify_sender(&mut self, entity: &EntityPath) -> Result<(), BackendError> {
        tokio::time::timeout(PROBE_WAIT, self.sender(entity))
            .await
            .map_err(|_| BackendError::new("Opening the send link timed out."))?
            .map(|_| ())
    }

    /// Close all links. The AMQP connection itself closes when the runtime is
    /// dropped (the client's `dispose` consumes `self`, which a shared
    /// runtime cannot give up while operations may still hold the mutex).
    pub async fn shutdown(&mut self) {
        self.shutting_down = true;
        self.locked.clear();
        let mut closing = tokio::task::JoinSet::new();
        for (_, held) in std::mem::take(&mut self.sessions) {
            closing.spawn(async move {
                let _ = tokio::time::timeout(CLOSE_WAIT, held.receiver.dispose()).await;
            });
        }
        for (_, receiver) in std::mem::take(&mut self.receivers)
            .into_iter()
            .chain(std::mem::take(&mut self.peekers))
        {
            closing.spawn(async move {
                let _ = tokio::time::timeout(CLOSE_WAIT, receiver.dispose()).await;
            });
        }
        for (_, sender) in std::mem::take(&mut self.senders) {
            closing.spawn(async move {
                let _ = tokio::time::timeout(CLOSE_WAIT, sender.dispose()).await;
            });
        }
        while closing.join_next().await.is_some() {}
    }

    #[cfg(test)]
    pub async fn peek(
        &mut self,
        source: &MessageSource,
        from_seq: Option<i64>,
        count: u32,
        reconnect: impl Future<Output = Result<Self, BackendError>>,
    ) -> Result<Vec<SiftMessage>, BackendError> {
        Box::pin(self.peek_raw(source, from_seq, count, reconnect))
            .await
            .map(|rows| rows.iter().map(from_peeked).collect())
    }

    /// Peek without consuming. `from_seq` is the starting sequence number;
    /// `None` restarts from the front. An explicit number is always passed to
    /// the AMQP receiver so results don't depend on its internal cursor (a
    /// cached receiver would otherwise keep advancing across calls).
    pub(crate) async fn peek_raw(
        &mut self,
        source: &MessageSource,
        from_seq: Option<i64>,
        count: u32,
        reconnect: impl Future<Output = Result<Self, BackendError>>,
    ) -> Result<Vec<azservicebus::ServiceBusPeekedMessage>, BackendError> {
        self.check_scope(&source.entity)?;
        if self.shutting_down {
            return Err(BackendError::new("this namespace has disconnected"));
        }
        // Peek keeps read-only SDK recovery on its own links. A timed-out
        // peek cannot leave a reply queued for a held delivery's mutation.
        if !self.peekers.contains_key(source) {
            let attached =
                tokio::time::timeout(PEEK_ATTACH_WAIT, Box::pin(self.create_receiver(source)))
                    .await;
            let receiver = match attached {
                Ok(Ok(receiver)) => receiver,
                _ if self.has_delivery_receiver(source) => {
                    // Creating a new link cannot recover a dead SDK connection.
                    // Retry setup on a fresh connection for the read only.
                    let mut replacement = reconnect.await?;
                    let receiver = Box::pin(replacement.create_receiver(source)).await?;
                    // Failure to attach a peeker doesn't prove the existing
                    // delivery link is dead. It still owns its held locks.
                    self.client = replacement.client;
                    receiver
                }
                Ok(Err(error)) => return Err(error),
                Err(error) => return Err(amqp_err(error)),
            };
            self.peekers.insert(source.clone(), receiver);
        }
        let receiver = self
            .peekers
            .get_mut(source)
            .expect("peeker was just inserted");
        receiver
            .peek_messages(count, Some(from_seq.unwrap_or(0)))
            .await
            .map_err(amqp_err)
    }

    pub(crate) fn has_delivery_receiver(&self, source: &MessageSource) -> bool {
        self.receivers.contains_key(source)
    }

    fn retire_delivery_receiver(&mut self, source: &MessageSource) {
        if let Some(receiver) = self.receivers.remove(source) {
            self.locked.retain(|_, locked| &locked.source != source);
            tokio::spawn(async move {
                let _ = tokio::time::timeout(CLOSE_WAIT, receiver.dispose()).await;
            });
        }
    }

    /// Receive messages. Peek-locked ones are retained in the lock registry so
    /// they can be settled later; receive-and-delete ones are completed
    /// immediately (see the struct docs for why this isn't a native `RaD` link).
    pub async fn receive(
        &mut self,
        source: &MessageSource,
        mode: ReceiveMode,
        count: u32,
        max_wait: std::time::Duration,
    ) -> Result<Vec<SiftMessage>, BackendError> {
        source.require_receivable()?;
        // Phase 1: receive the batch, then let the receiver borrow end so the
        // per-message handling below can touch other fields of `self`.
        let batch = {
            let receiver = self.receiver(source).await?;
            receiver
                .receive_messages_with_max_wait_time(count, max_wait)
                .await
                .map_err(amqp_err)?
        };

        // Phase 2: settle (RaD) or register the lock (peek-lock). Each arm
        // borrows a disjoint field, so re-fetching the receiver here avoids
        // holding it across the `self.locked` access.
        let mut out = Vec::with_capacity(batch.len());
        for message in batch {
            let mut sift = from_received(&message);
            match mode {
                ReceiveMode::ReceiveAndDelete => {
                    let receiver = self
                        .receivers
                        .get_mut(source)
                        .expect("receiver created in phase 1");
                    single_attempt(receiver.complete_message(&message))
                        .await
                        .map_err(amqp_err)?;
                }
                ReceiveMode::PeekLock => {
                    let token =
                        uuid::Uuid::from_bytes(*message.lock_token().as_inner()).to_string();
                    sift.lock_token = Some(token.clone());
                    self.locked.insert(
                        token,
                        LockedMessage {
                            source: source.clone(),
                            message,
                            management_settlement: false,
                            copy_unconfirmed: false,
                        },
                    );
                }
            }
            out.push(sift);
        }
        Ok(out)
    }

    /// The CLI can drop expired handles between receives. Retire those
    /// deliveries too, and discard a failed link rather than recovering it.
    pub(crate) async fn receive_once(
        &mut self,
        source: &MessageSource,
        mode: ReceiveMode,
        count: u32,
        max_wait: std::time::Duration,
    ) -> Result<Vec<SiftMessage>, BackendError> {
        self.expire_deliveries();
        let result = single_attempt(self.receive(source, mode, count, max_wait)).await;
        if result.is_err() {
            self.retire_delivery_receiver(source);
        }
        result
    }

    fn expire_deliveries(&mut self) {
        let now = time::OffsetDateTime::now_utc();
        self.locked
            .retain(|_, entry| entry.message.locked_until().is_none_or(|until| until > now));
    }

    /// Complete a delivery just acquired by the dedicated bulk-operation runtime.
    pub async fn complete_bulk_delivery(
        &mut self,
        source: &MessageSource,
        lock_token: &str,
    ) -> Result<(), BackendError> {
        self.check_scope(&source.entity)?;
        source.require_receivable()?;
        if self
            .locked
            .get(lock_token)
            .is_some_and(|locked| locked.source != *source)
        {
            return Err(BackendError::new(
                "The message lock belongs to a different source.",
            ));
        }
        let Some(locked) = self.locked.remove(lock_token) else {
            return Err(BackendError::new(
                "the message lock is no longer held (it may have expired)",
            ));
        };
        let Some(receiver) = self.receivers.get_mut(&locked.source) else {
            return Err(BackendError::new("the receiver for this message is gone"));
        };

        single_attempt(receiver.complete_message(&locked.message))
            .await
            .map_err(amqp_err)
    }

    /// Open the destination link without sending. A dedicated publisher can
    /// bound this separately from the delivery attempt.
    pub async fn prepare_publish(&mut self, target: &EntityPath) -> Result<(), BackendError> {
        self.sender(target).await.map(|_| ())
    }

    pub async fn send(
        &mut self,
        target: &EntityPath,
        outgoing: Vec<ServiceBusMessage>,
    ) -> Result<usize, BackendError> {
        let count = outgoing.len();
        let sender = self.sender(target).await?;
        sender.send_messages(outgoing).await.map_err(amqp_err)?;
        Ok(count)
    }

    /// Publish a fresh copy, then complete the source only after acceptance.
    pub async fn resubmit_locked(
        &mut self,
        source: &MessageSource,
        target: &EntityPath,
        lock_token: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, BackendError> {
        let locked = self
            .locked
            .get(lock_token)
            .filter(|locked| locked.source == *source)
            .ok_or_else(|| BackendError::new("the message lock is no longer held"))?;
        let (outgoing, _) = resubmit::copy_message(locked.message.raw_amqp_message())?;
        if !self
            .publish_resubmit(target, outgoing, cancellation)
            .await?
        {
            return Ok(false);
        }
        self.complete_bulk_delivery(source, lock_token).await?;
        Ok(true)
    }

    /// Cancel pending link setup, but never interrupt a publish once begun.
    async fn publish_resubmit(
        &mut self,
        target: &EntityPath,
        outgoing: ServiceBusMessage,
        cancellation: &CancellationToken,
    ) -> Result<bool, BackendError> {
        let sender = tokio::select! {
            biased;
            () = cancellation.cancelled() => return Ok(false),
            result = self.sender(target) => result?,
        };
        if cancellation.is_cancelled() {
            return Ok(false);
        }
        resubmit::send_copy(sender, outgoing).await?;
        Ok(true)
    }

    /// Replay an already-held delivery without acquiring or modifying any other DLQ lock.
    pub async fn replay_held(
        &mut self,
        source: &MessageSource,
        selected: &ReplaySelection,
        sender: &mut ServiceBusSender,
    ) -> ReplayOutcome {
        let token = &selected.lock_token;
        let Some(locked) = self.locked.get(token).filter(|locked| {
            &locked.source == source
                && locked.message.sequence_number() == selected.sequence_number
                && !locked.copy_unconfirmed
        }) else {
            return ReplayOutcome::Failed {
                reason: "The selected delivery is no longer held on this source.".into(),
            };
        };
        let expires = locked.message.locked_until();
        if expires.is_some_and(|until| until <= time::OffsetDateTime::now_utc()) {
            self.locked.remove(token);
            return ReplayOutcome::Failed {
                reason: "The selected delivery's lock expired before publishing.".into(),
            };
        }
        let Some(receiver) = self.receivers.get_mut(source) else {
            return ReplayOutcome::Failed {
                reason: "The receiver for the selected delivery is gone.".into(),
            };
        };
        let (outgoing, destination_id) =
            match resubmit::copy_message(locked.message.raw_amqp_message()) {
                Ok((outgoing, id)) => (outgoing, id),
                Err(error) => {
                    return ReplayOutcome::Failed {
                        reason: error.message,
                    };
                }
            };
        // Consume Sift's handle before attempting a publish. A second replay of
        // this same lock cannot send a duplicate, even after an uncertain result.
        let Some(locked) = self.locked.remove(token) else {
            return ReplayOutcome::Failed {
                reason: "The selected delivery is no longer held.".into(),
            };
        };
        if let Err(error) = resubmit::send_copy(sender, outgoing).await {
            return ReplayOutcome::Ambiguous {
                destination_id: Some(destination_id),
                publication_confirmed: false,
                reason: error.message,
            };
        }
        let settlement = if expires.is_some_and(|until| until <= time::OffsetDateTime::now_utc()) {
            None
        } else {
            // For ordinary received deliveries the SDK just queues an AMQP
            // disposition. Only management settlement waits for a broker reply.
            Some(single_attempt(receiver.complete_message(&locked.message)).await)
        };
        let settlement = settlement.map(|result| {
            let result = if locked.management_settlement {
                self.finish_receiver_management(source, result)
            } else {
                result.map_err(amqp_err)
            };
            result.map(|()| locked.management_settlement)
        });
        resubmit::settlement_outcome(destination_id, settlement)
    }

    pub(crate) fn check_corrections(
        &self,
        source: &MessageSource,
        selected: &[ReplaySelection],
        patch: &ReplayPatch,
    ) -> Result<(), BackendError> {
        for selection in selected {
            let locked = self
                .locked
                .get(&selection.lock_token)
                .filter(|held| {
                    &held.source == source
                        && self.receivers.contains_key(source)
                        && held.message.sequence_number() == selection.sequence_number
                        && !held.copy_unconfirmed
                        && held
                            .message
                            .locked_until()
                            .is_some_and(|until| until > time::OffsetDateTime::now_utc())
                })
                .ok_or_else(|| BackendError::new("A reviewed lock is no longer available."))?;
            resubmit::patched_copy(locked.message.raw_amqp_message(), patch, selection)?;
        }
        Ok(())
    }

    pub(crate) async fn route_held(
        &mut self,
        source: &MessageSource,
        selected: &ReplaySelection,
        sender: &mut ServiceBusSender,
        mode: ReplayMode,
        patch: &ReplayPatch,
        fallback: impl FnMut(ReplayOutcome) -> bool,
    ) -> ReplayOutcome {
        let failed = |reason: &str| ReplayOutcome::Failed {
            reason: reason.into(),
        };
        let token = &selected.lock_token;
        let Some(locked) = self.locked.get_mut(token).filter(|locked| {
            &locked.source == source && locked.message.sequence_number() == selected.sequence_number
        }) else {
            return failed("The selected delivery is no longer held on this source.");
        };
        if locked.copy_unconfirmed {
            return failed(
                "A prior Copy was unconfirmed. Check the destination before receiving a new lock.",
            );
        }
        let lock_deadline = locked.message.locked_until();
        let lock_expired =
            || lock_deadline.is_some_and(|until| until <= time::OffsetDateTime::now_utc());
        if lock_expired() {
            return failed("The selected delivery's lock expired before publishing.");
        }
        let raw = locked.message.raw_amqp_message();
        let (outgoing, destination_id) = match resubmit::patched_copy(raw, patch, selected) {
            Ok(outgoing) => outgoing,
            Err(error) => {
                return ReplayOutcome::Failed {
                    reason: error.message,
                };
            }
        };
        if mode == ReplayMode::Copy {
            locked.copy_unconfirmed = true;
            let outcome = resubmit::route_delivery(
                destination_id,
                mode,
                resubmit::send_route(sender, outgoing),
                async || Ok(None),
                fallback,
            )
            .await;
            locked.copy_unconfirmed = matches!(outcome, ReplayOutcome::PublishUncertain { .. });
            return outcome;
        }

        if !self.receivers.contains_key(source) {
            return failed("The receiver for the selected delivery is gone.");
        }
        let Some(locked) = self.locked.remove(token) else {
            return failed("The selected delivery is no longer held.");
        };
        let mut outcome = resubmit::route_delivery(
            destination_id,
            mode,
            resubmit::send_route(sender, outgoing),
            async || {
                if lock_expired() {
                    return Ok(None);
                }
                // The SDK only waits for a broker settlement reply for
                // deferred deliveries, not standard received messages.
                let receiver = self.receivers.get_mut(source).ok_or_else(|| {
                    BackendError::new("The receiver for the selected delivery is gone.")
                })?;
                let result =
                    single_attempt(Box::pin(receiver.complete_message(&locked.message))).await;
                if locked.management_settlement {
                    self.finish_receiver_management(source, result)?;
                } else {
                    result.map_err(amqp_err)?;
                }
                Ok(Some(locked.management_settlement))
            },
            fallback,
        )
        .await;
        if let ReplayOutcome::PublishedNotCompleted {
            source_receiver_lost,
            ..
        } = &mut outcome
        {
            *source_receiver_lost = !self.has_delivery_receiver(source);
        }
        if matches!(
            outcome,
            ReplayOutcome::Rejected { .. } | ReplayOutcome::Failed { .. }
        ) {
            self.locked.insert(token.clone(), locked);
        }
        outcome
    }

    /// Check the original receiver's associated management link without
    /// granting delivery credit, renewing, or recovering a replacement link.
    pub(crate) async fn verify_replay_receiver(
        &mut self,
        source: &MessageSource,
        sequence: i64,
    ) -> bool {
        let Some(receiver) = self.receivers.get_mut(source) else {
            return false;
        };
        let result = tokio::time::timeout(
            PEEK_ATTACH_WAIT,
            Box::pin(receiver.verify_owned_link(sequence, PEEK_ATTACH_WAIT)),
        )
        .await;
        if matches!(result, Ok(true)) {
            return true;
        }
        self.retire_delivery_receiver(source);
        false
    }

    /// Schedule messages for future enqueue; returns their sequence numbers.
    pub async fn schedule(
        &mut self,
        target: &EntityPath,
        outgoing: Vec<ServiceBusMessage>,
        enqueue_at: time::OffsetDateTime,
    ) -> Result<Vec<i64>, BackendError> {
        let sender = self.sender(target).await?;
        sender
            .schedule_messages(outgoing, enqueue_at)
            .await
            .map_err(amqp_err)
    }

    pub async fn cancel_scheduled(
        &mut self,
        target: &EntityPath,
        sequence_number: i64,
    ) -> Result<(), BackendError> {
        let sender = self.sender(target).await?;
        sender
            .cancel_scheduled_message(sequence_number)
            .await
            .map_err(amqp_err)
    }

    pub(crate) async fn stateless_write(
        &mut self,
        target: &EntityPath,
        write: crate::StatelessWrite,
        phase: &crate::WritePhase,
    ) -> crate::StatelessReceipt {
        use crate::{StatelessReceipt as Receipt, StatelessWrite as Write};

        let unknown = || Receipt::Unknown {
            destination_id: None,
        };
        match write {
            Write::Complete { .. } => Receipt::NotSent,
            Write::Schedule { message, at } => {
                let Ok(outgoing) = build_messages(&[*message]) else {
                    return Receipt::NotSent;
                };
                if at <= time::OffsetDateTime::now_utc() || !phase.begin(None) {
                    return Receipt::NotSent;
                }
                match self.schedule(target, outgoing, at).await.as_deref() {
                    Err(error) if schedule_rejected(error) => Receipt::NotSent,
                    Ok([sequence]) => Receipt::Scheduled(*sequence),
                    _ => unknown(),
                }
            }
            Write::CancelScheduled(sequence) => {
                if !phase.begin(None) {
                    return Receipt::NotSent;
                }
                match self.cancel_scheduled(target, sequence).await {
                    Ok(()) => Receipt::Cancelled,
                    Err(error) if schedule_rejected(&error) => Receipt::NotSent,
                    Err(_) => unknown(),
                }
            }
            Write::Resend { source, sequence } => {
                let read = async {
                    let mut receiver = self.create_receiver(&source).await?;
                    let result = receiver
                        .peek_messages(1, Some(sequence))
                        .await
                        .map_err(amqp_err);
                    tokio::spawn(async move {
                        let _ = receiver.dispose().await;
                    });
                    let rows = result?;
                    let [row] = rows.as_slice() else {
                        return Err(BackendError::new("No exact source message."));
                    };
                    if row.sequence_number() != sequence {
                        return Err(BackendError::new("No exact source message."));
                    }
                    resubmit::copy_message(row.raw_amqp_message())
                };
                let Ok((outgoing, id)) = Box::pin(read).await else {
                    return Receipt::NotSent;
                };
                let Ok(sender) = self.sender(target).await else {
                    return Receipt::NotSent;
                };
                if !phase.begin(Some(&id)) {
                    return Receipt::NotSent;
                }
                match resubmit::send_route(sender, outgoing).await {
                    Ok(()) => Receipt::Resent(id),
                    Err(resubmit::RoutePublishError::Rejected(_)) => Receipt::NotSent,
                    Err(resubmit::RoutePublishError::Unconfirmed(_)) => Receipt::Unknown {
                        destination_id: Some(id),
                    },
                }
            }
        }
    }

    /// Retrieve deferred messages by sequence number. They come back locked,
    /// so they are registered like any other peek-lock receive.
    pub async fn receive_deferred(
        &mut self,
        source: &MessageSource,
        sequence_numbers: Vec<i64>,
    ) -> Result<Vec<SiftMessage>, BackendError> {
        source.require_receivable()?;
        self.expire_deliveries();
        let result = {
            let receiver = self.receiver(source).await?;
            single_attempt(receiver.receive_deferred_messages(sequence_numbers)).await
        };
        let received = self.finish_receiver_management(source, result)?;
        let mut out = Vec::with_capacity(received.len());
        for message in received {
            let mut sift = from_received(&message);
            let token = uuid::Uuid::from_bytes(*message.lock_token().as_inner()).to_string();
            sift.lock_token = Some(token.clone());
            self.locked.insert(
                token,
                LockedMessage {
                    source: source.clone(),
                    message,
                    management_settlement: true,
                    copy_unconfirmed: false,
                },
            );
            out.push(sift);
        }
        Ok(out)
    }

    /// Replace any existing held session, then accept and retain its receiver.
    pub async fn browse_session(
        &mut self,
        source: &MessageSource,
        session_id: Option<String>,
        count: u32,
    ) -> Result<SessionSnapshot, BackendError> {
        self.check_scope(&source.entity)?;
        if self.shutting_down {
            return Err(BackendError::new("this namespace has disconnected"));
        }
        if source.sub_queue != crate::MessageSubQueue::Main {
            return Err(BackendError::new(
                "sessions use the main entity; browse dead-letter messages from the dead-letter page",
            ));
        }
        if let Some(old) = self.sessions.remove(source) {
            tokio::time::timeout(CLOSE_WAIT, old.receiver.dispose()).await
                .map_err(|_| BackendError::new("Session release timed out. Wait for its lock to expire, then accept it again."))?
                .map_err(amqp_err)?;
        }
        let mut receiver = self
            .open_session_receiver(&source.entity, session_id)
            .await?;

        let peeked = match receiver.peek_messages(count.clamp(1, 1000), Some(0)).await {
            Ok(messages) => messages,
            Err(e) => {
                let _ = tokio::time::timeout(CLOSE_WAIT, receiver.dispose()).await;
                return Err(amqp_err(e));
            }
        };
        let messages = peeked.iter().map(from_peeked).collect();
        let state = read_session_state(&mut receiver)
            .await
            .unwrap_or(SessionState::Unavailable);
        let held = HeldSession {
            lease_id: uuid::Uuid::new_v4(),
            receiver,
            state,
            locked: HashMap::new(),
            messages,
        };
        let snapshot = held.snapshot();
        self.sessions.insert(source.clone(), held);
        Ok(snapshot)
    }

    async fn open_session_receiver(
        &mut self,
        entity: &EntityPath,
        session_id: Option<String>,
    ) -> Result<ServiceBusSessionReceiver, BackendError> {
        self.check_scope(entity)?;
        let options = ServiceBusSessionReceiverOptions {
            prefetch_count: 0,
            ..Default::default()
        };
        match (entity, session_id) {
            (EntityPath::Queue(name), Some(id)) => {
                self.client
                    .accept_session_for_queue(name.clone(), id, options)
                    .await
            }
            (EntityPath::Queue(name), None) => {
                self.client
                    .accept_next_session_for_queue(name.clone(), options)
                    .await
            }
            (EntityPath::Subscription { topic, name }, Some(id)) => {
                self.client
                    .accept_session_for_subscription(topic, name, id, options)
                    .await
            }
            (EntityPath::Subscription { topic, name }, None) => {
                self.client
                    .accept_next_session_for_subscription(topic, name, options)
                    .await
            }
            (other, _) => {
                return Err(BackendError::new(format!(
                    "cannot browse sessions on a {}",
                    other.kind()
                )));
            }
        }
        .map_err(amqp_err)
    }

    pub async fn receive_session(
        &mut self,
        source: &MessageSource,
        lease_id: uuid::Uuid,
        count: u32,
        sequence_numbers: Vec<i64>,
        max_wait: std::time::Duration,
        empty_deferred_is_error: bool,
    ) -> Result<SessionSnapshot, BackendError> {
        let result = self
            .receive_session_inner(
                source,
                lease_id,
                count,
                sequence_numbers,
                max_wait,
                empty_deferred_is_error,
            )
            .await;
        self.release_lost_session(source, lease_id, &result).await;
        result
    }

    pub async fn session_state(
        &mut self,
        target: &SessionStateTarget,
        change: Option<SessionStateChange>,
    ) -> Result<SessionState, SessionStateError> {
        let result = self.session_state_inner(target, change).await;
        if result
            .as_ref()
            .is_err_and(|failure| failure.error.session_lock_lost())
        {
            self.release_session(&target.source, target.lease_id).await;
        }
        result
    }

    async fn session_state_inner(
        &mut self,
        target: &SessionStateTarget,
        change: Option<SessionStateChange>,
    ) -> Result<SessionState, SessionStateError> {
        if self.shutting_down {
            return Err(BackendError::new("this namespace has disconnected").into());
        }
        let held = self.held_session(&target.source, target.lease_id)?;
        if held.receiver.session_id() != target.session_id {
            return Err(BackendError::new("the held session does not match this request").into());
        }
        let Some(change) = change else {
            return match read_session_state(&mut held.receiver).await {
                Ok(state) => {
                    held.state = state.clone();
                    Ok(state)
                }
                Err(error) => {
                    held.state = SessionState::Unavailable;
                    Err(error.into())
                }
            };
        };
        if held.state == SessionState::Unavailable {
            return Err(
                BackendError::new("read the current session state before changing it").into(),
            );
        }
        let (bytes, next) = match change {
            SessionStateChange::Set(bytes) => (Some(bytes.to_vec()), SessionState::Present(bytes)),
            SessionStateChange::Clear => (None, SessionState::Missing),
        };
        let result = tokio::time::timeout(
            SESSION_STATE_WAIT,
            held.receiver
                .write_session_state_once(bytes, SESSION_STATE_SERVER_WAIT),
        )
        .await;
        match result {
            Ok(Ok(())) => {
                held.state = next;
                Ok(held.state.clone())
            }
            result => {
                held.state = SessionState::Unavailable;
                let error = match result {
                    Ok(Err(error)) => amqp_err(error),
                    _ => BackendError::new("The session state write timed out."),
                };
                Err(SessionStateError {
                    error,
                    outcome_unknown: true,
                })
            }
        }
    }

    async fn receive_session_inner(
        &mut self,
        source: &MessageSource,
        lease_id: uuid::Uuid,
        count: u32,
        sequence_numbers: Vec<i64>,
        max_wait: std::time::Duration,
        empty_deferred_is_error: bool,
    ) -> Result<SessionSnapshot, BackendError> {
        let held = self.held_session(source, lease_id)?;
        let batch = if sequence_numbers.is_empty() {
            held.receiver
                .receive_messages_with_max_wait_time(count.clamp(1, 1000), max_wait)
                .await
        } else {
            held.receiver
                .receive_deferred_messages(sequence_numbers.iter().copied())
                .await
        }
        .map_err(amqp_err)?;
        if empty_deferred_is_error && !sequence_numbers.is_empty() && batch.is_empty() {
            let requested = match sequence_numbers.as_slice() {
                [sequence] => format!("sequence #{sequence}"),
                _ => "the requested sequences".to_owned(),
            };
            return Err(BackendError::new(format!(
                "No deferred messages were returned for {requested} in this session."
            )));
        }
        let shared_deadline = held.receiver.session_locked_until();
        for message in batch {
            let mut row = from_received(&message);
            if row.locked_until == Some(shared_deadline) {
                row.locked_until = None;
            }
            let token = uuid::Uuid::from_bytes(*message.lock_token().as_inner()).to_string();
            row.lock_token = Some(token.clone());
            // Receiving a peeked row upgrades it into a settleable delivery.
            held.messages
                .retain(|m| m.sequence_number != row.sequence_number);
            held.locked
                .retain(|_, delivery| delivery.message.sequence_number() != row.sequence_number);
            held.messages.push(row);
            held.locked.insert(
                token,
                SessionDelivery {
                    message,
                    via_management: !sequence_numbers.is_empty(),
                },
            );
        }
        held.messages.sort_by_key(|m| m.sequence_number);
        Ok(held.snapshot())
    }

    pub async fn renew_session(
        &mut self,
        source: &MessageSource,
        lease_id: uuid::Uuid,
        lock_token: Option<String>,
    ) -> Result<SessionSnapshot, BackendError> {
        let result = self.renew_session_inner(source, lease_id, lock_token).await;
        self.release_lost_session(source, lease_id, &result).await;
        result
    }

    async fn renew_session_inner(
        &mut self,
        source: &MessageSource,
        lease_id: uuid::Uuid,
        lock_token: Option<String>,
    ) -> Result<SessionSnapshot, BackendError> {
        let held = self.held_session(source, lease_id)?;
        if lock_token
            .as_deref()
            .is_some_and(|token| !held.locked.contains_key(token))
        {
            return Err(BackendError::new("the message lock is no longer held"));
        }
        // Azure locks session messages at the session level. The normal
        // message-renewal operation is invalid on a session entity, even
        // though azservicebus exposes it on its session receiver.
        held.receiver.renew_session_lock().await.map_err(amqp_err)?;
        Ok(held.snapshot())
    }

    pub async fn settle_session(
        &mut self,
        source: &MessageSource,
        lease_id: uuid::Uuid,
        token: &str,
        disposition: Disposition,
    ) -> Result<SessionSettlement, BackendError> {
        let result = self
            .settle_session_inner(source, lease_id, token, disposition)
            .await;
        self.release_lost_session(source, lease_id, &result).await;
        result
    }

    async fn settle_session_inner(
        &mut self,
        source: &MessageSource,
        lease_id: uuid::Uuid,
        token: &str,
        disposition: Disposition,
    ) -> Result<SessionSettlement, BackendError> {
        let held = self.held_session(source, lease_id)?;
        if held.messages.iter().any(|row| {
            row.lock_token.as_deref() == Some(token)
                && row
                    .locked_until
                    .is_some_and(|until| until <= time::OffsetDateTime::now_utc())
        }) {
            return Err(BackendError::new("the message lock expired"));
        }
        let delivery = held
            .locked
            .remove(token)
            .ok_or_else(|| BackendError::new("the message lock is no longer held"))?;
        let message = &delivery.message;
        let result = single_attempt(Box::pin(async {
            match disposition {
                Disposition::Complete => held.receiver.complete_message(message).await,
                Disposition::Abandon => held.receiver.abandon_message(message, None).await,
                Disposition::Defer => held.receiver.defer_message(message, None).await,
                Disposition::DeadLetter {
                    reason,
                    description,
                } => {
                    held.receiver
                        .dead_letter_message(
                            message,
                            DeadLetterOptions {
                                dead_letter_reason: reason,
                                dead_letter_error_description: description,
                                properties_to_modify: None,
                            },
                        )
                        .await
                }
            }
        }))
        .await
        .map_err(amqp_err);
        // After a submission error, keep only the inspectable row. The same
        // held delivery must not be offered again without a fresh receive.
        if result.is_ok() {
            held.messages
                .retain(|row| row.lock_token.as_deref() != Some(token));
        } else if let Some(row) = held
            .messages
            .iter_mut()
            .find(|row| row.lock_token.as_deref() == Some(token))
        {
            row.lock_token = None;
            row.locked_until = None;
        }
        result.map(|()| {
            if delivery.via_management {
                SessionSettlement::Confirmed
            } else {
                SessionSettlement::Submitted
            }
        })
    }

    fn held_session(
        &mut self,
        source: &MessageSource,
        lease_id: uuid::Uuid,
    ) -> Result<&mut HeldSession, BackendError> {
        let held = self
            .sessions
            .get_mut(source)
            .ok_or_else(|| BackendError::new("the session is no longer held; accept it again"))?;
        held.check(lease_id)?;
        Ok(held)
    }

    async fn release_lost_session<T>(
        &mut self,
        source: &MessageSource,
        lease_id: uuid::Uuid,
        result: &Result<T, BackendError>,
    ) {
        if result.as_ref().is_err_and(BackendError::session_lock_lost) {
            self.release_session(source, lease_id).await;
        }
    }

    /// Lease-checked release is idempotent, including for late UI responses.
    pub async fn release_session(&mut self, source: &MessageSource, lease_id: uuid::Uuid) {
        if self
            .sessions
            .get(source)
            .is_some_and(|held| held.lease_id == lease_id)
            && let Some(held) = self.sessions.remove(source)
        {
            let _ = tokio::time::timeout(CLOSE_WAIT, held.receiver.dispose()).await;
        }
    }

    pub(crate) async fn release_session_for_probe(&mut self, entity: EntityPath) {
        let source = MessageSource::main(entity);
        if let Some(lease_id) = self.sessions.get(&source).map(|held| held.lease_id) {
            self.release_session(&source, lease_id).await;
        }
    }

    /// Get (or open) the sender for a queue or topic.
    pub(crate) async fn sender(
        &mut self,
        target: &EntityPath,
    ) -> Result<&mut ServiceBusSender, BackendError> {
        self.check_scope(target)?;
        if self.shutting_down {
            return Err(BackendError::new("this namespace has disconnected"));
        }
        let path = match target {
            EntityPath::Queue(name) | EntityPath::Topic(name) => name.clone(),
            other => {
                return Err(BackendError::new(format!(
                    "cannot send to a {}",
                    other.kind()
                )));
            }
        };
        if !self.senders.contains_key(&path) {
            let sender = self
                .client
                .create_sender(&path, ServiceBusSenderOptions::default())
                .await
                .map_err(amqp_err)?;
            self.senders.insert(path.clone(), sender);
        }
        Ok(self
            .senders
            .get_mut(&path)
            .expect("sender was just inserted"))
    }

    /// Get (or open) the peek-lock receiver for a source. Receive-and-delete
    /// semantics are layered on top in [`Self::receive`].
    async fn receiver(
        &mut self,
        source: &MessageSource,
    ) -> Result<&mut ServiceBusReceiver, BackendError> {
        self.check_scope(&source.entity)?;
        if self.shutting_down {
            return Err(BackendError::new("this namespace has disconnected"));
        }
        if !self.receivers.contains_key(source) {
            let receiver = self.create_receiver(source).await?;
            self.receivers.insert(source.clone(), receiver);
        }
        Ok(self
            .receivers
            .get_mut(source)
            .expect("receiver was just inserted"))
    }

    pub(crate) async fn create_receiver(
        &mut self,
        source: &MessageSource,
    ) -> Result<ServiceBusReceiver, BackendError> {
        let options = ServiceBusReceiverOptions {
            receive_mode: ServiceBusReceiveMode::PeekLock,
            prefetch_count: 0,
            sub_queue: match source.sub_queue {
                crate::MessageSubQueue::Main => SubQueue::None,
                crate::MessageSubQueue::DeadLetter => SubQueue::DeadLetter,
                crate::MessageSubQueue::TransferDeadLetter => SubQueue::TransferDeadLetter,
            },
            ..Default::default()
        };
        match &source.entity {
            EntityPath::Queue(name) => self
                .client
                .create_receiver_for_queue(name.clone(), options)
                .await
                .map_err(amqp_err),
            EntityPath::Subscription { topic, name } => self
                .client
                .create_receiver_for_subscription(topic, name, options)
                .await
                .map_err(amqp_err),
            other => Err(BackendError::new(format!(
                "cannot receive from a {}",
                other.kind()
            ))),
        }
    }
}

// ---- conversions -------------------------------------------------------------

pub(crate) fn check_scope(
    scope: Option<&EntityPath>,
    entity: &EntityPath,
) -> Result<(), BackendError> {
    if scope.is_some_and(|scope| scope != entity) {
        return Err(BackendError::new(
            "This operation targets an entity outside the profile's messaging scope.",
        ));
    }
    Ok(())
}

fn amqp_err(e: impl std::fmt::Display) -> BackendError {
    BackendError::new(e.to_string())
}

fn needs_session_link(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    // Service Bus reports this as a general link error; the Rust SDK does
    // not expose a dedicated error kind for a missing session filter.
    message.contains("entity that requires sessions to create a non-sessionful message receiver")
        || (message.contains("session-enabled entity")
            && message.contains("without a session filter"))
}

fn schedule_rejected(error: &BackendError) -> bool {
    // The pinned SDK erases this response type. Only recognize the exact
    // management rejection prefix; transport and generic broker errors stay unknown.
    let Some(status) = error.message.strip_prefix("StatusError {code: StatusCode(") else {
        return false;
    };
    let Some((code, _)) = status.split_once("), description: ") else {
        return false;
    };
    matches!(code, "400" | "401" | "403" | "404" | "405" | "413" | "501")
}

fn check_session_lease(
    actual: uuid::Uuid,
    expected: uuid::Uuid,
    locked_until: time::OffsetDateTime,
) -> Result<(), BackendError> {
    if actual != expected {
        return Err(BackendError::new(
            "the session is no longer held; accept it again",
        ));
    }
    if locked_until <= time::OffsetDateTime::now_utc() {
        return Err(BackendError::new(
            "the session lock expired; accept the session again",
        ));
    }
    Ok(())
}

fn decoded_body(
    bytes: Option<&[u8]>,
    raw_body: &fe2o3_amqp_types::messaging::Body<fe2o3_amqp_types::primitives::Value>,
) -> DecodedBody {
    use fe2o3_amqp_types::messaging::Body;

    match raw_body {
        Body::Empty => DecodedBody::empty(),
        // The SDK convenience accessor rejects multipart data.
        Body::Data(parts) if parts.len() != 1 => decode(
            parts
                .iter()
                .flat_map(|part| part.0.iter().copied())
                .collect(),
        ),
        _ => match bytes {
            Some(bytes) => decode(bytes.to_vec()),
            None => DecodedBody::amqp_value(format!("{raw_body:#?}")),
        },
    }
}

fn broker_ids(
    properties: Option<&fe2o3_amqp_types::messaging::Properties>,
    body: &fe2o3_amqp_types::messaging::Body<fe2o3_amqp_types::primitives::Value>,
) -> sift_core::message::BrokerIds {
    use crate::peek_inspection::typed_id;
    use fe2o3_amqp_types::messaging::Body;
    sift_core::message::BrokerIds {
        message: properties.and_then(|p| p.message_id.as_ref()).map(typed_id),
        correlation: properties
            .and_then(|p| p.correlation_id.as_ref())
            .map(typed_id),
        data_sections: match body {
            Body::Data(parts) => parts.len(),
            _ => 0,
        },
    }
}

fn message_state(state: azservicebus::ServiceBusMessageState) -> MessageState {
    match state {
        azservicebus::ServiceBusMessageState::Active => MessageState::Active,
        azservicebus::ServiceBusMessageState::Deferred => MessageState::Deferred,
        azservicebus::ServiceBusMessageState::Scheduled => MessageState::Scheduled,
    }
}

pub(crate) fn from_peeked(m: &azservicebus::ServiceBusPeekedMessage) -> SiftMessage {
    peeked_with_body(m, decoded_body(m.body().ok(), &m.raw_amqp_message().body))
}

pub(crate) fn peeked_with_body(
    m: &azservicebus::ServiceBusPeekedMessage,
    body: DecodedBody,
) -> SiftMessage {
    let raw = m.raw_amqp_message();
    let annotations = raw.message_annotations.as_ref();
    let enqueued_time = properties::broker_time(annotations, "x-opt-enqueued-time");
    let absolute = raw
        .properties
        .as_ref()
        .and_then(|p| p.absolute_expiry_time.as_ref());
    let props = m.application_properties();
    SiftMessage {
        sequence_number: m.sequence_number(),
        message_id: m.message_id().map(std::borrow::Cow::into_owned),
        subject: m.subject().map(str::to_owned),
        content_type: m.content_type().map(str::to_owned),
        correlation_id: m.correlation_id().map(std::borrow::Cow::into_owned),
        session_id: m.session_id().map(str::to_owned),
        partition_key: properties::partition_key(annotations),
        reply_to_session_id: m.reply_to_session_id().map(str::to_owned),
        reply_to: m.reply_to().map(str::to_owned),
        to: m.to().map(str::to_owned),
        enqueued_time,
        expires_at: properties::expiry(absolute, enqueued_time, m.time_to_live()),
        scheduled_enqueue_time: properties::scheduled_enqueue_time(annotations),
        enqueued_sequence_number: properties::enqueued_sequence_number(annotations),
        time_to_live: m.time_to_live(),
        delivery_count: raw
            .header
            .as_ref()
            .and_then(|h| h.delivery_count.checked_add(1)),
        state: message_state(m.state()),
        lock_token: None,
        locked_until: None,
        dead_letter_reason: properties::text(props, "DeadLetterReason"),
        dead_letter_error_description: properties::text(props, "DeadLetterErrorDescription"),
        dead_letter_source: properties::dead_letter_source(annotations),
        broker_ids: Some(Box::new(broker_ids(raw.properties.as_ref(), &raw.body))),
        application_properties: properties::incoming(m.application_properties()),
        body,
    }
}

fn from_received(m: &azservicebus::ServiceBusReceivedMessage) -> SiftMessage {
    let raw = m.raw_amqp_message();
    let annotations = raw.message_annotations.as_ref();
    SiftMessage {
        sequence_number: m.sequence_number(),
        message_id: m.message_id().map(std::borrow::Cow::into_owned),
        subject: m.subject().map(str::to_owned),
        content_type: m.content_type().map(str::to_owned),
        correlation_id: m.correlation_id().map(std::borrow::Cow::into_owned),
        session_id: m.session_id().map(str::to_owned),
        partition_key: properties::partition_key(annotations),
        reply_to_session_id: m.reply_to_session_id().map(str::to_owned),
        reply_to: m.reply_to().map(str::to_owned),
        to: m.to().map(str::to_owned),
        enqueued_time: Some(m.enqueued_time()),
        expires_at: Some(m.expires_at()),
        scheduled_enqueue_time: properties::scheduled_enqueue_time(annotations),
        enqueued_sequence_number: properties::enqueued_sequence_number(annotations),
        time_to_live: m.time_to_live(),
        delivery_count: m.delivery_count(),
        state: message_state(m.state()),
        lock_token: None,
        locked_until: m.locked_until(),
        dead_letter_reason: m.dead_letter_reason().map(str::to_owned),
        dead_letter_error_description: m.dead_letter_error_description().map(str::to_owned),
        dead_letter_source: m.dead_letter_source().map(str::to_owned),
        broker_ids: Some(Box::new(broker_ids(raw.properties.as_ref(), &raw.body))),
        application_properties: properties::incoming(m.application_properties()),
        body: decoded_body(m.body().ok(), &raw.body),
    }
}

pub(crate) fn build_messages(
    messages: &[OutboundMessage],
) -> Result<Vec<ServiceBusMessage>, BackendError> {
    messages.iter().map(to_service_bus_message).collect()
}

/// Validate a message for a side-effect-free publish preview using the same
/// wire conversion as dispatch. Do not let an unrepresentable TTL be rounded.
pub fn validate_publish_message(out: &OutboundMessage) -> Result<(), BackendError> {
    if out
        .time_to_live
        .is_some_and(|ttl| !ttl.subsec_nanos().is_multiple_of(1_000_000))
    {
        return Err(BackendError::new(
            "Time to live must have millisecond precision.",
        ));
    }
    to_service_bus_message(out).map(drop)
}

pub(crate) fn to_service_bus_message(
    out: &OutboundMessage,
) -> Result<ServiceBusMessage, BackendError> {
    out.validate_properties_for_send()
        .map_err(BackendError::new)?;
    let mut message = ServiceBusMessage::new(out.payload());

    if let Some(id) = &out.message_id {
        message
            .set_message_id(id.clone())
            .map_err(|e| BackendError::new(format!("invalid message id: {e}")))?;
    }
    if let Some(session) = &out.session_id {
        message
            .set_session_id(Some(session.clone()))
            .map_err(|e| BackendError::new(format!("invalid session id: {e}")))?;
    }
    if let Some(ttl) = out.time_to_live {
        message
            .set_time_to_live(Some(ttl))
            .map_err(|e| BackendError::new(format!("invalid time to live: {e}")))?;
    }
    if let Some(key) = &out.partition_key {
        message
            .set_partition_key(Some(key.clone()))
            .map_err(|e| BackendError::new(format!("invalid partition key: {e}")))?;
    }
    if let Some(session) = &out.reply_to_session_id {
        message
            .set_reply_to_session_id(Some(session.clone()))
            .map_err(|e| BackendError::new(format!("invalid reply-to session id: {e}")))?;
    }
    if let Some(time) = out.scheduled_enqueue_time {
        message.set_scheduled_enqueue_time(time);
    }
    message.set_subject(out.subject.clone());
    message.set_content_type(out.content_type.clone());
    message.set_correlation_id(out.correlation_id.clone());
    message.set_to(out.to.clone());
    message.set_reply_to(out.reply_to.clone());

    if !out.application_properties.is_empty() {
        let mut props = ApplicationProperties::default();
        for (key, value) in &out.application_properties {
            let value = properties::to_amqp(value)
                .ok_or_else(|| BackendError::new(format!("unsupported custom property {key:?}")))?;
            props.0.insert(key.clone(), value);
        }
        *message.application_properties_mut() = Some(props);
    }
    Ok(message)
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[test]
    fn publish_preview_validates_wire_fields_without_a_connection() {
        let accepted = OutboundMessage {
            raw_bytes: Some(vec![0, 255, 23]),
            time_to_live: Some(std::time::Duration::from_millis(1250)),
            ..OutboundMessage::default()
        };
        assert!(validate_publish_message(&accepted).is_ok());
        let too_precise = OutboundMessage {
            time_to_live: Some(std::time::Duration::from_nanos(1)),
            ..accepted
        };
        assert!(validate_publish_message(&too_precise).is_err());
        let too_long = OutboundMessage {
            session_id: Some("X".repeat(129)),
            ..OutboundMessage::default()
        };
        assert!(validate_publish_message(&too_long).is_err());
    }

    #[test]
    fn stale_session_commands_cannot_act_on_replacement_receiver() {
        let current = uuid::Uuid::new_v4();
        let old = uuid::Uuid::new_v4();
        let future = time::OffsetDateTime::now_utc() + time::Duration::minutes(1);
        assert!(check_session_lease(current, current, future).is_ok());
        let error = check_session_lease(current, old, future).expect_err("stale lease rejected");
        assert!(error.session_lock_lost());
    }

    #[test]
    fn session_deadline_rejects_operations_before_contacting_broker() {
        let lease = uuid::Uuid::new_v4();
        let past = time::OffsetDateTime::now_utc() - time::Duration::seconds(1);
        let error = check_session_lease(lease, lease, past).expect_err("expired lock rejected");
        assert!(error.session_lock_lost());
    }

    #[test]
    fn lock_loss_is_distinct_from_retryable_transport_errors() {
        assert!(BackendError::new("com.microsoft:session-lock-lost").session_lock_lost());
        assert!(
            BackendError::new("The session lock was lost. Request a new session.")
                .session_lock_lost()
        );
        assert!(BackendError::new("The lock supplied is invalid. Either the lock expired, or the message has already been removed.").lock_lost());
        assert!(BackendError::new("com.microsoft:message-lock-lost").lock_lost());
        assert!(!BackendError::new("com.microsoft:message-lock-lost").session_lock_lost());
        assert!(!BackendError::new("connection interrupted").lock_lost());
    }
}
