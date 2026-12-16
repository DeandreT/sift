use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, at, bounded, never, select_biased};
use serde_json::Value;
use sift_backend::{
    BackendError, BackendHandle, BatchProgress, BatchSendReport, Command, EntityInfo, EntityPath,
    Event, InspectedMessage, InspectionError, MessageSource, MessageSubQueue, NamespaceId, OpId,
    ReceiveMode, ReplayPlan, ReplayProgress, ReplayReport, ReplaySelection, RequestId,
    RouteConnection,
};
use sift_core::config::{AppConfig, AuthMethod, ConfigError, NamespaceProfile, RetryConfig};
use sift_core::connection::NamespaceConnection;
use sift_core::message_batch::ImportedBatch;
use sift_core::secrets::SecretString;

use crate::args::{Listing, Read};
use crate::output::{ErrorKind, Failure};
use crate::{profile, records};

pub(crate) const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
static RECEIPT_AT_RISK: AtomicBool = AtomicBool::new(false);

pub fn set_receipt_at_risk(effects_possible: bool) {
    RECEIPT_AT_RISK.store(effects_possible, Ordering::Relaxed);
}

#[derive(Debug)]
pub struct Deadline {
    pub(crate) until: Instant,
    pub(crate) cancelled: Receiver<()>,
    input_closed: Receiver<()>,
}

impl Deadline {
    pub fn new(timeout: Duration) -> Result<Self, Failure> {
        let (signal, cancelled) = bounded(1);
        ctrlc::set_handler(move || {
            if matches!(
                signal.try_send(()),
                Err(crossbeam_channel::TrySendError::Disconnected(()))
            ) {
                // The request is done but output may be blocked on a pipe.
                let kind = if RECEIPT_AT_RISK.load(Ordering::Relaxed) {
                    ErrorKind::PartialOrUnknown
                } else {
                    ErrorKind::Cancelled
                };
                std::process::exit(i32::from(kind.exit()));
            }
        })
        .map_err(|_| Failure::new(ErrorKind::Failed, "Could not register cancellation."))?;
        Ok(Self {
            until: Instant::now() + timeout,
            cancelled,
            input_closed: never(),
        })
    }

    pub(crate) fn for_request(&self, timeout: Duration, input_closed: &Receiver<()>) -> Self {
        let mut deadline = self.with_input(input_closed);
        deadline.until = deadline.until.min(Instant::now() + timeout);
        deadline
    }

    pub(crate) fn with_input(&self, input_closed: &Receiver<()>) -> Self {
        Self {
            until: self.until,
            cancelled: self.cancelled.clone(),
            input_closed: input_closed.clone(),
        }
    }

    pub fn wait<T>(&self, receiver: &Receiver<T>) -> Result<T, Failure> {
        select_biased! {
            recv(self.cancelled) -> _ => Err(Failure::cancelled()),
            recv(self.input_closed) -> _ => Err(Failure::cancelled()),
            recv(at(self.until)) -> _ => Err(Failure::timeout()),
            recv(receiver) -> result => result.map_err(|_| stopped()),
        }
    }

    pub(crate) fn check(&self) -> Result<(), Failure> {
        select_biased! {
            recv(self.cancelled) -> _ => Err(Failure::cancelled()),
            recv(self.input_closed) -> _ => Err(Failure::cancelled()),
            default => if Instant::now() >= self.until {
                Err(Failure::timeout())
            } else {
                Ok(())
            },
        }
    }
}

pub(crate) fn stopped() -> Failure {
    Failure::new(
        ErrorKind::Failed,
        "The Service Bus worker stopped before returning a result.",
    )
}

#[derive(Debug)]
pub struct Connection {
    pub(crate) handle: BackendHandle,
    events: Receiver<Event>,
    pub(crate) namespace: NamespaceId,
    generation: RequestId,
    pub(crate) scope: Option<EntityPath>,
    scoped_session_required: bool,
    pub(crate) namespace_host: String,
}

pub enum WriteWait {
    NotSubmitted(Failure),
    Submitted(Failure),
}

/// Failure to obtain a typed result from a command accepted by the backend
/// cannot establish whether a mutation was sent or applied.
pub(crate) struct ExchangeFailure {
    pub failure: Failure,
    pub queued: bool,
}

impl Connection {
    pub fn open_write(
        profile: NamespaceProfile,
        secret: SecretString,
        retry: RetryConfig,
        deadline: &Deadline,
        scope: Option<&EntityPath>,
    ) -> Result<Self, Failure> {
        let connection = Self::open(profile, secret, retry, deadline)?;
        if connection.scope.as_ref() != scope {
            return Err(scope_changed());
        }
        Ok(connection)
    }

    pub fn open(
        profile: NamespaceProfile,
        secret: SecretString,
        retry: RetryConfig,
        deadline: &Deadline,
    ) -> Result<Self, Failure> {
        Self::open_with(profile, secret, retry, deadline, false)
    }

    pub(crate) fn open_lock_owner(
        profile: NamespaceProfile,
        secret: SecretString,
        retry: RetryConfig,
        deadline: &Deadline,
    ) -> Result<Self, Failure> {
        Self::open_with(profile, secret, retry, deadline, true)
    }

    fn open_with(
        profile: NamespaceProfile,
        secret: SecretString,
        retry: RetryConfig,
        deadline: &Deadline,
        lock_owner: bool,
    ) -> Result<Self, Failure> {
        let expected = credential_scope(&profile, &secret)?;
        deadline.check()?;
        let wake = Arc::new(|| {});
        let (handle, events) = if lock_owner {
            sift_backend::spawn_lock_owner(wake, retry)
        } else {
            sift_backend::spawn_with_retry(wake, retry)
        };
        let generation = handle.next_request();
        let mut connection = Self {
            handle,
            events,
            namespace: profile.id,
            generation,
            scope: None,
            scoped_session_required: false,
            namespace_host: String::new(),
        };
        let (scope, scoped_session_required, host) =
            connection.connect(deadline, connection.route(), profile, secret)?;
        if expected != scope {
            return Err(Failure::new(
                ErrorKind::Failed,
                "The confirmed connection did not match the requested scope.",
            ));
        }
        connection.scope = scope;
        connection.scoped_session_required = scoped_session_required;
        connection.namespace_host = host;
        Ok(connection)
    }

    pub const fn route(&self) -> RouteConnection {
        RouteConnection {
            ns: self.namespace,
            generation: self.generation,
        }
    }

    pub fn connect_peer(
        &self,
        deadline: &Deadline,
        profile: NamespaceProfile,
        secret: SecretString,
    ) -> Result<RouteConnection, Failure> {
        let route = RouteConnection {
            ns: profile.id,
            generation: self.handle.next_request(),
        };
        let (scope, _, _) = self.connect(deadline, route, profile, secret)?;
        require_namespace_write(scope.as_ref())?;
        Ok(route)
    }

    pub fn disconnect_peer(&self, ns: NamespaceId) {
        debug_assert_ne!(ns, self.namespace);
        let _ = self.handle.try_send(Command::Disconnect { ns });
    }

    fn connect(
        &self,
        deadline: &Deadline,
        route: RouteConnection,
        profile: NamespaceProfile,
        secret: SecretString,
    ) -> Result<(Option<EntityPath>, bool, String), Failure> {
        deadline.check()?;
        if !self.handle.try_send(Command::Connect {
            req: route.generation,
            profile,
            secret,
        }) {
            return Err(stopped());
        }
        self.response(
            deadline,
            route.ns,
            route.generation,
            |event, request, namespace| match event {
                Event::Connected { req, ns, result } if req == request && ns == namespace => {
                    let connected = result.map(|info| {
                        let host = info.namespace_host.unwrap_or_default();
                        (None, false, host)
                    });
                    Some(connected)
                }
                Event::ConnectedEntity {
                    req,
                    ns,
                    entity,
                    host,
                    requires_session,
                    ..
                } if req == request && ns == namespace => {
                    Some(Ok((Some(entity), requires_session, host)))
                }
                _ => None,
            },
            |_| {},
        )?
        .map_err(|error| broker_failure(&error, false))
    }

    pub(crate) fn exchange_write<T>(
        &self,
        deadline: &Deadline,
        send: impl FnOnce(RequestId, NamespaceId) -> Command,
        pick: impl Fn(Event, RequestId, NamespaceId) -> Option<Result<T, BackendError>>,
    ) -> Result<Result<T, BackendError>, Failure> {
        deadline.check()?;
        let req = self.handle.next_request();
        if !self.handle.try_send(send(req, self.namespace)) {
            return Err(stopped());
        }
        set_receipt_at_risk(true);
        self.response(deadline, self.namespace, req, pick, |_| {})
            .map_err(|_| Failure::unknown_write())
    }

    fn exchange<T>(
        &self,
        deadline: &Deadline,
        send: impl FnOnce(RequestId, NamespaceId) -> Command,
        pick: impl Fn(Event, RequestId, NamespaceId) -> Option<Result<T, BackendError>>,
    ) -> Result<Result<T, BackendError>, Failure> {
        self.exchange_observing(deadline, send, pick, |_| {})
            .map_err(|error| error.failure)
    }

    pub(crate) fn exchange_observing<T>(
        &self,
        deadline: &Deadline,
        send: impl FnOnce(RequestId, NamespaceId) -> Command,
        pick: impl FnMut(Event, RequestId, NamespaceId) -> Option<Result<T, BackendError>>,
        observe: impl FnMut(&Event),
    ) -> Result<Result<T, BackendError>, ExchangeFailure> {
        deadline.check().map_err(|failure| ExchangeFailure {
            failure,
            queued: false,
        })?;
        let req = self.handle.next_request();
        if !self.handle.try_send(send(req, self.namespace)) {
            return Err(ExchangeFailure {
                failure: stopped(),
                queued: false,
            });
        }
        self.response(deadline, self.namespace, req, pick, observe)
            .map_err(|failure| ExchangeFailure {
                failure,
                queued: true,
            })
    }

    fn response<T>(
        &self,
        deadline: &Deadline,
        namespace: NamespaceId,
        req: RequestId,
        mut pick: impl FnMut(Event, RequestId, NamespaceId) -> Option<Result<T, BackendError>>,
        mut observe: impl FnMut(&Event),
    ) -> Result<Result<T, BackendError>, Failure> {
        loop {
            let event = deadline.wait(&self.events)?;
            observe(&event);
            if matches!(event, Event::Disconnected { ns } if ns == namespace) {
                return Err(Failure::new(
                    ErrorKind::Failed,
                    "The Service Bus connection closed.",
                ));
            }
            if let Some(result) = pick(event, req, namespace) {
                return Ok(result);
            }
        }
    }

    pub(crate) fn events(&self) -> &Receiver<Event> {
        &self.events
    }

    pub(crate) fn namespace(&self) -> NamespaceId {
        self.namespace
    }

    pub fn receive_for_replay(
        &self,
        deadline: &Deadline,
        source: &MessageSource,
        count: u32,
    ) -> Result<Vec<ReplaySelection>, Failure> {
        let rows = self.receive_locked(deadline, source, count)?;
        rows.into_iter().map(|row| replay_selection(&row)).collect()
    }

    pub fn receive_locked(
        &self,
        deadline: &Deadline,
        source: &MessageSource,
        count: u32,
    ) -> Result<Vec<sift_core::message::SiftMessage>, Failure> {
        if self.scoped_session_required && source.sub_queue == MessageSubQueue::Main {
            return Err(Failure::new(
                ErrorKind::Unsupported,
                "This source requires a session receiver.",
            ));
        }
        let rows = self
            .exchange(
                deadline,
                |req, ns| Command::ReceiveMessages {
                    req,
                    ns,
                    source: source.clone(),
                    mode: ReceiveMode::PeekLock,
                    count,
                },
                |event, request, namespace| match event {
                    Event::Messages {
                        req,
                        ns,
                        source: actual,
                        received: true,
                        result,
                        ..
                    } if req == request && ns == namespace && &actual == source => Some(result),
                    _ => None,
                },
            )?
            .map_err(|_| {
                Failure::new(
                    ErrorKind::Failed,
                    "The source did not return locked deliveries.",
                )
            })?;
        if rows.len() > count as usize {
            return Err(Failure::new(
                ErrorKind::Failed,
                "The source exceeded the replay limit.",
            ));
        }
        Ok(rows)
    }

    pub fn replay(
        &self,
        deadline: &Deadline,
        source: &MessageSource,
        plan: ReplayPlan,
        progress: ReplayProgress,
        mut receiver_lost: impl FnMut(),
    ) -> Result<Result<ReplayReport, BackendError>, WriteWait> {
        self.write(
            deadline,
            |op, _| Command::ReplayRouted {
                op,
                source: source.clone(),
                plan,
                progress,
            },
            |event, expected_op, namespace| match event {
                Event::ReplayFinished { op, ns, result }
                    if op == expected_op && ns == namespace =>
                {
                    Some(result)
                }
                _ => None,
            },
            |event| {
                if matches!(event, Event::LocksInvalidated { ns, source: actual, .. }
                    if *ns == self.namespace && actual == source)
                {
                    receiver_lost();
                }
            },
        )
    }

    pub fn validate_endpoint(
        &self,
        deadline: &Deadline,
        route: RouteConnection,
        path: &EntityPath,
        sending: bool,
    ) -> Result<(), Failure> {
        use sift_mgmt::EntityStatus;

        deadline.check()?;
        if let Some(scope) = &self.scope {
            // The scoped connection was already verified with an AMQP link.
            // The real sender or receiver independently requires its own grant.
            if route == self.route() && scope == path {
                return Ok(());
            }
            return Err(outside_write_scope());
        }
        let req = self.handle.next_request();
        if !self.handle.try_send(Command::GetEntity {
            req,
            ns: route.ns,
            path: path.clone(),
        }) {
            return Err(stopped());
        }
        let actual = self
            .response(
                deadline,
                route.ns,
                req,
                |event, request, namespace| match event {
                    Event::Entity {
                        req,
                        ns,
                        path: actual,
                        result,
                    } if req == request && ns == namespace && &actual == path => Some(result),
                    _ => None,
                },
                |_| {},
            )?
            .map_err(|error| broker_failure(&error, false))?;
        let blocked = if sending {
            EntityStatus::SendDisabled
        } else {
            EntityStatus::ReceiveDisabled
        };
        if &actual.path() != path
            || matches!(actual.status(), Some(status) if status == EntityStatus::Disabled || status == blocked)
        {
            return Err(Failure::new(
                ErrorKind::Failed,
                "The broker endpoint did not match the requested write route.",
            ));
        }
        Ok(())
    }

    pub fn publish(
        &self,
        deadline: &Deadline,
        target: &EntityPath,
        batch: ImportedBatch,
        progress: BatchProgress,
    ) -> Result<BatchSendReport, WriteWait> {
        self.write(
            deadline,
            |op, _| Command::SendImportedBatch {
                op,
                route: self.route(),
                target: target.clone(),
                batch,
                progress,
            },
            |event, expected_op, namespace| match event {
                Event::BatchSendFinished {
                    op,
                    ns,
                    target: actual,
                    report,
                } if op == expected_op && ns == namespace && &actual == target => Some(report),
                _ => None,
            },
            |_| {},
        )
    }

    pub fn stateless(
        &self,
        deadline: &Deadline,
        target: &EntityPath,
        write: sift_backend::StatelessWrite,
    ) -> Result<sift_backend::StatelessReceipt, WriteWait> {
        let phase = sift_backend::WritePhase::default();
        let identity = self.route();
        let result = self.write(
            deadline,
            |op, _| Command::StatelessWrite {
                op,
                route: identity,
                target: target.clone(),
                write,
                phase: phase.clone(),
            },
            |event, expected, _| match event {
                Event::StatelessWriteFinished {
                    op,
                    route,
                    target: actual,
                    receipt,
                } if op == expected && route == identity && &actual == target => Some(receipt),
                _ => None,
            },
            |_| {},
        );
        match result {
            Err(WriteWait::Submitted(error)) => phase.stop().ok_or(WriteWait::NotSubmitted(error)),
            result => result,
        }
    }

    fn write<T>(
        &self,
        deadline: &Deadline,
        send: impl FnOnce(OpId, NamespaceId) -> Command,
        pick: impl Fn(Event, OpId, NamespaceId) -> Option<T>,
        mut observe: impl FnMut(&Event),
    ) -> Result<T, WriteWait> {
        deadline.check().map_err(WriteWait::NotSubmitted)?;
        let op = self.handle.next_op();
        if !self.handle.try_send(send(op, self.namespace)) {
            return Err(WriteWait::NotSubmitted(stopped()));
        }
        set_receipt_at_risk(true);
        loop {
            let event = match deadline.wait(&self.events) {
                Ok(event) => event,
                Err(error) => {
                    let _ = self.handle.try_send(Command::CancelOp(op));
                    return Err(WriteWait::Submitted(error));
                }
            };
            observe(&event);
            if let Some(result) = pick(event, op, self.namespace) {
                return Ok(result);
            }
            // Keep waiting for the worker report after a connection event:
            // its typed receipt can still establish what happened in flight.
        }
    }

    fn read(&self, request: Read, deadline: &Deadline) -> Result<Vec<Value>, Failure> {
        match request {
            Read::List(listing) => Ok(self
                .list(&listing, deadline)?
                .iter()
                .map(records::entity)
                .collect()),
            Read::Get(path) => Ok(vec![records::entity(&self.get(&path, deadline)?)]),
            Read::Peek {
                source,
                from_sequence,
                limit,
                include_payload,
            } => self.peek(&source, from_sequence, limit, include_payload, deadline),
        }
    }

    fn peek(
        &self,
        source: &MessageSource,
        from_seq: Option<i64>,
        count: u32,
        include_payload: bool,
        deadline: &Deadline,
    ) -> Result<Vec<Value>, Failure> {
        let rows = self.inspect_page(source, from_seq, count, include_payload, deadline)?;
        Ok(records::messages(&rows, source, include_payload))
    }

    pub fn inspect_page(
        &self,
        source: &MessageSource,
        from_seq: Option<i64>,
        count: u32,
        include_payload: bool,
        deadline: &Deadline,
    ) -> Result<Vec<InspectedMessage>, Failure> {
        deadline.check()?;
        if self.scoped_session_required && source.sub_queue == MessageSubQueue::Main {
            return Err(Failure::new(
                ErrorKind::Unsupported,
                "Peek on a messaging-only session-required entity's main source is not supported.",
            ));
        }
        let (reply, response) = bounded(1);
        let req = self.handle.next_request();
        let ns = self.namespace;
        if !self.handle.try_send(Command::InspectMessages {
            req,
            generation: self.generation,
            ns,
            source: source.clone(),
            from_seq,
            count,
            payload_budget: include_payload.then_some(records::MAX_BODY_BYTES),
            reply,
        }) {
            return Err(stopped());
        }
        let page = deadline.wait(&response)?;
        if page.req != req || page.ns != ns || &page.source != source || page.from_seq != from_seq {
            return Err(Failure::new(
                ErrorKind::Failed,
                "The Service Bus response did not match the read.",
            ));
        }
        let transfer = source.sub_queue == MessageSubQueue::TransferDeadLetter;
        page.result.map_err(|error| match error {
            InspectionError::Broker(error) => broker_failure(&error, transfer),
            InspectionError::PageSizeExceeded => Failure::new(
                ErrorKind::Failed,
                "The broker returned more messages than requested.",
            ),
            InspectionError::PayloadBudgetExceeded => Failure::new(
                ErrorKind::Failed,
                "The page exceeds the payload budget; use a smaller limit.",
            ),
        })
    }

    pub fn get(&self, path: &EntityPath, deadline: &Deadline) -> Result<EntityInfo, Failure> {
        self.exchange(
            deadline,
            |req, ns| Command::GetEntity {
                req,
                ns,
                path: path.clone(),
            },
            |event, request, namespace| match event {
                Event::Entity {
                    req,
                    ns,
                    path: actual,
                    result,
                } if req == request && ns == namespace && *path == actual => Some(result),
                _ => None,
            },
        )?
        .map_err(|error| broker_failure(&error, false))
    }

    pub fn list(&self, listing: &Listing, deadline: &Deadline) -> Result<Vec<EntityInfo>, Failure> {
        self.exchange(
            deadline,
            |req, ns| match listing {
                Listing::Queues => Command::ListQueues { req, ns },
                Listing::Topics => Command::ListTopics { req, ns },
                Listing::Subscriptions(topic) => Command::ListSubscriptions {
                    req,
                    ns,
                    topic: topic.clone(),
                },
                Listing::Rules {
                    topic,
                    subscription,
                } => Command::ListRules {
                    req,
                    ns,
                    topic: topic.clone(),
                    subscription: subscription.clone(),
                },
            },
            |event, request, namespace| match (event, listing) {
                (Event::Queues { req, ns, result }, Listing::Queues)
                    if req == request && ns == namespace =>
                {
                    Some(
                        result.map(|items| {
                            items.into_iter().map(EntityInfo::Queue).collect::<Vec<_>>()
                        }),
                    )
                }
                (Event::Topics { req, ns, result }, Listing::Topics)
                    if req == request && ns == namespace =>
                {
                    Some(result.map(|items| items.into_iter().map(EntityInfo::Topic).collect()))
                }
                (
                    Event::Subscriptions {
                        req,
                        ns,
                        topic,
                        result,
                    },
                    Listing::Subscriptions(expected),
                ) if req == request && ns == namespace && &topic == expected => Some(
                    result.map(|items| items.into_iter().map(EntityInfo::Subscription).collect()),
                ),
                (
                    Event::Rules {
                        req,
                        ns,
                        topic,
                        subscription,
                        result,
                    },
                    Listing::Rules {
                        topic: expected_topic,
                        subscription: expected_subscription,
                    },
                ) if req == request
                    && ns == namespace
                    && &topic == expected_topic
                    && &subscription == expected_subscription =>
                {
                    Some(result.map(|items| items.into_iter().map(EntityInfo::Rule).collect()))
                }
                _ => None,
            },
        )?
        .map_err(|error| broker_failure(&error, false))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.handle.try_send(Command::Shutdown);
        // The event channel closes when the runtime and its pending work have
        // stopped. On timeout or cancellation, a stuck peer must not keep the
        // one-shot process alive while the backend attempts link cleanup.
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        while self.events.recv_deadline(deadline).is_ok() {}
    }
}

pub fn replay_selection(row: &sift_core::message::SiftMessage) -> Result<ReplaySelection, Failure> {
    let lock_token = row.lock_token.clone().ok_or(Failure::new(
        ErrorKind::Failed,
        "The source did not lock the delivery.",
    ))?;
    Ok(ReplaySelection {
        sequence_number: row.sequence_number,
        lock_token,
    })
}

pub fn remote(
    profile_selector: &str,
    read: Read,
    timeout: Duration,
) -> Result<Vec<Value>, Failure> {
    let deadline = Deadline::new(timeout)?;
    let (profile, secret, retry) = match &read {
        Read::List(Listing::Rules { .. }) | Read::Get(EntityPath::Rule { .. }) => {
            management_credentials(profile_selector, &deadline)?
        }
        _ => credentials(profile_selector, &deadline)?,
    };
    let target = match &read {
        Read::Peek { source, .. } => Some(&source.entity),
        _ => None,
    };
    check_scope(&profile, &secret, target)?;
    let connection = Connection::open(profile, secret, retry, &deadline)?;
    let result = connection.read(read, &deadline);
    finish_read(connection, &deadline, result)
}

pub fn finish_read<T>(
    connection: Connection,
    deadline: &Deadline,
    result: Result<T, Failure>,
) -> Result<T, Failure> {
    let result = result.and_then(|value| deadline.check().map(|()| value));
    drop(connection);
    if deadline.cancelled.try_recv().is_ok() {
        return Err(Failure::cancelled());
    }
    result
}

pub(crate) fn credentials(
    profile_selector: &str,
    deadline: &Deadline,
) -> Result<(NamespaceProfile, SecretString, RetryConfig), Failure> {
    load_credentials(profile_selector, deadline, false)
}

pub(crate) fn management_credentials(
    profile_selector: &str,
    deadline: &Deadline,
) -> Result<(NamespaceProfile, SecretString, RetryConfig), Failure> {
    load_credentials(profile_selector, deadline, true)
}

fn load_credentials(
    profile_selector: &str,
    deadline: &Deadline,
    management: bool,
) -> Result<(NamespaceProfile, SecretString, RetryConfig), Failure> {
    let profile_selector = profile_selector.to_owned();
    let (send, receive) = bounded(1);
    // Platform credential APIs can block. Keep them off the deadline owner.
    std::thread::Builder::new()
        .name("sift-cli-credential".into())
        .spawn(move || {
            let result = AppConfig::with_locked_snapshot(|config| {
                let profile = profile::select(config, &profile_selector)?.clone();
                if management {
                    profile::require_management(&profile)?;
                }
                profile::validate_connection_settings(&profile)?;
                let secret = profile::load_secret(&profile)?;
                if matches!(profile.auth, AuthMethod::ConnectionString) {
                    let current = NamespaceConnection::parse(secret.expose()).map_err(|_| {
                        Failure::new(ErrorKind::InvalidInput, "The saved connection string is invalid.")
                    })?;
                    if management && current.entity_path.is_some() {
                        return Err(profile::management_required());
                    }
                    if profile.endpoint.as_ref().is_some_and(|expected| {
                        expected.as_str().trim_end_matches('/') != current.endpoint.as_str().trim_end_matches('/')
                    }) {
                        return Err(Failure::new(
                            ErrorKind::Conflict,
                            "The profile and credential identify different namespaces. Re-save the profile before using it.",
                        ));
                    }
                }
                Ok((profile, secret, config.retry))
            })
            .map_err(|error| snapshot_failure(&error))
            .and_then(|snapshot| snapshot);
            let _ = send.send(result);
        })
        .map_err(|_| stopped())?;
    deadline.wait(&receive)?
}

pub(crate) fn check_scope(
    profile: &NamespaceProfile,
    secret: &SecretString,
    target: Option<&EntityPath>,
) -> Result<(), Failure> {
    let scope = credential_scope(profile, secret)?;
    if let Some(path) = &scope
        && target != Some(path)
    {
        return Err(Failure::new(
            ErrorKind::Authorization,
            "This profile permits message Peek only on its saved entity.",
        ));
    }
    Ok(())
}

pub(crate) fn load_lock_profile(
    selector: String,
    expected: Option<NamespaceProfile>,
    deadline: &Deadline,
) -> Result<
    (
        NamespaceProfile,
        SecretString,
        AppConfig,
        Option<EntityPath>,
    ),
    Failure,
> {
    deadline.check()?;
    let (send, receive) = bounded(1);
    std::thread::Builder::new()
        .name("sift-cli-lock-credential".into())
        .spawn(move || {
            let result = AppConfig::with_locked_snapshot(|config| {
                let profile = profile::select(config, &selector)?.clone();
                if let Some(expected) = &expected {
                    config
                        .check_profile_connection(profile.id, Some(expected))
                        .map_err(|_| scope_changed())?;
                }
                profile::validate_connection_settings(&profile)?;
                let secret = profile::load_secret(&profile)?;
                let scope = verified_write_scope(&profile, WriteCredential::Saved, &secret)?;
                Ok((profile, secret, config.clone(), scope))
            })
            .map_err(|error| snapshot_failure(&error))
            .and_then(|snapshot| snapshot);
            let _ = send.send(result);
        })
        .map_err(|_| stopped())?;
    deadline.wait(&receive)?
}

fn credential_scope(
    profile: &NamespaceProfile,
    secret: &SecretString,
) -> Result<Option<EntityPath>, Failure> {
    let scope = if matches!(profile.auth, AuthMethod::ConnectionString) {
        NamespaceConnection::parse(secret.expose())
            .and_then(|parsed| parsed.data_scope(profile.sas_entity_is_topic))
            .map_err(|_| {
                Failure::new(
                    ErrorKind::InvalidInput,
                    "The saved connection string or its entity scope is invalid.",
                )
            })?
    } else {
        profile.data_scope.clone()
    };
    Ok(scope.map(EntityPath::from))
}

pub fn check_write_targets(
    scope: Option<&EntityPath>,
    paths: &[&EntityPath],
) -> Result<(), Failure> {
    if scope.is_some_and(|entity| paths.iter().any(|path| *path != entity)) {
        return Err(outside_write_scope());
    }
    Ok(())
}

pub const fn outside_write_scope() -> Failure {
    Failure::new(
        ErrorKind::Authorization,
        "The write must stay on the exact entity of its saved scoped profile.",
    )
}

fn scope_changed() -> Failure {
    Failure::new(
        ErrorKind::Authorization,
        "The saved profile or credential scope changed or is unbound. Re-save the connection and confirm again.",
    )
}

pub(crate) fn require_namespace_write(scope: Option<&EntityPath>) -> Result<(), Failure> {
    if scope.is_some() {
        return Err(Failure::new(
            ErrorKind::Authorization,
            "Explicit replay requires namespace connections at both endpoints.",
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub enum WriteCredential {
    Saved,
    EmulatorStdin,
}

pub fn credential(
    deadline: &Deadline,
    profile: NamespaceProfile,
    input: WriteCredential,
) -> Result<(SecretString, Option<EntityPath>), Failure> {
    deadline.check()?;
    let (send, receive) = bounded(1);
    std::thread::Builder::new()
        .name("sift-cli-credential".into())
        .spawn(move || {
            let _ = send.send(write_credential(&profile, input));
        })
        .map_err(|_| stopped())?;
    deadline.wait(&receive)?
}

fn snapshot_failure(error: &ConfigError) -> Failure {
    match error {
        ConfigError::Busy => Failure::new(
            ErrorKind::Conflict,
            "Another Sift process is changing profiles. Retry after it finishes.",
        ),
        _ => Failure::new(ErrorKind::Failed, "Could not read the Sift configuration."),
    }
}

fn write_credential(
    saved: &NamespaceProfile,
    input: WriteCredential,
) -> Result<(SecretString, Option<EntityPath>), Failure> {
    profile::validate_connection_settings(saved)?;
    // Never hold the profile lock while waiting on redirected input.
    let supplied = matches!(input, WriteCredential::EmulatorStdin)
        .then(|| profile::read_emulator_credential(saved))
        .transpose()?;
    AppConfig::with_locked_snapshot(|config| {
        let secret = match supplied {
            Some(secret) => secret,
            None => profile::load_secret(saved)?,
        };
        let scope = verified_write_scope(saved, input, &secret)?;
        config
            .check_profile_connection(saved.id, Some(saved))
            .map_err(|_| scope_changed())?;
        Ok((secret, scope))
    })
    .map_err(|error| snapshot_failure(&error))?
}

fn verified_write_scope(
    saved: &NamespaceProfile,
    input: WriteCredential,
    secret: &SecretString,
) -> Result<Option<EntityPath>, Failure> {
    let scope = if matches!(saved.auth, AuthMethod::ConnectionString) {
        let parsed = NamespaceConnection::parse(secret.expose()).map_err(|_| {
            Failure::new(
                ErrorKind::InvalidInput,
                "The saved connection string is invalid.",
            )
        })?;
        if saved.endpoint.as_ref() != Some(&parsed.endpoint)
            || saved
                .management_endpoint
                .as_ref()
                .is_some_and(|url| url != &parsed.https_base())
            || matches!(input, WriteCredential::EmulatorStdin) && !parsed.use_development_emulator
        {
            return Err(Failure::new(
                ErrorKind::Authorization,
                match input {
                    WriteCredential::Saved => {
                        "The saved credential is not bound to this profile's namespace. Resave the connection before applying."
                    }
                    WriteCredential::EmulatorStdin => {
                        "The stdin credential must use the saved profile's loopback emulator endpoint."
                    }
                },
            ));
        }
        let scope = parsed
            .data_scope(saved.sas_entity_is_topic)
            .map_err(|_| scope_changed())?;
        if scope.is_some() || saved.sas_credential_scope.is_some() {
            if matches!(input, WriteCredential::EmulatorStdin) {
                return Err(outside_write_scope());
            }
            let verified = sift_core::secrets::verify_scoped_sas_credential(
                saved,
                &parsed,
                &crate::vault::UnlockedVault,
            )
            .map_err(|_| scope_changed())?;
            if verified.is_none() || verified != scope {
                return Err(scope_changed());
            }
        }
        scope
    } else {
        saved.data_scope.clone()
    };
    Ok(scope.map(EntityPath::from))
}

pub(crate) fn broker_failure(error: &BackendError, transfer: bool) -> Failure {
    // The shared desktop bridge currently exposes display strings. Use them
    // only to classify known statuses. Neither message nor detail is emitted.
    let message = error.message.to_ascii_lowercase();
    if error.authorization_denied()
        || message.contains("not using the expected")
        || error.message == sift_mgmt::auth::PRINCIPAL_HELP
    {
        Failure::new(
            ErrorKind::Authorization,
            "The saved profile is not authorized for this read, or its sign-in is unavailable.",
        )
    } else if message.contains("timed out") || message.contains("deadline has elapsed") {
        Failure::timeout()
    } else if transfer
        && (message.contains("notfound")
            || message.contains("not found")
            || message.contains("not implemented")
            || message.contains("not supported"))
    {
        Failure::new(
            ErrorKind::Unsupported,
            "The broker did not expose transfer dead-letter browsing for this entity.",
        )
    } else if message.ends_with("was not found") || message.contains("amqperror(notfound)") {
        Failure::new(
            ErrorKind::NotFound,
            "The requested Service Bus entity was not found.",
        )
    } else {
        Failure::new(ErrorKind::Failed, "The Service Bus read failed.")
    }
}
