mod broker_session;
mod demo;
mod handles;
mod held_replay;
mod lines;
mod stdio;

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime};

use clap::{Args, ValueEnum};
use serde::Deserialize;
use serde_json::{Value, json};
use sift_backend::{
    BackendError, Command, Disposition, Event, HeldDelivery, LockAction, LockEntry, LockOutcome,
    LockReport, MessageSource, ReceiveMode,
};
use sift_core::config::{AppConfig, NamespaceProfile, ProfileEnvironment};
use sift_core::write_confirmation::{ApplyError, WriteEndpoint, authorize_apply};
use uuid::Uuid;

use self::handles::{Handles, Now};
use crate::args::LockBinding;
use crate::driver::{self, Connection, Deadline, ExchangeFailure};
use crate::output::{ErrorKind, Failure, Outcome as Reply};
use crate::records;

pub(crate) use stdio::run_stdio;
pub(crate) const LOCK_LIMIT: u32 = 32;

enum ReceiveSelection {
    Next(u32),
    Deferred(Vec<i64>),
}

impl ReceiveSelection {
    fn limit(&self) -> u32 {
        match self {
            Self::Next(limit) => *limit,
            Self::Deferred(sequences) => u32::try_from(sequences.len()).unwrap_or(u32::MAX),
        }
    }

    fn deferred(values: &[String]) -> Result<Self, Failure> {
        let error = || {
            Failure::new(
                ErrorKind::InvalidInput,
                "Provide up to 32 distinct deferred sequence numbers as decimal strings.",
            )
        };
        if values.is_empty() || values.len() > LOCK_LIMIT as usize {
            return Err(error());
        }
        let sequences = values
            .iter()
            .map(|value| value.parse::<i64>().map_err(|_| error()))
            .collect::<Result<Vec<_>, _>>()?;
        if sequences.iter().collect::<HashSet<_>>().len() != sequences.len() {
            return Err(error());
        }
        Ok(Self::Deferred(sequences))
    }
}

#[derive(Debug, Default, Args, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Approval {
    #[arg(long)]
    #[serde(default)]
    apply: bool,
    #[arg(long)]
    confirm_source: Option<String>,
}

impl Approval {
    fn authorize(
        &self,
        source: &MessageSource,
        environment: Option<ProfileEnvironment>,
    ) -> Result<(), Failure> {
        authorize_apply(
            self.apply,
            Some(WriteEndpoint {
                actual_name: source.entity.name(),
                environment,
                typed_name: self.confirm_source.as_deref(),
            }),
            None,
        )
        .map_err(approval_failure)
    }
}

fn approval_failure(error: ApplyError) -> Failure {
    match error {
        ApplyError::ConfirmSource => Failure::new(
            ErrorKind::Authorization,
            "Confirm the resolved Production source for this operation.",
        ),
        ApplyError::ApplyRequired => Failure::new(
            ErrorKind::InvalidInput,
            "This operation requires explicit apply.",
        ),
        _ => Failure::invalid_target(),
    }
}

#[derive(Clone, Copy, Debug, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Settlement {
    Complete,
    Abandon,
    Defer,
    DeadLetter,
}

impl Settlement {
    pub fn action(
        self,
        reason: Option<String>,
        description: Option<String>,
    ) -> Result<LockAction, Failure> {
        if !matches!(self, Self::DeadLetter) && (reason.is_some() || description.is_some()) {
            return Err(Failure::new(
                ErrorKind::InvalidInput,
                "Reason and description apply only to dead-letter settlement.",
            ));
        }
        Ok(LockAction::Settle(match self {
            Self::Complete => Disposition::Complete,
            Self::Abandon => Disposition::Abandon,
            Self::Defer => Disposition::Defer,
            Self::DeadLetter => Disposition::DeadLetter {
                reason,
                description,
            },
        }))
    }
}

struct DeliveryRow {
    id: Uuid,
    record: Value,
}

struct Delivery {
    review_row: Option<sift_core::message::SiftMessage>,
    broker: HeldDelivery,
    row_deadline: Option<handles::Deadline>,
}

struct Owner {
    connection: Connection,
    profile: NamespaceProfile,
    config: AppConfig,
    source: MessageSource,
    review: Option<held_replay::Review>,
    deliveries: Handles<Uuid, Delivery>,
    session: Option<broker_session::BrokerSession>,
    end: Instant,
    stopped: bool,
}

impl Owner {
    fn open(
        binding: LockBinding,
        deadline: &Deadline,
        end: Instant,
        approval: Option<&Approval>,
    ) -> Result<Self, Failure> {
        let (profile, secret, config, scope) =
            driver::load_lock_profile(binding.profile, None, deadline)?;
        driver::check_write_targets(scope.as_ref(), &[&binding.source.entity])?;
        if let Some(approval) = approval {
            approval.authorize(&binding.source, profile.environment)?;
        }
        let connection =
            Connection::open_lock_owner(profile.clone(), secret, config.retry, deadline)?;
        Ok(Self {
            connection,
            profile,
            config,
            source: binding.source,
            review: None,
            deliveries: Handles::new(LOCK_LIMIT as usize, end),
            session: None,
            end,
            stopped: false,
        })
    }

    fn stop(&mut self) {
        self.deliveries.close();
        self.session = None;
        self.stopped = true;
    }

    fn authorize(&self, approval: &Approval) -> Result<(), Failure> {
        self.ensure_active()?;
        approval.authorize(&self.source, self.profile.environment)
    }

    fn ensure_active(&self) -> Result<(), Failure> {
        if self.stopped || self.connection.namespace() != self.profile.id {
            return Err(Failure::new(
                ErrorKind::Failed,
                "The owning connection is no longer active.",
            ));
        }
        Ok(())
    }

    fn receive(
        &mut self,
        selection: ReceiveSelection,
        include_payload: bool,
        approval: &Approval,
        deadline: &Deadline,
    ) -> Result<Vec<DeliveryRow>, Failure> {
        self.authorize(approval)?;
        if self.session.is_some() {
            return Err(broker_session::use_session_commands());
        }
        let limit = selection.limit();
        if limit == 0 || limit as usize > self.deliveries.available(now()) {
            return Err(Failure::new(
                ErrorKind::InvalidInput,
                "The receive limit exceeds the available handle capacity.",
            ));
        }
        let source = &self.source;
        let namespace = self.connection.namespace();
        let deliveries = &mut self.deliveries;
        let result = self.connection.exchange_observing(
            deadline,
            |req, ns| match selection {
                ReceiveSelection::Next(count) => Command::ReceiveMessages {
                    req,
                    ns,
                    source: source.clone(),
                    mode: ReceiveMode::PeekLock,
                    count,
                },
                ReceiveSelection::Deferred(sequence_numbers) => Command::ReceiveDeferred {
                    req,
                    ns,
                    source: source.clone(),
                    sequence_numbers,
                },
            },
            |event, request, namespace| match event {
                Event::Messages {
                    req,
                    ns,
                    source: actual,
                    received: true,
                    from_seq: None,
                    result,
                    ..
                } if req == request && ns == namespace && &actual == source => Some(result),
                _ => None,
            },
            |event| observe(event, namespace, source, deliveries),
        );
        let rows = match result {
            Ok(result) => result.map_err(|error| driver::broker_failure(&error, false))?,
            Err(error) => return Err(self.exchange_error(&error, "The receive result is unknown.")),
        };
        // Prepare the entire page before publishing any handle. If a broker
        // omits an identity or deadline, close instead of guessing at a lock.
        let records = records::held(&rows, &self.source, limit, include_payload);
        let items = records.and_then(|records| {
            rows.into_iter()
                .zip(records)
                .map(|(row, record)| {
                    let id = Uuid::new_v4();
                    let review_row = held_replay::retain(&row, include_payload);
                    let (Some(lock_token), Some(until)) = (row.lock_token, row.locked_until) else {
                        return Err(unverifiable_lock());
                    };
                    let held = Delivery {
                        review_row,
                        row_deadline: None,
                        broker: HeldDelivery {
                            sequence_number: row.sequence_number,
                            lock_token,
                        },
                    };
                    let until_record = records::timestamp(Some(until));
                    self.deliveries
                        .insert(id, held, SystemTime::from(until), now())
                        .map_err(|_| unverifiable_lock())?;
                    let mut record = record;
                    record["locked_until"] = json!(until_record);
                    Ok(DeliveryRow { id, record })
                })
                .collect()
        });
        if items.is_err() {
            self.stop();
        }
        items
    }

    fn act(
        &mut self,
        ids: &[Uuid],
        action: &LockAction,
        approval: &Approval,
        deadline: &Deadline,
    ) -> Reply {
        match self.apply(ids, action, approval, deadline) {
            Ok(reply) => reply,
            Err(error) => error.into(),
        }
    }

    fn apply(
        &mut self,
        ids: &[Uuid],
        action: &LockAction,
        approval: &Approval,
        deadline: &Deadline,
    ) -> Result<Reply, Failure> {
        self.authorize(approval)?;
        if self.session.is_some() {
            return Err(broker_session::use_session_commands());
        }
        action.validate(&self.source).map_err(|_| {
            Failure::new(
                ErrorKind::InvalidInput,
                "Invalid settlement for this source.",
            )
        })?;
        let started_at = now();
        let selected = self.select(ids, started_at)?;
        if matches!(action, LockAction::Settle(_)) {
            // Consume all selected handles before handing off a mutation.
            for id in ids {
                let _ = self.deliveries.take(id, started_at);
            }
        }
        // Keep the original batch deadline. Collect each receipt before allowing
        // the next delivery to reach the backend, so a timeout has a known tail.
        let mut entries = Vec::with_capacity(selected.len());
        for (index, delivery) in selected.iter().enumerate() {
            match self.act_one(delivery, action, deadline) {
                Ok(Ok(report)) => entries.extend(report.entries),
                Ok(Err(error)) => return Err(driver::broker_failure(&error, false)),
                Err(error) => {
                    let mut reply = self.apply_report(&ids[..index], &selected[..index], entries);
                    let pending = selected[index..].iter().zip(&ids[index..]);
                    for (offset, (remaining, id)) in pending.enumerate() {
                        let label = if offset == 0 && error.queued {
                            "unknown"
                        } else {
                            "not_attempted"
                        };
                        reply
                            .items
                            .push(outcome_record(remaining, *id, label, None));
                    }
                    let partial = reply.could_have_written();
                    self.stop();
                    reply.error = Some(if partial {
                        Failure::new(
                            ErrorKind::PartialOrUnknown,
                            "The lock operation was interrupted. Reconcile the reported outcomes.",
                        )
                    } else {
                        error.failure.clone()
                    });
                    return Ok(reply);
                }
            }
        }
        Ok(self.apply_report(ids, &selected, entries))
    }

    fn act_one(
        &mut self,
        delivery: &HeldDelivery,
        action: &LockAction,
        deadline: &Deadline,
    ) -> Result<Result<LockReport, BackendError>, ExchangeFailure> {
        let source = &self.source;
        let namespace = self.connection.namespace();
        let deliveries = &mut self.deliveries;
        self.connection.exchange_observing(
            deadline,
            |req, ns| Command::ActOnLocks {
                req,
                ns,
                source: source.clone(),
                selected: vec![delivery.clone()],
                action: action.clone(),
            },
            |event, request, namespace| match event {
                Event::LocksFinished {
                    req,
                    ns,
                    source: actual,
                    report,
                } if req == request
                    && ns == namespace
                    && &actual == source
                    && &report.action == action =>
                {
                    Some(Ok(report))
                }
                _ => None,
            },
            |event| observe(event, namespace, source, deliveries),
        )
    }

    fn apply_report(
        &mut self,
        ids: &[Uuid],
        selected: &[HeldDelivery],
        entries: Vec<LockEntry>,
    ) -> Reply {
        let mut outcomes: HashMap<_, _> = entries
            .into_iter()
            .map(|entry| (entry.delivery, entry.outcome))
            .collect();
        let mut reply = Reply::default();
        let mut accepted = 0;
        let mut unknown = false;
        for (delivery, id) in selected.iter().zip(ids) {
            let outcome = outcomes.remove(delivery);
            let (label, until) = match outcome {
                Some(LockOutcome::Renewed(until)) => {
                    if self.deliveries.renewed(id, SystemTime::from(until), now()) {
                        accepted += 1;
                        ("renewed", Some(until))
                    } else {
                        ("expired", None)
                    }
                }
                Some(LockOutcome::Submitted) => {
                    accepted += 1;
                    ("submitted", None)
                }
                Some(LockOutcome::Settled) => {
                    accepted += 1;
                    ("confirmed", None)
                }
                Some(LockOutcome::Expired(_)) => ("expired", None),
                Some(LockOutcome::Unavailable(_)) => ("unavailable", None),
                Some(LockOutcome::NotAttempted(_)) => ("not_attempted", None),
                Some(LockOutcome::ReceiverLost(_) | LockOutcome::Uncertain(_)) | None => {
                    unknown = true;
                    ("unknown", None)
                }
            };
            if matches!(label, "expired" | "unavailable" | "unknown") {
                let _ = self.deliveries.take(id, now());
            }
            reply
                .items
                .push(outcome_record(delivery, *id, label, until));
        }
        if unknown {
            // The SDK can leave a failed link cached. End this connection
            // rather than offer other handles on a receiver we cannot verify.
            self.stop();
        }
        if unknown || (accepted > 0 && accepted < ids.len()) {
            reply.error = Some(Failure::new(
                ErrorKind::PartialOrUnknown,
                "Some lock outcomes are unknown or did not succeed.",
            ));
        } else if accepted == 0 {
            reply.error = Some(Failure::new(ErrorKind::Failed, "No lock action succeeded."));
        }
        reply
    }

    fn select(&mut self, ids: &[Uuid], at: Now) -> Result<Vec<HeldDelivery>, Failure> {
        validate_handle_list(ids)?;
        ids.iter()
            .map(|id| {
                self.deliveries
                    .get(id, at)
                    .map(|held| held.broker.clone())
                    .ok_or_else(stale_handle)
            })
            .collect()
    }

    fn exchange_error(&mut self, error: &ExchangeFailure, message: &'static str) -> Failure {
        self.stop();
        if error.queued {
            Failure::new(ErrorKind::PartialOrUnknown, message)
        } else {
            error.failure.clone()
        }
    }
}

fn invalid_session_id(id: &str) -> bool {
    id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control)
}

fn validate_handle_list(ids: &[Uuid]) -> Result<(), Failure> {
    if ids.is_empty()
        || ids.len() > LOCK_LIMIT as usize
        || ids.iter().collect::<HashSet<_>>().len() != ids.len()
    {
        return Err(Failure::new(
            ErrorKind::InvalidInput,
            "Provide a bounded, nonempty list of distinct live handles.",
        ));
    }
    Ok(())
}

fn observe(
    event: &Event,
    namespace: sift_backend::NamespaceId,
    source: &MessageSource,
    deliveries: &mut Handles<Uuid, Delivery>,
) {
    match event {
        Event::LocksInvalidated {
            ns, source: actual, ..
        } if *ns == namespace && actual == source => {
            deliveries.invalidate(|_| true);
        }
        Event::Disconnected { ns } if *ns == namespace => deliveries.close(),
        _ => {}
    }
}

fn now() -> Now {
    Now {
        monotonic: Instant::now(),
        wall: SystemTime::now(),
    }
}

fn stale_handle() -> Failure {
    Failure::new(
        ErrorKind::InvalidInput,
        "A handle is stale or belongs to another connection.",
    )
}

fn unverifiable_lock() -> Failure {
    Failure::new(
        ErrorKind::Failed,
        "Could not retain a delivery with a verified lock deadline.",
    )
}

fn outcome_record(
    delivery: &HeldDelivery,
    id: Uuid,
    outcome: &str,
    renewed_until: Option<time::OffsetDateTime>,
) -> Value {
    json!({
        "handle": id,
        "sequence_number": delivery.sequence_number.to_string(),
        "outcome": outcome,
        "locked_until": records::timestamp(renewed_until),
    })
}

pub(crate) fn receive_and_settle(
    binding: LockBinding,
    limit: u32,
    action: &LockAction,
    approval: &Approval,
    include_payload: bool,
    timeout: Duration,
) -> Reply {
    let run = || -> Result<Reply, Failure> {
        approval.authorize(&binding.source, None)?;
        action.validate(&binding.source).map_err(|_| {
            Failure::new(
                ErrorKind::InvalidInput,
                "Invalid settlement for this source.",
            )
        })?;
        let deadline = Deadline::new(timeout)?;
        let mut owner = Owner::open(binding, &deadline, deadline.until, Some(approval))?;
        let received = owner.receive(
            ReceiveSelection::Next(limit),
            include_payload,
            approval,
            &deadline,
        )?;
        if received.is_empty() {
            return Ok(Reply::default());
        }
        let ids: Vec<_> = received.iter().map(|delivery| delivery.id).collect();
        let mut reply = owner.act(&ids, action, approval, &deadline);
        let items = std::mem::take(&mut reply.items);
        reply.items = received
            .into_iter()
            .enumerate()
            .map(|(index, delivery)| {
                let mut record = delivery.record;
                record["outcome"] = items
                    .get(index)
                    .map_or_else(|| json!("not_attempted"), |item| item["outcome"].clone());
                record
            })
            .collect();
        Ok(reply)
    };
    run().unwrap_or_else(Into::into)
}
