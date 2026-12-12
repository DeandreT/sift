use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, at, bounded, select_biased};
use serde_json::Value;
use sift_backend::{
    BackendError, BackendHandle, BatchProgress, BatchSendReport, Command, EntityInfo, EntityPath,
    Event, InspectionError, MessageSource, MessageSubQueue, NamespaceId, OpId, ReceiveMode,
    ReplayPlan, ReplayProgress, ReplayReport, ReplaySelection, RequestId, RouteConnection,
};
use sift_core::config::{AppConfig, AuthMethod, ConfigError, NamespaceProfile, RetryConfig};
use sift_core::connection::NamespaceConnection;
use sift_core::message_batch::ImportedBatch;
use sift_core::secrets::SecretString;

use crate::args::{Listing, Read};
use crate::output::{ErrorKind, Failure};
use crate::{profile, records};

const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);
static RECEIPT_AT_RISK: AtomicBool = AtomicBool::new(false);

pub fn set_receipt_at_risk(effects_possible: bool) {
    RECEIPT_AT_RISK.store(effects_possible, Ordering::Relaxed);
}

#[derive(Debug)]
pub struct Deadline {
    alarm: Receiver<Instant>,
    cancelled: Receiver<()>,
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
            alarm: at(Instant::now() + timeout),
            cancelled,
        })
    }

    pub fn wait<T>(&self, receiver: &Receiver<T>) -> Result<T, Failure> {
        select_biased! {
            recv(self.cancelled) -> _ => Err(Failure::cancelled()),
            recv(self.alarm) -> _ => Err(Failure::timeout()),
            recv(receiver) -> result => result.map_err(|_| stopped()),
        }
    }

    pub(crate) fn check(&self) -> Result<(), Failure> {
        select_biased! {
            recv(self.cancelled) -> _ => Err(Failure::cancelled()),
            recv(self.alarm) -> _ => Err(Failure::timeout()),
            default => Ok(()),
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
}

pub enum WriteWait {
    NotSubmitted(Failure),
    Submitted(Failure),
}

impl Connection {
    pub fn open(
        profile: NamespaceProfile,
        secret: SecretString,
        retry: RetryConfig,
        deadline: &Deadline,
    ) -> Result<Self, Failure> {
        let expected = credential_scope(&profile, &secret)?;
        deadline.check()?;
        let (handle, events) = sift_backend::spawn_with_retry(Arc::new(|| {}), retry);
        let generation = handle.next_request();
        let mut connection = Self {
            handle,
            events,
            namespace: profile.id,
            generation,
            scope: None,
            scoped_session_required: false,
        };
        let (scope, scoped_session_required) =
            connection.connect(deadline, connection.route(), profile, secret)?;
        if expected != scope {
            return Err(Failure::new(
                ErrorKind::Failed,
                "The confirmed connection did not match the requested scope.",
            ));
        }
        connection.scope = scope;
        connection.scoped_session_required = scoped_session_required;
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
        let (scope, _) = self.connect(deadline, route, profile, secret)?;
        require_namespace_write(scope.as_ref())?;
        Ok(route)
    }

    fn connect(
        &self,
        deadline: &Deadline,
        route: RouteConnection,
        profile: NamespaceProfile,
        secret: SecretString,
    ) -> Result<(Option<EntityPath>, bool), Failure> {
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
                    Some(result.map(|_| (None, false)))
                }
                Event::ConnectedEntity {
                    req,
                    ns,
                    entity,
                    requires_session,
                    ..
                } if req == request && ns == namespace => {
                    Some(Ok((Some(entity), requires_session)))
                }
                _ => None,
            },
        )?
        .map_err(|error| broker_failure(&error, false))
    }

    pub(crate) fn exchange_write<T>(
        &self,
        deadline: &Deadline,
        send: impl FnOnce(RequestId, NamespaceId) -> Command,
        pick: impl Fn(Event, RequestId, NamespaceId) -> Option<Result<T, BackendError>>,
    ) -> Result<T, Failure> {
        deadline.check()?;
        let req = self.handle.next_request();
        if !self.handle.try_send(send(req, self.namespace)) {
            return Err(stopped());
        }
        set_receipt_at_risk(true);
        self.response(deadline, self.namespace, req, pick)
            .map_err(|_| Failure::unknown_write())?
            .map_err(|error| crate::management::write_failure(&error))
    }

    fn exchange<T>(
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
        self.response(deadline, self.namespace, req, pick)
    }

    fn response<T>(
        &self,
        deadline: &Deadline,
        namespace: NamespaceId,
        req: RequestId,
        pick: impl Fn(Event, RequestId, NamespaceId) -> Option<Result<T, BackendError>>,
    ) -> Result<Result<T, BackendError>, Failure> {
        loop {
            let event = deadline.wait(&self.events)?;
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

    pub fn receive_for_replay(
        &self,
        deadline: &Deadline,
        source: &MessageSource,
        count: u32,
    ) -> Result<Vec<ReplaySelection>, Failure> {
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
        rows.into_iter()
            .map(|row| {
                let lock_token = row.lock_token.ok_or(Failure::new(
                    ErrorKind::Failed,
                    "The source did not lock a delivery for replay.",
                ))?;
                Ok(ReplaySelection {
                    sequence_number: row.sequence_number,
                    lock_token,
                })
            })
            .collect()
    }

    pub fn replay(
        &self,
        deadline: &Deadline,
        source: &MessageSource,
        plan: ReplayPlan,
        progress: ReplayProgress,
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
            |op, ns| Command::SendImportedBatch {
                op,
                ns,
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
        )
    }

    fn write<T>(
        &self,
        deadline: &Deadline,
        send: impl FnOnce(OpId, NamespaceId) -> Command,
        pick: impl Fn(Event, OpId, NamespaceId) -> Option<T>,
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
            if let Some(result) = pick(event, op, self.namespace) {
                return Ok(result);
            }
            // Keep waiting for the worker report after a connection event:
            // its typed receipt can still establish what happened in flight.
        }
    }

    fn read(&self, request: Read, deadline: &Deadline) -> Result<Vec<Value>, Failure> {
        match request {
            Read::List(listing) => self.list(&listing, deadline),
            Read::Get(path) => {
                let entity = self
                    .exchange(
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
                            } if req == request && ns == namespace && path == actual => {
                                Some(result)
                            }
                            _ => None,
                        },
                    )?
                    .map_err(|error| broker_failure(&error, false))?;
                Ok(vec![records::entity(&entity)])
            }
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
        let rows = page.result.map_err(|error| match error {
            InspectionError::Broker(error) => broker_failure(&error, transfer),
            InspectionError::PageSizeExceeded => Failure::new(
                ErrorKind::Failed,
                "The broker returned more messages than requested.",
            ),
            InspectionError::PayloadBudgetExceeded => Failure::new(
                ErrorKind::Failed,
                "The page exceeds the payload budget; use a smaller limit.",
            ),
        })?;
        Ok(records::messages(&rows, source, include_payload))
    }

    fn list(&self, listing: &Listing, deadline: &Deadline) -> Result<Vec<Value>, Failure> {
        let entities = self
            .exchange(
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
                        Some(result.map(|items| {
                            items.into_iter().map(EntityInfo::Queue).collect::<Vec<_>>()
                        }))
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
                        result
                            .map(|items| items.into_iter().map(EntityInfo::Subscription).collect()),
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
            .map_err(|error| broker_failure(&error, false))?;
        Ok(entities.iter().map(records::entity).collect())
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

pub fn remote(
    profile_selector: &str,
    read: Read,
    timeout: Duration,
) -> Result<Vec<Value>, Failure> {
    let deadline = Deadline::new(timeout)?;
    let (profile, secret, retry) = credentials(profile_selector, &deadline)?;
    check_scope(&profile, &secret, &read)?;
    let connection = Connection::open(profile, secret, retry, &deadline)?;
    let result = connection
        .read(read, &deadline)
        .and_then(|rows| deadline.check().map(|()| rows));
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
            .map_err(|error| match error {
                ConfigError::Busy => Failure::new(
                    ErrorKind::Conflict,
                    "Another Sift process is changing profiles. Retry after it finishes.",
                ),
                _ => Failure::new(ErrorKind::Failed, "Could not read the Sift configuration."),
            })
            .and_then(|snapshot| snapshot);
            let _ = send.send(result);
        })
        .map_err(|_| stopped())?;
    deadline.wait(&receive)?
}

fn check_scope(
    profile: &NamespaceProfile,
    secret: &SecretString,
    read: &Read,
) -> Result<(), Failure> {
    let scope = credential_scope(profile, secret)?;
    if let Some(path) = &scope
        && !matches!(read, Read::Peek { source, .. } if &source.entity == path)
    {
        return Err(Failure::new(
            ErrorKind::Authorization,
            "This profile permits message Peek only on its saved entity.",
        ));
    }
    Ok(())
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

pub fn check_write_scope(profile: &NamespaceProfile, secret: &SecretString) -> Result<(), Failure> {
    require_namespace_write(credential_scope(profile, secret)?.as_ref())
}

fn require_namespace_write(scope: Option<&EntityPath>) -> Result<(), Failure> {
    if scope.is_some() {
        return Err(Failure::new(
            ErrorKind::Authorization,
            "Guarded writes require a namespace connection; entity-scoped profiles support Peek only.",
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
) -> Result<SecretString, Failure> {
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

fn write_credential(
    saved: &NamespaceProfile,
    input: WriteCredential,
) -> Result<SecretString, Failure> {
    let secret = match input {
        WriteCredential::Saved => profile::load_secret(saved)?,
        WriteCredential::EmulatorStdin => profile::read_emulator_credential(saved)?,
    };
    // Desktop profile updates can replace the vault entry before writing the
    // new config. Never use an environment label for a different namespace.
    if matches!(saved.auth, AuthMethod::ConnectionString) {
        let parsed = NamespaceConnection::parse(secret.expose()).map_err(|_| {
            Failure::new(
                ErrorKind::InvalidInput,
                "The saved connection string is invalid.",
            )
        })?;
        if saved.endpoint.as_ref() != Some(&parsed.endpoint)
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
    }
    profile::load()?
        .check_profile_connection(saved.id, Some(saved))
        .map_err(|_| {
            Failure::new(
                ErrorKind::Authorization,
                "The saved profile changed. Preview and confirm the operation again.",
            )
        })?;
    Ok(secret)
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
