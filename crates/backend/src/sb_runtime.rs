//! Runtime messaging over azservicebus: one AMQP connection per namespace,
//! cached senders/receivers per entity, and a registry of peek-locked
//! messages so the UI can settle them later by lock token.

#[cfg(test)]
mod messaging_auth_tests;
mod resubmit;

use std::collections::HashMap;

use azservicebus::authorization::{
    AzureNamedKeyCredential, AzureSasCredential, SharedAccessCredential,
};
use azservicebus::core::BasicRetryPolicy;
use azservicebus::receiver::DeadLetterOptions;
use azservicebus::{
    ServiceBusClient, ServiceBusClientOptions, ServiceBusMessage, ServiceBusReceiveMode,
    ServiceBusReceiver, ServiceBusReceiverOptions, ServiceBusSender, ServiceBusSenderOptions,
    ServiceBusSessionReceiver, ServiceBusSessionReceiverOptions, SubQueue,
};
use fe2o3_amqp_types::messaging::ApplicationProperties;
use fe2o3_amqp_types::primitives::SimpleValue;
use sift_core::body::{DecodedBody, decode};
use sift_core::connection::{Credential, NamespaceConnection, TransportType};
use sift_core::message::{MessageState, OutboundMessage, SiftMessage};
use tokio_util::sync::CancellationToken;

use crate::bridge::{
    BackendError, Disposition, EntityPath, MessageSource, ReceiveMode, ReplayOutcome,
    ReplaySelection, SessionSnapshot,
};

/// A disconnected broker must not leave cleanup holding the namespace mutex.
const CLOSE_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
const PROBE_WAIT: std::time::Duration = std::time::Duration::from_secs(12);

struct HeldSession {
    lease_id: uuid::Uuid,
    receiver: ServiceBusSessionReceiver,
    state: Option<DecodedBody>,
    locked: HashMap<String, azservicebus::ServiceBusReceivedMessage>,
    /// Includes peeked rows as well as deliveries held in `locked`.
    messages: Vec<SiftMessage>,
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
        // Session deliveries share the session lock. A stale per-message
        // annotation must not disable settlement after session renewal.
        for row in &mut messages {
            if row.lock_token.is_some() {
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
}

/// One namespace's AMQP state. All operations take `&mut self` because the
/// azservicebus client and links do; callers hold this behind a tokio Mutex.
///
/// Receivers are always opened in peek-lock mode — azservicebus's
/// receive-and-delete path errors with `LockTokenNotFound` on brokers that
/// don't return a lock token for pre-settled deliveries, so sift implements
/// receive-and-delete as peek-lock followed by an immediate complete.
pub struct SbRuntime {
    client: ServiceBusClient<BasicRetryPolicy>,
    scope: Option<EntityPath>,
    receivers: HashMap<MessageSource, ServiceBusReceiver>,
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
        let client = ServiceBusClient::new_from_token_credential(namespace, credential, options)
            .await
            .map_err(amqp_err)?;
        Ok(Self {
            client,
            scope: None,
            receivers: HashMap::new(),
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
                        ServiceBusClient::unsecured()
                            .new_from_credential(authority, credential, options)
                            .await
                    } else {
                        ServiceBusClient::unsecured()
                            .new_from_named_key_credential(authority, key, options)
                            .await
                    }
                }
                Credential::SasToken(token) => {
                    ServiceBusClient::unsecured()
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
            ServiceBusClient::new_from_credential(
                &conn.fully_qualified_namespace,
                credential,
                options,
            )
            .await
        } else if let Credential::SasToken(token) = &conn.credential {
            ServiceBusClient::new_from_sas_credential(
                &conn.fully_qualified_namespace,
                AzureSasCredential::new(token.expose()),
                options,
            )
            .await
        } else {
            ServiceBusClient::new_from_connection_string(conn.raw().expose(), options).await
        }
        .map_err(amqp_err)?;
        tracing::info!(namespace = %conn.fully_qualified_namespace, "AMQP connection established");
        Ok(Self {
            client,
            scope: None,
            receivers: HashMap::new(),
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
        if self.scope.as_ref().is_some_and(|scope| scope != entity) {
            return Err(BackendError::new(
                "This operation targets an entity outside the profile's messaging scope.",
            ));
        }
        Ok(())
    }

    /// An AMQP connection and even CBS acceptance alone do not verify a grant.
    /// Require a messaging link with zero prefetch; never transfer a message.
    pub(crate) async fn verify_entity(
        &mut self,
        entity: &EntityPath,
        session_id: Option<&str>,
    ) -> Result<Option<String>, BackendError> {
        match entity {
            EntityPath::Subscription { .. } => self.verify_receiver(entity, session_id).await,
            EntityPath::Topic(_) => self.verify_sender(entity).await.map(|()| None),
            EntityPath::Queue(_) => {
                match self.verify_receiver(entity, session_id).await {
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
            EntityPath::Rule { .. } => Err(BackendError::new("Rules are not messaging destinations.")),
        }
    }

    async fn verify_receiver(
        &mut self,
        entity: &EntityPath,
        session_id: Option<&str>,
    ) -> Result<Option<String>, BackendError> {
        if session_id.is_some() {
            return self.verify_session(entity, session_id).await.map(Some);
        }
        let source = MessageSource {
            entity: entity.clone(),
            dead_letter: false,
        };
        let result = tokio::time::timeout(PROBE_WAIT, self.receiver(&source))
            .await
            .map_err(|_| BackendError::new("Opening the receive link timed out."))?;
        match result {
            Ok(_) => Ok(None),
            Err(error) if needs_session_link(&error.message) => {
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
        for (_, receiver) in std::mem::take(&mut self.receivers) {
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

    /// Peek without consuming. `from_seq` is the starting sequence number;
    /// `None` restarts from the front. An explicit number is always passed to
    /// the AMQP receiver so results don't depend on its internal cursor (a
    /// cached receiver would otherwise keep advancing across calls).
    pub async fn peek(
        &mut self,
        source: &MessageSource,
        from_seq: Option<i64>,
        count: u32,
    ) -> Result<Vec<SiftMessage>, BackendError> {
        let receiver = self.receiver(source).await?;
        let peeked = receiver
            .peek_messages(count, Some(from_seq.unwrap_or(0)))
            .await
            .map_err(amqp_err)?;
        Ok(peeked.iter().map(from_peeked).collect())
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
                    receiver
                        .complete_message(&message)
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
                        },
                    );
                }
            }
            out.push(sift);
        }
        Ok(out)
    }

    /// Settle a peek-locked message by its lock token.
    pub(crate) async fn settle_from(
        &mut self,
        source: &MessageSource,
        lock_token: &str,
        disposition: Disposition,
    ) -> Result<(), BackendError> {
        self.check_scope(&source.entity)?;
        if self
            .locked
            .get(lock_token)
            .is_some_and(|locked| &locked.source != source)
        {
            return Err(BackendError::new(
                "The message lock belongs to a different source.",
            ));
        }
        self.settle(lock_token, disposition).await
    }

    pub async fn settle(
        &mut self,
        lock_token: &str,
        disposition: Disposition,
    ) -> Result<(), BackendError> {
        let Some(locked) = self.locked.remove(lock_token) else {
            return Err(BackendError::new(
                "the message lock is no longer held (it may have expired)",
            ));
        };
        let Some(receiver) = self.receivers.get_mut(&locked.source) else {
            return Err(BackendError::new("the receiver for this message is gone"));
        };

        let result = match &disposition {
            Disposition::Complete => receiver.complete_message(&locked.message).await,
            Disposition::Abandon => receiver.abandon_message(&locked.message, None).await,
            Disposition::Defer => receiver.defer_message(&locked.message, None).await,
            Disposition::DeadLetter {
                reason,
                description,
            } => {
                receiver
                    .dead_letter_message(
                        &locked.message,
                        DeadLetterOptions {
                            dead_letter_reason: reason.clone(),
                            dead_letter_error_description: description.clone(),
                            properties_to_modify: None,
                        },
                    )
                    .await
            }
        };
        if let Err(e) = result {
            // Put it back so the user can retry (unless the lock expired).
            self.locked.insert(lock_token.to_owned(), locked);
            return Err(amqp_err(e));
        }
        Ok(())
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
        target: &EntityPath,
        lock_token: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, BackendError> {
        let locked = self
            .locked
            .get(lock_token)
            .ok_or_else(|| BackendError::new("the message lock is no longer held"))?;
        let (outgoing, _) = resubmit::copy_message(locked.message.raw_amqp_message())?;
        if !self
            .publish_resubmit(target, outgoing, cancellation)
            .await?
        {
            return Ok(false);
        }
        self.settle(lock_token, Disposition::Complete).await?;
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
            &locked.source == source && locked.message.sequence_number() == selected.sequence_number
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
            Some(
                receiver
                    .complete_message(&locked.message)
                    .await
                    .map(|()| locked.management_settlement)
                    .map_err(amqp_err),
            )
        };
        resubmit::settlement_outcome(destination_id, settlement)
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

    /// Retrieve deferred messages by sequence number. They come back locked,
    /// so they are registered like any other peek-lock receive.
    pub async fn receive_deferred(
        &mut self,
        source: &MessageSource,
        sequence_numbers: Vec<i64>,
    ) -> Result<Vec<SiftMessage>, BackendError> {
        let received = {
            let receiver = self.receiver(source).await?;
            receiver
                .receive_deferred_messages(sequence_numbers)
                .await
                .map_err(amqp_err)?
        };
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
        if source.dead_letter {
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
        let state = match receiver.session_state().await {
            Ok(bytes) if bytes.is_empty() => None,
            Ok(bytes) => Some(decode(bytes)),
            Err(e) => {
                tracing::debug!("could not read session state: {e}");
                None
            }
        };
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
    ) -> Result<SessionSnapshot, BackendError> {
        let result = self
            .receive_session_inner(source, lease_id, count, sequence_numbers, max_wait)
            .await;
        self.release_lost_session(source, lease_id, &result).await;
        result
    }

    async fn receive_session_inner(
        &mut self,
        source: &MessageSource,
        lease_id: uuid::Uuid,
        count: u32,
        sequence_numbers: Vec<i64>,
        max_wait: std::time::Duration,
    ) -> Result<SessionSnapshot, BackendError> {
        let held = self.held_session(source, lease_id)?;
        let batch = if sequence_numbers.is_empty() {
            held.receiver
                .receive_messages_with_max_wait_time(count.clamp(1, 1000), max_wait)
                .await
        } else {
            held.receiver
                .receive_deferred_messages(sequence_numbers.into_iter())
                .await
        }
        .map_err(amqp_err)?;
        for message in batch {
            let mut row = from_received(&message);
            let token = uuid::Uuid::from_bytes(*message.lock_token().as_inner()).to_string();
            row.lock_token = Some(token.clone());
            // Receiving a peeked row upgrades it into a settleable delivery.
            held.messages
                .retain(|m| m.sequence_number != row.sequence_number);
            held.locked
                .retain(|_, delivery| delivery.sequence_number() != row.sequence_number);
            held.messages.push(row);
            held.locked.insert(token, message);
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
    ) -> Result<(), BackendError> {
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
    ) -> Result<(), BackendError> {
        let held = self.held_session(source, lease_id)?;
        let message = held
            .locked
            .get(token)
            .ok_or_else(|| BackendError::new("the message lock is no longer held"))?;
        let result = match disposition {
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
        .map_err(amqp_err);
        // Keep retryable deliveries. Lock-loss errors must never offer retry.
        if result.is_ok() || result.as_ref().is_err_and(BackendError::lock_lost) {
            held.locked.remove(token);
            held.messages
                .retain(|row| row.lock_token.as_deref() != Some(token));
        }
        result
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
            let options = ServiceBusReceiverOptions {
                receive_mode: ServiceBusReceiveMode::PeekLock,
                prefetch_count: 0,
                sub_queue: if source.dead_letter {
                    SubQueue::DeadLetter
                } else {
                    SubQueue::None
                },
                ..Default::default()
            };
            let receiver = match &source.entity {
                EntityPath::Queue(name) => self
                    .client
                    .create_receiver_for_queue(name.clone(), options)
                    .await
                    .map_err(amqp_err)?,
                EntityPath::Subscription { topic, name } => self
                    .client
                    .create_receiver_for_subscription(topic, name, options)
                    .await
                    .map_err(amqp_err)?,
                other => {
                    return Err(BackendError::new(format!(
                        "cannot receive from a {}",
                        other.kind()
                    )));
                }
            };
            self.receivers.insert(source.clone(), receiver);
        }
        Ok(self
            .receivers
            .get_mut(source)
            .expect("receiver was just inserted"))
    }
}

// ---- conversions -------------------------------------------------------------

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
    match bytes {
        Some(bytes) => decode(bytes.to_vec()),
        // Value/Sequence bodies: render a debug preview.
        None => DecodedBody::amqp_value(format!("{raw_body:#?}")),
    }
}

fn app_properties(props: Option<&ApplicationProperties>) -> Vec<(String, String)> {
    props
        .map(|p| {
            p.0.iter()
                .map(|(k, v)| (k.clone(), simple_value_to_string(v)))
                .collect()
        })
        .unwrap_or_default()
}

fn simple_value_to_string(value: &SimpleValue) -> String {
    match value {
        SimpleValue::String(s) => s.clone(),
        SimpleValue::Bool(b) => b.to_string(),
        SimpleValue::Int(i) => i.to_string(),
        SimpleValue::Long(l) => l.to_string(),
        SimpleValue::Double(d) => (**d).to_string(),
        SimpleValue::Float(f) => (**f).to_string(),
        SimpleValue::Ubyte(v) => v.to_string(),
        SimpleValue::Ushort(v) => v.to_string(),
        SimpleValue::Uint(v) => v.to_string(),
        SimpleValue::Ulong(v) => v.to_string(),
        SimpleValue::Byte(v) => v.to_string(),
        SimpleValue::Short(v) => v.to_string(),
        other => format!("{other:?}"),
    }
}

fn message_state(state: azservicebus::ServiceBusMessageState) -> MessageState {
    match state {
        azservicebus::ServiceBusMessageState::Active => MessageState::Active,
        azservicebus::ServiceBusMessageState::Deferred => MessageState::Deferred,
        azservicebus::ServiceBusMessageState::Scheduled => MessageState::Scheduled,
    }
}

const UNSET_BROKER_TIME: time::OffsetDateTime = time::macros::datetime!(0001-01-01 00:00:00 +00:00);

fn optional_scheduled_time(value: time::OffsetDateTime) -> Option<time::OffsetDateTime> {
    (value > UNSET_BROKER_TIME).then_some(value)
}

fn from_peeked(m: &azservicebus::ServiceBusPeekedMessage) -> SiftMessage {
    SiftMessage {
        sequence_number: m.sequence_number(),
        message_id: m.message_id().map(std::borrow::Cow::into_owned),
        subject: m.subject().map(str::to_owned),
        content_type: m.content_type().map(str::to_owned),
        correlation_id: m.correlation_id().map(std::borrow::Cow::into_owned),
        session_id: m.session_id().map(str::to_owned),
        reply_to: m.reply_to().map(str::to_owned),
        to: m.to().map(str::to_owned),
        enqueued_time: Some(m.enqueued_time()),
        expires_at: Some(m.expires_at()),
        scheduled_enqueue_time: optional_scheduled_time(m.scheduled_enqueue_time()),
        time_to_live: m.time_to_live(),
        delivery_count: m.delivery_count(),
        state: message_state(m.state()),
        lock_token: None,
        locked_until: None,
        dead_letter_reason: m.dead_letter_reason().map(str::to_owned),
        dead_letter_error_description: m.dead_letter_error_description().map(str::to_owned),
        dead_letter_source: m.dead_letter_source().map(str::to_owned),
        application_properties: app_properties(m.application_properties()),
        body: decoded_body(m.body().ok(), &m.raw_amqp_message().body),
    }
}

fn from_received(m: &azservicebus::ServiceBusReceivedMessage) -> SiftMessage {
    SiftMessage {
        sequence_number: m.sequence_number(),
        message_id: m.message_id().map(std::borrow::Cow::into_owned),
        subject: m.subject().map(str::to_owned),
        content_type: m.content_type().map(str::to_owned),
        correlation_id: m.correlation_id().map(std::borrow::Cow::into_owned),
        session_id: m.session_id().map(str::to_owned),
        reply_to: m.reply_to().map(str::to_owned),
        to: m.to().map(str::to_owned),
        enqueued_time: Some(m.enqueued_time()),
        expires_at: Some(m.expires_at()),
        scheduled_enqueue_time: optional_scheduled_time(m.scheduled_enqueue_time()),
        time_to_live: m.time_to_live(),
        delivery_count: m.delivery_count(),
        state: message_state(m.state()),
        lock_token: None,
        locked_until: m.locked_until(),
        dead_letter_reason: m.dead_letter_reason().map(str::to_owned),
        dead_letter_error_description: m.dead_letter_error_description().map(str::to_owned),
        dead_letter_source: m.dead_letter_source().map(str::to_owned),
        application_properties: app_properties(m.application_properties()),
        body: decoded_body(m.body().ok(), &m.raw_amqp_message().body),
    }
}

pub(crate) fn build_messages(
    messages: &[OutboundMessage],
) -> Result<Vec<ServiceBusMessage>, BackendError> {
    messages.iter().map(to_service_bus_message).collect()
}

fn to_service_bus_message(out: &OutboundMessage) -> Result<ServiceBusMessage, BackendError> {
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
    message.set_subject(out.subject.clone());
    message.set_content_type(out.content_type.clone());
    message.set_correlation_id(out.correlation_id.clone());
    message.set_to(out.to.clone());
    message.set_reply_to(out.reply_to.clone());

    if !out.application_properties.is_empty() {
        let mut props = ApplicationProperties::default();
        for (key, value) in &out.application_properties {
            props
                .0
                .insert(key.clone(), SimpleValue::String(value.clone()));
        }
        *message.application_properties_mut() = Some(props);
    }
    Ok(message)
}

#[cfg(test)]
mod session_tests {
    use super::*;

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
