use std::time::{Instant, SystemTime};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sift_backend::{
    EntityInfo, EntityPath, HeldDelivery, LockAction, LockOutcome, MessageSource, MessageSubQueue,
    ReceiveMode, ReplayMode, ReplayPatch, SessionSnapshot, SessionState, SessionStateChange, demo,
};
use sift_core::message::SiftMessage;
use sift_mgmt::rule_preview::MatchBudget;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    Approval, DeliveryRow, LOCK_LIMIT, ReceiveSelection, Reply,
    handles::{Deadline, Handles},
    now, outcome_record, stale_handle,
};
use crate::args::{MAX_PEEK, Read};
use crate::output::{ErrorKind, Failure};
use crate::records;

struct Lease {
    snapshot: SessionSnapshot,
    deadline: Deadline,
}

pub(super) struct DemoOwner {
    pub(super) source: MessageSource,
    pub(super) stopped: bool,
    pub(super) review: Option<super::held_replay::Review>,
    pub(super) seed: demo::Seed,
    states: demo::SessionStates,
    deliveries: Handles<Uuid, HeldDelivery>,
    lease: Option<Lease>,
    end: Instant,
    next_sequence: i64,
    replayed: usize,
}

impl DemoOwner {
    pub(super) fn open(source: MessageSource, events: u32, end: Instant) -> Result<Self, Failure> {
        let seed = crate::demo::seed(events);
        crate::demo::entity(&seed, &source.entity)?;
        Ok(Self {
            source,
            review: None,
            seed,
            states: demo::seed_session_states(),
            deliveries: Handles::new(LOCK_LIMIT as usize, end),
            lease: None,
            end,
            next_sequence: demo::FIRST_EVENT_SEQUENCE + i64::from(events),
            replayed: 0,
            stopped: false,
        })
    }

    pub(super) fn stop(&mut self) {
        self.deliveries.close();
        self.lease = None;
        self.stopped = true;
    }

    pub(super) fn expiry(&self) -> Option<Instant> {
        self.lease.as_ref().map(|lease| lease.deadline.monotonic)
    }

    pub(super) fn peek(
        &self,
        source: MessageSource,
        from_sequence: Option<i64>,
        limit: u32,
        include_payload: bool,
    ) -> Result<Vec<Value>, Failure> {
        if !(1..=MAX_PEEK).contains(&limit) {
            return Err(Failure::invalid_target());
        }
        crate::demo::read(
            &self.seed,
            Read::Peek {
                source,
                from_sequence,
                limit,
                include_payload,
            },
        )
    }

    fn uses_session(&self) -> Result<bool, Failure> {
        Ok(self.source.sub_queue == MessageSubQueue::Main
            && match crate::demo::entity(&self.seed, &self.source.entity)? {
                EntityInfo::Queue(queue) => queue.properties.requires_session,
                EntityInfo::Subscription(subscription) => subscription.properties.requires_session,
                _ => false,
            })
    }

    pub(super) fn receive(
        &mut self,
        session: Option<Uuid>,
        selection: ReceiveSelection,
        include_payload: bool,
        approval: &Approval,
    ) -> Result<Vec<DeliveryRow>, Failure> {
        approval.authorize(&self.source, None)?;
        let limit = selection.limit();
        if limit == 0 || limit as usize > self.deliveries.available(now()) {
            return Err(Failure::new(
                ErrorKind::InvalidInput,
                "The receive limit exceeds the available handle capacity.",
            ));
        }
        let rows = if let Some(handle) = session {
            self.check_lease(handle)?;
            let lease = self.lease.as_mut().ok_or_else(stale_handle)?;
            let sequences = match &selection {
                ReceiveSelection::Next(_) => &[][..],
                ReceiveSelection::Deferred(sequences) => sequences.as_slice(),
            };
            demo::receive_session(
                &self.seed.messages,
                &self.source,
                &mut lease.snapshot,
                limit,
                sequences,
            )
        } else {
            if self.uses_session()? {
                return Err(use_session_commands());
            }
            let rows = self.seed.messages.entry(self.source.clone()).or_default();
            let at = OffsetDateTime::now_utc();
            match selection {
                ReceiveSelection::Next(_) => demo::receive(rows, ReceiveMode::PeekLock, limit, at),
                ReceiveSelection::Deferred(sequences) => {
                    demo::receive_deferred(rows, &sequences, at)
                }
            }
        };
        let result = self.retain_deliveries(rows, limit, include_payload);
        if result.is_err() {
            self.stop();
        }
        result
    }

    fn retain_deliveries(
        &mut self,
        rows: Vec<SiftMessage>,
        limit: u32,
        include_payload: bool,
    ) -> Result<Vec<DeliveryRow>, Failure> {
        records::held(&rows, &self.source, limit, include_payload)?
            .into_iter()
            .zip(rows)
            .map(|(mut record, row)| {
                let (Some(lock_token), Some(until)) = (row.lock_token, row.locked_until) else {
                    return Err(super::unverifiable_lock());
                };
                let id = Uuid::new_v4();
                let delivery = HeldDelivery {
                    sequence_number: row.sequence_number,
                    lock_token,
                };
                self.deliveries
                    .insert(id, delivery, SystemTime::from(until), now())
                    .map_err(|_| super::unverifiable_lock())?;
                record["locked_until"] = json!(records::timestamp(Some(until)));
                record["simulated"] = json!(true);
                Ok(DeliveryRow { id, record })
            })
            .collect()
    }

    pub(super) fn select(&mut self, ids: &[Uuid]) -> Result<Vec<HeldDelivery>, Failure> {
        super::validate_handle_list(ids)?;
        let at = now();
        ids.iter()
            .map(|id| {
                self.deliveries
                    .get(id, at)
                    .cloned()
                    .ok_or_else(stale_handle)
            })
            .collect()
    }

    pub(super) fn act(
        &mut self,
        ids: &[Uuid],
        action: LockAction,
        approval: &Approval,
    ) -> Result<Reply, Failure> {
        approval.authorize(&self.source, None)?;
        if self.uses_session()? {
            return Err(use_session_commands());
        }
        action
            .validate(&self.source)
            .map_err(|_| Failure::invalid_target())?;
        let selected = self.select(ids)?;
        let report = demo::act_on_locks(
            &mut self.seed.messages,
            &self.source,
            selected,
            action,
            OffsetDateTime::now_utc(),
        );
        let mut succeeded = 0;
        let items = ids
            .iter()
            .zip(report.entries)
            .map(|(id, entry)| {
                let (label, until) = match entry.outcome {
                    LockOutcome::Renewed(until)
                        if self.deliveries.renewed(id, SystemTime::from(until), now()) =>
                    {
                        succeeded += 1;
                        ("renewed", Some(until))
                    }
                    LockOutcome::Settled => {
                        let _ = self.deliveries.take(id, now());
                        succeeded += 1;
                        ("simulated", None)
                    }
                    LockOutcome::Renewed(_) | LockOutcome::Expired(_) => ("expired", None),
                    _ => ("not_attempted", None),
                };
                simulated(outcome_record(&entry.delivery, *id, label, until))
            })
            .collect();
        Ok(Reply {
            items,
            error: incomplete(succeeded, ids.len()),
        })
    }

    pub(super) fn replay(
        &mut self,
        ids: &[Uuid],
        target: &EntityPath,
        mode: ReplayMode,
        patch: &ReplayPatch,
        approval: &Approval,
    ) -> Result<Reply, Failure> {
        crate::demo::entity(&self.seed, target)?;
        let selected = self.select(ids)?;
        if !approval.apply {
            return Ok(vec![simulated(json!({
                "effect": "preview",
                "source": records::address(&self.source.entity),
                "source_sub_queue": "dead-letter",
                "destination": records::address(target),
                "mode": match mode { ReplayMode::Copy => "copy", ReplayMode::Move => "move" },
                "limit": selected.len(),
                "property_override_count": patch.application_properties.len(),
            }))]
            .into());
        }
        if self.replayed + selected.len() > MAX_PEEK as usize {
            return Err(Failure::new(
                ErrorKind::InvalidInput,
                "The demo replay budget is exhausted.",
            ));
        }
        let mut succeeded = 0;
        let mut items = Vec::with_capacity(selected.len());
        let mut budget = MatchBudget::new(demo::TOPIC_FILTER_WORK);
        let mut warning = None;
        let at = OffsetDateTime::now_utc();
        for (delivery, id) in selected.iter().zip(ids) {
            let originals = self.seed.messages.entry(self.source.clone()).or_default();
            let result = demo::replay_delivery(
                originals,
                delivery,
                mode,
                Some(patch),
                self.next_sequence,
                at,
                |message| match target {
                    EntityPath::Topic(topic) => demo::topic_deliveries(
                        topic,
                        &[message],
                        self.seed
                            .subscriptions
                            .get(topic)
                            .map_or(&[][..], Vec::as_slice),
                        |name| {
                            self.seed
                                .rules
                                .get(&(topic.clone(), name.to_owned()))
                                .map(Vec::as_slice)
                        },
                        &mut warning,
                        &mut budget,
                    )
                    .map_err(|error| error.to_string()),
                    _ => Ok(vec![(target.clone(), vec![message])]),
                },
            );
            let mut item = simulated(json!({
                "sequence_number": delivery.sequence_number.to_string(),
                "effect": "not_sent",
                "source_effect": "untouched",
                "destination_id": null,
            }));
            if let Ok((destination_id, deliveries)) = result {
                item["destination_id"] = json!(destination_id);
                item["effect"] = json!("simulated");
                if mode == ReplayMode::Move {
                    item["source_effect"] = json!("simulated");
                    let _ = self.deliveries.take(id, now());
                }
                self.next_sequence += 1;
                self.replayed += 1;
                succeeded += 1;
                for (entity, messages) in deliveries {
                    self.seed
                        .messages
                        .entry(MessageSource::main(entity))
                        .or_default()
                        .extend(messages);
                }
            }
            items.push(item);
        }
        Ok(Reply {
            items,
            error: incomplete(succeeded, ids.len()),
        })
    }

    pub(super) fn accept(
        &mut self,
        session_id: Option<String>,
        limit: u32,
        include_payload: bool,
        approval: &Approval,
    ) -> Result<Reply, Failure> {
        approval.authorize(&self.source, None)?;
        if self.lease.is_some()
            || !self.uses_session()?
            || !(1..=LOCK_LIMIT).contains(&limit)
            || session_id.as_deref().is_some_and(super::invalid_session_id)
        {
            return Err(Failure::invalid_target());
        }
        let snapshot = demo::browse_session(
            &self.seed.messages,
            &self.states,
            &self.source,
            session_id,
            limit,
            OffsetDateTime::now_utc(),
        );
        let deadline = Deadline::new(SystemTime::from(snapshot.locked_until), self.end, now())
            .ok_or_else(Failure::timeout)?;
        let mut items = vec![lease_record(&snapshot)];
        items.extend(
            records::held(&snapshot.messages, &self.source, limit, include_payload)?
                .into_iter()
                .map(|mut row| {
                    row["kind"] = json!("message");
                    simulated(row)
                }),
        );
        self.lease = Some(Lease { snapshot, deadline });
        Ok(items.into())
    }

    fn check_lease(&mut self, handle: Uuid) -> Result<(), Failure> {
        let Some(lease) = &self.lease else {
            return Err(stale_handle());
        };
        if !lease.deadline.is_live(now()) {
            self.stop();
            return Err(Failure::new(
                ErrorKind::Failed,
                "The simulated session lock expired.",
            ));
        }
        if lease.snapshot.lease_id != handle {
            return Err(stale_handle());
        }
        Ok(())
    }

    pub(super) fn renew_session(
        &mut self,
        handle: Uuid,
        approval: &Approval,
    ) -> Result<Reply, Failure> {
        approval.authorize(&self.source, None)?;
        self.check_lease(handle)?;
        let lease = self.lease.as_mut().ok_or_else(stale_handle)?;
        demo::renew_session(&mut lease.snapshot, OffsetDateTime::now_utc());
        let deadline = Deadline::new(
            SystemTime::from(lease.snapshot.locked_until),
            self.end,
            now(),
        )
        .ok_or_else(Failure::timeout)?;
        lease.deadline = deadline;
        self.deliveries.renew_session(deadline, |_| None);
        Ok(vec![lease_record(&lease.snapshot)].into())
    }

    pub(super) fn settle_session(
        &mut self,
        handle: Uuid,
        delivery_handle: Uuid,
        action: LockAction,
        approval: &Approval,
    ) -> Result<Reply, Failure> {
        approval.authorize(&self.source, None)?;
        self.check_lease(handle)?;
        action
            .validate(&self.source)
            .map_err(|_| Failure::invalid_target())?;
        let LockAction::Settle(disposition) = action else {
            return Err(Failure::invalid_target());
        };
        let delivery = self
            .deliveries
            .take(&delivery_handle, now())
            .ok_or_else(stale_handle)?;
        let lease = self.lease.as_mut().ok_or_else(stale_handle)?;
        demo::settle_session(
            &mut self.seed.messages,
            &self.source,
            &mut lease.snapshot,
            &delivery.lock_token,
            &disposition,
        )
        .ok_or_else(stale_handle)?;
        Ok(vec![simulated(outcome_record(
            &delivery,
            delivery_handle,
            "simulated",
            None,
        ))]
        .into())
    }

    pub(super) fn release(&mut self, handle: Uuid, approval: &Approval) -> Result<Reply, Failure> {
        approval.authorize(&self.source, None)?;
        self.check_lease(handle)?;
        self.stop();
        Ok(vec![simulated(
            json!({"session_handle": handle, "outcome": "released_locally"}),
        )]
        .into())
    }

    pub(super) fn read_state(
        &mut self,
        handle: Uuid,
        include_payload: bool,
    ) -> Result<Reply, Failure> {
        self.check_lease(handle)?;
        let lease = self.lease.as_ref().ok_or_else(stale_handle)?;
        let state = demo::session_state(
            &mut self.states,
            &self.source,
            &lease.snapshot.session_id,
            None,
        );
        let mut item = simulated(json!({"session_handle": handle, "state": "missing"}));
        if let SessionState::Present(bytes) = state {
            item["state"] = json!("present");
            item["size_bytes"] = json!(bytes.len());
            if include_payload {
                item["payload"] = json!({"encoding": "base64", "data": STANDARD.encode(bytes)});
            }
        }
        Ok(vec![item].into())
    }

    pub(super) fn write_state(
        &mut self,
        handle: Uuid,
        change: &SessionStateChange,
        approval: &Approval,
    ) -> Result<Reply, Failure> {
        self.check_lease(handle)?;
        let lease = self.lease.as_ref().ok_or_else(stale_handle)?;
        let mut item = simulated(json!({
            "session_handle": handle, "session_id": lease.snapshot.session_id, "outcome": "preview",
        }));
        match change {
            SessionStateChange::Set(bytes) => {
                item["operation"] = json!("set");
                item["size_bytes"] = json!(bytes.len());
            }
            SessionStateChange::Clear => item["operation"] = json!("clear"),
        }
        if approval.apply {
            approval.authorize(&self.source, None)?;
            demo::session_state(
                &mut self.states,
                &self.source,
                &lease.snapshot.session_id,
                Some(change),
            );
            item["outcome"] = json!("simulated");
        }
        Ok(vec![item].into())
    }
}

fn simulated(mut item: Value) -> Value {
    item["simulated"] = json!(true);
    item
}

fn lease_record(snapshot: &SessionSnapshot) -> Value {
    simulated(json!({
        "kind": "session_lease", "session_id": snapshot.session_id, "session_handle": snapshot.lease_id,
        "locked_until": records::timestamp(Some(snapshot.locked_until)),
    }))
}

fn use_session_commands() -> Failure {
    Failure::new(
        ErrorKind::InvalidInput,
        "Use session commands for this simulated main source.",
    )
}

fn incomplete(succeeded: usize, total: usize) -> Option<Failure> {
    if succeeded == total {
        None
    } else if succeeded == 0 {
        Some(Failure::new(
            ErrorKind::Failed,
            "No simulated actions succeeded.",
        ))
    } else {
        Some(Failure::new(
            ErrorKind::PartialOrUnknown,
            "Some simulated actions did not succeed.",
        ))
    }
}
