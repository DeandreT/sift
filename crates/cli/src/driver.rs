use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, at, bounded, select_biased};
use serde_json::Value;
use sift_backend::{
    BackendError, BackendHandle, Command, EntityInfo, EntityPath, Event, InspectionError,
    MessageSource, MessageSubQueue, NamespaceId, RequestId,
};
use sift_core::config::{AuthMethod, NamespaceProfile, RetryConfig};
use sift_core::connection::NamespaceConnection;
use sift_core::secrets::SecretString;

use crate::args::{Listing, Read};
use crate::output::{ErrorKind, Failure};
use crate::{profile, records};

const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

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
                std::process::exit(i32::from(ErrorKind::Cancelled.exit()));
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

    fn check(&self) -> Result<(), Failure> {
        select_biased! {
            recv(self.cancelled) -> _ => Err(Failure::cancelled()),
            recv(self.alarm) -> _ => Err(Failure::timeout()),
            default => Ok(()),
        }
    }
}

fn stopped() -> Failure {
    Failure::new(
        ErrorKind::Failed,
        "The Service Bus worker stopped before returning a result.",
    )
}

#[derive(Debug)]
pub struct Connection {
    handle: BackendHandle,
    events: Receiver<Event>,
    namespace: NamespaceId,
    scope: Option<EntityPath>,
    scoped_session_required: bool,
}

impl Connection {
    pub fn open(
        profile: NamespaceProfile,
        secret: SecretString,
        retry: RetryConfig,
        deadline: &Deadline,
    ) -> Result<Self, Failure> {
        deadline.check()?;
        let (handle, events) = sift_backend::spawn_with_retry(Arc::new(|| {}), retry);
        let mut connection = Self {
            handle,
            events,
            namespace: profile.id,
            scope: None,
            scoped_session_required: false,
        };
        let (scope, scoped_session_required) = connection
            .exchange(
                deadline,
                |req, _| Command::Connect {
                    req,
                    profile,
                    secret,
                },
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
            .map_err(|error| broker_failure(&error, false))?;
        connection.scope = scope;
        connection.scoped_session_required = scoped_session_required;
        Ok(connection)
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
        loop {
            let event = deadline.wait(&self.events)?;
            if matches!(event, Event::Disconnected { ns } if ns == self.namespace) {
                return Err(Failure::new(
                    ErrorKind::Failed,
                    "The Service Bus connection closed.",
                ));
            }
            if let Some(result) = pick(event, req, self.namespace) {
                return Ok(result);
            }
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
    let profile_selector = profile_selector.to_owned();
    let (send, receive) = bounded(1);
    // Platform credential APIs can block. Keep them off the deadline owner.
    std::thread::Builder::new()
        .name("sift-cli-credential".into())
        .spawn(move || {
            let result = (|| {
                let config = profile::load()?;
                let profile = profile::select(&config, &profile_selector)?.clone();
                let secret = profile::load_secret(&profile)?;
                Ok((profile, secret, config.retry))
            })();
            let _ = send.send(result);
        })
        .map_err(|_| stopped())?;
    let (profile, secret, retry) = deadline.wait(&receive)??;
    let scope = check_scope(&profile, &secret, &read)?;
    let connection = Connection::open(profile, secret, retry, &deadline)?;
    let result = if connection.scope == scope {
        connection
            .read(read, &deadline)
            .and_then(|rows| deadline.check().map(|()| rows))
    } else {
        Err(Failure::new(
            ErrorKind::Failed,
            "The confirmed connection did not match the requested scope.",
        ))
    };
    drop(connection);
    if deadline.cancelled.try_recv().is_ok() {
        return Err(Failure::cancelled());
    }
    result
}

fn check_scope(
    profile: &NamespaceProfile,
    secret: &SecretString,
    read: &Read,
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
    }
    .map(EntityPath::from);
    if let Some(path) = &scope
        && !matches!(read, Read::Peek { source, .. } if &source.entity == path)
    {
        return Err(Failure::new(
            ErrorKind::Authorization,
            "This profile permits message Peek only on its saved entity.",
        ));
    }
    Ok(scope)
}

fn broker_failure(error: &BackendError, transfer: bool) -> Failure {
    // The shared desktop bridge currently exposes display strings. Use them
    // only to classify known statuses. Neither message nor detail is emitted.
    let message = error.message.to_ascii_lowercase();
    if error.authorization_denied() || error.message == sift_mgmt::auth::PRINCIPAL_HELP {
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
