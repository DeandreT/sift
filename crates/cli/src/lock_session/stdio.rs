use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use crossbeam_channel::{Receiver, Sender, TrySendError, at, bounded, never, select_biased};
use serde::Deserialize;
use serde_json::json;
use sift_backend::{
    EntityPath, Event, LockAction, MessageSource, MessageSubQueue, SessionStateChange,
};
use uuid::Uuid;

use super::broker_session::BrokerSession;
use super::demo::DemoOwner;
use super::held_replay::HeldReplay;
use super::lines::read_record;
use super::{
    Approval, DeliveryRow, LOCK_LIMIT, Owner, ReceiveSelection, Reply, Settlement, observe,
};
use crate::args::{LockBinding, Output, Source};
use crate::driver::Deadline;
use crate::output::{self, ErrorKind, Failure, SCHEMA_VERSION};

const MAX_RECORD_BYTES: usize = 64 * 1024;
const FINAL_OUTPUT_GRACE: Duration = Duration::from_millis(500);

#[derive(Deserialize)]
struct Request {
    schema_version: u32,
    #[serde(rename = "request_id")]
    id: u32,
    #[serde(flatten)]
    operation: Operation,
}

#[derive(Deserialize)]
#[serde(tag = "command", content = "args", deny_unknown_fields)]
enum Operation {
    #[serde(rename = "demo.message.peek")]
    DemoPeek(DemoPeek),
    #[serde(rename = "message.receive")]
    Receive(Receive),
    #[serde(rename = "message.receive_deferred")]
    ReceiveDeferred(ReceiveDeferred),
    #[serde(rename = "message.renew")]
    Renew(Renew),
    #[serde(rename = "message.settle")]
    Settle(Settle),
    #[serde(rename = "message.replay")]
    Replay(HeldReplay),
    #[serde(rename = "session.accept")]
    Accept(SessionAccept),
    #[serde(rename = "session.receive")]
    SessionReceive(SessionReceive),
    #[serde(rename = "session.receive_deferred")]
    SessionReceiveDeferred(SessionReceiveDeferred),
    #[serde(rename = "session.renew")]
    SessionRenew(SessionUse),
    #[serde(rename = "session.settle")]
    SessionSettle(SessionSettle),
    #[serde(rename = "session.release")]
    SessionRelease(SessionUse),
    #[serde(rename = "session.state_read")]
    StateRead(StateRead),
    #[serde(rename = "session.state_set")]
    StateSet(StateSet),
    #[serde(rename = "session.state_clear")]
    StateClear(StateClear),
    #[serde(rename = "session.close")]
    Close,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DemoPeek {
    entity: Option<PeekEntity>,
    source: Option<Source>,
    from_sequence: Option<String>,
    limit: u32,
    #[serde(default)]
    include_payload: bool,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum PeekEntity {
    Queue { queue: String },
    Subscription { topic: String, subscription: String },
}

impl DemoPeek {
    fn run(self, owner: &DemoOwner) -> Result<Vec<serde_json::Value>, Failure> {
        let (entity, default_source) = match self.entity {
            Some(PeekEntity::Queue { queue }) => (EntityPath::Queue(queue), MessageSubQueue::Main),
            Some(PeekEntity::Subscription {
                topic,
                subscription,
            }) => (
                EntityPath::Subscription {
                    topic,
                    name: subscription,
                },
                MessageSubQueue::Main,
            ),
            None => (owner.source.entity.clone(), owner.source.sub_queue),
        };
        let source = MessageSource {
            entity,
            sub_queue: self.source.map_or(default_source, Into::into),
        };
        let from = self
            .from_sequence
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|_| Failure::invalid_target())?;
        owner.peek(source, from, self.limit, self.include_payload)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receive {
    limit: u32,
    #[serde(default)]
    include_payload: bool,
    approval: Approval,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiveDeferred {
    sequence_numbers: Vec<String>,
    #[serde(default)]
    include_payload: bool,
    approval: Approval,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Renew {
    handles: Vec<Uuid>,
    approval: Approval,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settle {
    handles: Vec<Uuid>,
    disposition: Settlement,
    reason: Option<String>,
    description: Option<String>,
    approval: Approval,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionAccept {
    session_id: Option<String>,
    limit: u32,
    #[serde(default)]
    include_payload: bool,
    approval: Approval,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionReceive {
    session_handle: Uuid,
    limit: u32,
    #[serde(default)]
    include_payload: bool,
    approval: Approval,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionReceiveDeferred {
    session_handle: Uuid,
    sequence_numbers: Vec<String>,
    #[serde(default)]
    include_payload: bool,
    approval: Approval,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionUse {
    session_handle: Uuid,
    approval: Approval,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SessionSettle {
    session_handle: Uuid,
    handle: Uuid,
    disposition: Settlement,
    reason: Option<String>,
    description: Option<String>,
    approval: Approval,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StateRead {
    session_handle: Uuid,
    #[serde(default)]
    include_payload: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StateSet {
    session_handle: Uuid,
    data_base64: String,
    #[serde(default)]
    approval: Approval,
    confirm_session: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StateClear {
    session_handle: Uuid,
    #[serde(default)]
    approval: Approval,
    confirm_session: Option<String>,
}

impl Operation {
    const fn name(&self) -> &'static str {
        match self {
            Self::DemoPeek(_) => "demo.message.peek",
            Self::Receive(_) => "message.receive",
            Self::ReceiveDeferred(_) => "message.receive_deferred",
            Self::Renew(_) => "message.renew",
            Self::Settle(_) => "message.settle",
            Self::Replay(_) => "message.replay",
            Self::Accept(_) => "session.accept",
            Self::SessionReceive(_) => "session.receive",
            Self::SessionReceiveDeferred(_) => "session.receive_deferred",
            Self::SessionRenew(_) => "session.renew",
            Self::SessionSettle(_) => "session.settle",
            Self::SessionRelease(_) => "session.release",
            Self::StateRead(_) => "session.state_read",
            Self::StateSet(_) => "session.state_set",
            Self::StateClear(_) => "session.state_clear",
            Self::Close => "session.close",
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one exhaustive typed request dispatch"
    )]
    fn apply(self, owner: &mut Owner, deadline: &Deadline) -> Reply {
        match self {
            Self::DemoPeek(_) => invalid_record().into(),
            Self::Receive(args) => delivery_reply(owner.receive(
                ReceiveSelection::Next(args.limit),
                args.include_payload,
                &args.approval,
                deadline,
            )),
            Self::ReceiveDeferred(args) => delivery_reply(
                ReceiveSelection::deferred(&args.sequence_numbers).and_then(|selection| {
                    owner.receive(selection, args.include_payload, &args.approval, deadline)
                }),
            ),
            Self::Renew(args) => {
                owner.act(&args.handles, &LockAction::Renew, &args.approval, deadline)
            }
            Self::Settle(args) => match args.disposition.action(args.reason, args.description) {
                Ok(action) => owner.act(&args.handles, &action, &args.approval, deadline),
                Err(error) => error.into(),
            },
            Self::Replay(args) => args.run(owner, deadline).unwrap_or_else(Into::into),
            Self::Accept(args) => owner
                .accept_session(
                    args.session_id.as_deref(),
                    args.limit,
                    args.include_payload,
                    &args.approval,
                    deadline,
                )
                .unwrap_or_else(Into::into),
            Self::SessionReceive(args) => owner
                .receive_session(
                    args.session_handle,
                    ReceiveSelection::Next(args.limit),
                    args.include_payload,
                    &args.approval,
                    deadline,
                )
                .unwrap_or_else(Into::into),
            Self::SessionReceiveDeferred(args) => {
                ReceiveSelection::deferred(&args.sequence_numbers)
                    .and_then(|selection| {
                        owner.receive_session(
                            args.session_handle,
                            selection,
                            args.include_payload,
                            &args.approval,
                            deadline,
                        )
                    })
                    .unwrap_or_else(Into::into)
            }
            Self::SessionRenew(args) => owner
                .renew_session(args.session_handle, &args.approval, deadline)
                .unwrap_or_else(Into::into),
            Self::SessionSettle(args) => args
                .disposition
                .action(args.reason, args.description)
                .and_then(|action| {
                    owner.settle_session(
                        args.session_handle,
                        args.handle,
                        action,
                        &args.approval,
                        deadline,
                    )
                })
                .unwrap_or_else(Into::into),
            Self::SessionRelease(args) => owner
                .release_session(args.session_handle, &args.approval)
                .unwrap_or_else(Into::into),
            Self::StateRead(args) => owner
                .read_session_state(args.session_handle, args.include_payload, deadline)
                .unwrap_or_else(Into::into),
            Self::StateSet(args) => decode_state(&args.data_base64)
                .and_then(|change| {
                    owner.write_session_state(
                        args.session_handle,
                        change,
                        &args.approval,
                        args.confirm_session.as_deref(),
                        deadline,
                    )
                })
                .unwrap_or_else(Into::into),
            Self::StateClear(args) => owner
                .write_session_state(
                    args.session_handle,
                    SessionStateChange::Clear,
                    &args.approval,
                    args.confirm_session.as_deref(),
                    deadline,
                )
                .unwrap_or_else(Into::into),
            Self::Close => {
                owner.stop();
                Reply::default()
            }
        }
    }

    fn apply_demo(self, owner: &mut DemoOwner) -> Reply {
        match self {
            Self::DemoPeek(args) => args.run(owner).into(),
            Self::Receive(args) => delivery_reply(owner.receive(
                None,
                ReceiveSelection::Next(args.limit),
                args.include_payload,
                &args.approval,
            )),
            Self::ReceiveDeferred(args) => delivery_reply(
                ReceiveSelection::deferred(&args.sequence_numbers).and_then(|selection| {
                    owner.receive(None, selection, args.include_payload, &args.approval)
                }),
            ),
            Self::Renew(args) => owner
                .act(&args.handles, LockAction::Renew, &args.approval)
                .unwrap_or_else(Into::into),
            Self::Settle(args) => args
                .disposition
                .action(args.reason, args.description)
                .and_then(|action| owner.act(&args.handles, action, &args.approval))
                .unwrap_or_else(Into::into),
            Self::Replay(args) => args.run_simulated(owner).unwrap_or_else(Into::into),
            Self::Accept(args) => owner
                .accept(
                    args.session_id,
                    args.limit,
                    args.include_payload,
                    &args.approval,
                )
                .unwrap_or_else(Into::into),
            Self::SessionReceive(args) => delivery_reply(owner.receive(
                Some(args.session_handle),
                ReceiveSelection::Next(args.limit),
                args.include_payload,
                &args.approval,
            )),
            Self::SessionReceiveDeferred(args) => delivery_reply(
                ReceiveSelection::deferred(&args.sequence_numbers).and_then(|selection| {
                    owner.receive(
                        Some(args.session_handle),
                        selection,
                        args.include_payload,
                        &args.approval,
                    )
                }),
            ),
            Self::SessionRenew(args) => owner
                .renew_session(args.session_handle, &args.approval)
                .unwrap_or_else(Into::into),
            Self::SessionSettle(args) => args
                .disposition
                .action(args.reason, args.description)
                .and_then(|action| {
                    owner.settle_session(args.session_handle, args.handle, action, &args.approval)
                })
                .unwrap_or_else(Into::into),
            Self::SessionRelease(args) => owner
                .release(args.session_handle, &args.approval)
                .unwrap_or_else(Into::into),
            Self::StateRead(args) => owner
                .read_state(args.session_handle, args.include_payload)
                .unwrap_or_else(Into::into),
            Self::StateSet(args) => decode_state(&args.data_base64)
                .and_then(|change| owner.write_state(args.session_handle, &change, &args.approval))
                .unwrap_or_else(Into::into),
            Self::StateClear(args) => owner
                .write_state(
                    args.session_handle,
                    &SessionStateChange::Clear,
                    &args.approval,
                )
                .unwrap_or_else(Into::into),
            Self::Close => {
                owner.stop();
                Reply::default()
            }
        }
    }
}

fn decode_state(value: &str) -> Result<SessionStateChange, Failure> {
    STANDARD
        .decode(value)
        .map(|bytes| SessionStateChange::Set(bytes.into()))
        .map_err(|_| {
            Failure::new(
                ErrorKind::InvalidInput,
                "Session state must be valid base64.",
            )
        })
}

fn delivery_reply(result: Result<Vec<DeliveryRow>, Failure>) -> Reply {
    result
        .map(|rows| {
            rows.into_iter()
                .map(|mut row| {
                    row.record["handle"] = json!(row.id);
                    row.record
                })
                .collect()
        })
        .into()
}

struct Input {
    records: Receiver<Vec<u8>>,
    closed: Receiver<()>,
    invalid: Arc<AtomicBool>,
}

impl Input {
    fn start() -> Result<Self, Failure> {
        let (sender, records) = bounded(1);
        let (finished, closed) = bounded::<()>(0);
        let invalid = Arc::new(AtomicBool::new(false));
        let reader_invalid = Arc::clone(&invalid);
        std::thread::Builder::new()
            .name("sift-cli-stdio".into())
            .spawn(move || {
                let mut stdin = io::stdin().lock();
                loop {
                    match read_record(&mut stdin, MAX_RECORD_BYTES) {
                        Ok(Some(record)) => match sender.try_send(record) {
                            Ok(()) => {}
                            Err(TrySendError::Full(_)) => {
                                reader_invalid.store(true, Ordering::Release);
                                break;
                            }
                            Err(TrySendError::Disconnected(_)) => break,
                        },
                        Ok(None) => break,
                        Err(_) => {
                            reader_invalid.store(true, Ordering::Release);
                            break;
                        }
                    }
                }
                // Dropping this channel wakes both an idle session and an
                // exchange awaiting a broker response; stdout is independent.
                drop(finished);
            })
            .map_err(|_| Failure::new(ErrorKind::Failed, "Could not start the stdio reader."))?;
        Ok(Self {
            records,
            closed,
            invalid,
        })
    }

    fn next(&self, owner: &mut StdioOwner, lifetime: &Deadline) -> Next {
        let expiry = owner.expiry().map_or_else(never, at);
        let events = match owner {
            StdioOwner::Broker(owner) => owner.connection.events().clone(),
            StdioOwner::Demo(_) => never(),
        };
        loop {
            select_biased! {
                recv(lifetime.cancelled) -> _ => return Next::End(Some(Failure::cancelled())),
                recv(at(lifetime.until)) -> _ => return Next::End(Some(Failure::timeout())),
                recv(expiry) -> _ => return Next::End(Some(owner.expired())),
                recv(self.closed) -> _ => return Next::End(
                    self.invalid.load(Ordering::Acquire).then(invalid_record),
                ),
                recv(events) -> event => {
                    if let StdioOwner::Broker(owner) = owner {
                        match event {
                            Ok(Event::Disconnected { ns }) if ns == owner.connection.namespace() => {
                                return Next::End(Some(connection_closed()));
                            }
                            Ok(event) => observe(
                                &event, owner.connection.namespace(), &owner.source, &mut owner.deliveries,
                            ),
                            Err(_) => return Next::End(Some(connection_closed())),
                        }
                    }
                }
                recv(self.records) -> record => match record {
                    Ok(record) => return Next::Record(record),
                    Err(_) => return Next::End(self.invalid.load(Ordering::Acquire).then(invalid_record)),
                },
            }
        }
    }

    fn owner_deadline(&self, owner: &StdioOwner, lifetime: &Deadline) -> Deadline {
        let mut deadline = lifetime.with_input(&self.closed);
        if let Some(expiry) = owner.expiry() {
            deadline.until = deadline.until.min(expiry);
        }
        deadline
    }
}

enum StdioOwner {
    Broker(Box<Owner>),
    Demo(Box<DemoOwner>),
}

impl StdioOwner {
    fn expiry(&self) -> Option<Instant> {
        match self {
            Self::Broker(owner) => owner.session.as_ref().map(BrokerSession::expiry),
            Self::Demo(owner) => owner.expiry(),
        }
    }

    fn expired(&self) -> Failure {
        let message = match self {
            Self::Broker(_) => "The broker session lock expired.",
            Self::Demo(_) => "The simulated session lock expired.",
        };
        Failure::new(ErrorKind::Failed, message)
    }

    fn stop(&mut self) {
        match self {
            Self::Broker(owner) => owner.stop(),
            Self::Demo(owner) => owner.stop(),
        }
    }

    fn stopped(&self) -> bool {
        match self {
            Self::Broker(owner) => owner.stopped,
            Self::Demo(owner) => owner.stopped,
        }
    }
}

enum Next {
    Record(Vec<u8>),
    End(Option<Failure>),
}

fn connection_closed() -> Failure {
    Failure::new(ErrorKind::Failed, "The owning connection closed.")
}

fn invalid_record() -> Failure {
    Failure::new(
        ErrorKind::InvalidInput,
        "Invalid or incomplete stdio request.",
    )
}

struct RecordGroup {
    command: &'static str,
    id: Option<u32>,
    reply: Reply,
}

struct OutputPipe {
    records: Sender<RecordGroup>,
    written: Receiver<bool>,
}

impl OutputPipe {
    fn start() -> Result<Self, Failure> {
        let (records, pending) = bounded::<RecordGroup>(1);
        let (finished, written) = bounded(1);
        // A client that stops draining stdout must not hold the broker
        // connection beyond cancellation or the local session deadline.
        std::thread::Builder::new()
            .name("sift-cli-output".into())
            .spawn(move || {
                let mut stdout = io::stdout().lock();
                while let Ok(group) = pending.recv() {
                    let success = output::write_reply(
                        &mut stdout,
                        Output::Jsonl,
                        group.command,
                        group.id,
                        &group.reply.items,
                        group.reply.error,
                    )
                    .is_ok();
                    if finished.send(success).is_err() || !success {
                        break;
                    }
                }
            })
            .map_err(|_| output_failed())?;
        Ok(Self { records, written })
    }

    fn write(
        &self,
        command: &'static str,
        id: Option<u32>,
        reply: Reply,
        lifetime: Option<&Deadline>,
    ) -> Result<(), Failure> {
        let at_risk = reply.could_have_written();
        let incomplete = |error| {
            if at_risk {
                Failure::new(
                    ErrorKind::PartialOrUnknown,
                    "Could not write the complete receipt. Reconcile before retrying.",
                )
            } else {
                error
            }
        };
        self.records
            .try_send(RecordGroup { command, id, reply })
            .map_err(|_| incomplete(output_failed()))?;
        let written = if let Some(lifetime) = lifetime {
            lifetime.wait(&self.written).map_err(incomplete)?
        } else {
            self.written
                .recv_timeout(FINAL_OUTPUT_GRACE)
                .map_err(|_| incomplete(output_failed()))?
        };
        if written {
            Ok(())
        } else {
            Err(incomplete(output_failed()))
        }
    }
}

fn output_failed() -> Failure {
    Failure::new(ErrorKind::Failed, "Could not write the complete output.")
}

pub(crate) fn run_stdio(
    binding: LockBinding,
    lifetime: Duration,
    timeout: Duration,
) -> Result<u8, Failure> {
    run(lifetime, timeout, |lifetime, open| {
        Owner::open(binding, open, lifetime.until, None)
            .map(|owner| StdioOwner::Broker(Box::new(owner)))
    })
}

pub(crate) fn run_demo(
    source: MessageSource,
    events: u32,
    lifetime: Duration,
    timeout: Duration,
) -> Result<u8, Failure> {
    run(lifetime, timeout, |lifetime, _| {
        DemoOwner::open(source, events, lifetime.until)
            .map(|owner| StdioOwner::Demo(Box::new(owner)))
    })
}

fn run(
    lifetime: Duration,
    timeout: Duration,
    open_owner: impl FnOnce(&Deadline, &Deadline) -> Result<StdioOwner, Failure>,
) -> Result<u8, Failure> {
    let lifetime = Deadline::new(lifetime)?;
    let input = Input::start()?;
    let open = lifetime.for_request(timeout, &input.closed);
    let owner = open_owner(&lifetime, &open)?;
    let output = OutputPipe::start()?;
    // Failures after the writer owns stdout never take a second stdout lock.
    Ok(drive(owner, &input, &output, &lifetime, timeout).unwrap_or_else(|error| error.kind.exit()))
}

fn drive(
    mut owner: StdioOwner,
    input: &Input,
    output: &OutputPipe,
    lifetime: &Deadline,
    timeout: Duration,
) -> Result<u8, Failure> {
    let (command, mut ready) = match &owner {
        StdioOwner::Broker(owner) => ("session.stdio", json!({"profile_id": owner.profile.id})),
        StdioOwner::Demo(_) => ("demo.stdio", json!({"simulated": true})),
    };
    ready["max_outstanding_deliveries"] = json!(LOCK_LIMIT);
    ready["max_request_bytes"] = json!(MAX_RECORD_BYTES);
    output.write(
        command,
        None,
        Reply {
            items: vec![ready],
            error: None,
        },
        Some(&input.owner_deadline(&owner, lifetime)),
    )?;
    let mut last_id = 0;
    loop {
        match input.next(&mut owner, lifetime) {
            Next::End(error) => {
                owner.stop();
                drop(owner);
                output.write(
                    "session.close",
                    None,
                    Reply {
                        items: Vec::new(),
                        error,
                    },
                    None,
                )?;
                return Ok(error.map_or(0, |error| error.kind.exit()));
            }
            Next::Record(bytes) => {
                let Ok(request) = serde_json::from_slice::<Request>(&bytes) else {
                    output.write(
                        "session.request",
                        None,
                        invalid_record().into(),
                        Some(&input.owner_deadline(&owner, lifetime)),
                    )?;
                    continue;
                };
                if request.schema_version != SCHEMA_VERSION || request.id <= last_id {
                    output.write(
                        request.operation.name(),
                        Some(request.id),
                        invalid_record().into(),
                        Some(&input.owner_deadline(&owner, lifetime)),
                    )?;
                    continue;
                }
                last_id = request.id;
                let command = request.operation.name();
                let mut operation_deadline = input.owner_deadline(&owner, lifetime);
                operation_deadline.until = operation_deadline.until.min(Instant::now() + timeout);
                let reply = match &mut owner {
                    StdioOwner::Broker(owner) => {
                        request.operation.apply(owner, &operation_deadline)
                    }
                    StdioOwner::Demo(owner) => request.operation.apply_demo(owner),
                };
                if reply
                    .error
                    .is_some_and(|error| matches!(error.kind, ErrorKind::Cancelled))
                {
                    owner.stop();
                }
                if owner.stopped() {
                    drop(owner);
                    let code = reply.error.map_or(0, |error| error.kind.exit());
                    output.write(command, Some(last_id), reply, None)?;
                    return Ok(code);
                }
                output.write(
                    command,
                    Some(last_id),
                    reply,
                    Some(&input.owner_deadline(&owner, lifetime)),
                )?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_has_no_route_or_raw_token_override() {
        let valid = json!({
            "schema_version": 1, "request_id": 1, "command": "message.receive",
            "args": {"limit": 1, "approval": {"apply": true}},
        });
        let parsed: Request = serde_json::from_value(valid.clone()).unwrap();
        assert!(matches!(parsed.operation, Operation::Receive(_)));
        let mut foreign = valid;
        foreign["args"]["queue"] = json!("other");
        assert!(serde_json::from_value::<Request>(foreign).is_err());

        let token = json!({
            "schema_version": 1, "request_id": 2, "command": "message.settle",
            "args": {
                "lock_token": "broker-token",
                "disposition": "complete",
                "approval": {"apply": true},
            },
        });
        assert!(serde_json::from_value::<Request>(token).is_err());
    }
}
