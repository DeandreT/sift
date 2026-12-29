use std::collections::HashSet;
use std::time::{Instant, SystemTime};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sift_backend::{
    Command, Disposition, Event, HeldDelivery, LockAction, MessageSubQueue, NamespaceId, RequestId,
    SessionSettlement, SessionSnapshot, SessionState, SessionStateChange, SessionStateTarget,
};
use sift_core::write_confirmation::is_production;
use uuid::Uuid;

use super::handles;
use super::{
    Approval, Delivery, LOCK_LIMIT, Owner, ReceiveSelection, Reply, now, observe, stale_handle,
    unverifiable_lock,
};
use crate::driver::{self, Deadline};
use crate::output::{ErrorKind, Failure};
use crate::records;

pub(super) struct BrokerSession {
    local: Uuid,
    backend: Uuid,
    session_id: String,
    locked_until: time::OffsetDateTime,
    deadline: handles::Deadline,
    seen_tokens: HashSet<String>,
}

pub(super) fn use_session_commands() -> Failure {
    Failure::new(
        ErrorKind::InvalidInput,
        "Use session commands while a broker session is held.",
    )
}

fn expired_session() -> Failure {
    Failure::new(
        ErrorKind::Failed,
        "The broker session no longer has a verified lease.",
    )
}

impl BrokerSession {
    pub(super) fn expiry(&self) -> Instant {
        self.deadline.monotonic
    }

    fn record(&self) -> Value {
        json!({
            "kind": "session_lease",
            "session_id": self.session_id,
            "session_handle": self.local,
            "locked_until": records::timestamp(Some(self.locked_until)),
        })
    }
}

impl Owner {
    pub(super) fn accept_session(
        &mut self,
        requested_session: Option<&str>,
        limit: u32,
        include_payload: bool,
        approval: &Approval,
        deadline: &Deadline,
    ) -> Result<Reply, Failure> {
        self.authorize(approval)?;
        if self.source.sub_queue != MessageSubQueue::Main
            || self.session.is_some()
            || self.deliveries.available(now()) != LOCK_LIMIT as usize
            || !(1..=LOCK_LIMIT).contains(&limit)
            || requested_session.is_some_and(super::invalid_session_id)
        {
            return Err(Failure::new(
                ErrorKind::InvalidInput,
                "Accept a session on the main entity with no held locks and a valid peek limit.",
            ));
        }
        let source = self.source.clone();
        let snapshot = self.session_request(deadline, false, |req, ns| Command::BrowseSession {
            req,
            ns,
            source,
            session_id: requested_session.map(str::to_owned),
            count: limit,
        })?;
        if requested_session.is_some_and(|id| id != snapshot.session_id) {
            self.stop();
            return Err(expired_session());
        }
        let lease_deadline = self.session_deadline(snapshot.locked_until)?;
        let session = BrokerSession {
            local: Uuid::new_v4(),
            backend: snapshot.lease_id,
            session_id: snapshot.session_id,
            locked_until: snapshot.locked_until,
            deadline: lease_deadline,
            seen_tokens: HashSet::new(),
        };
        let mut items = vec![session.record()];
        match records::held(&snapshot.messages, &self.source, limit, include_payload) {
            Ok(rows) => items.extend(rows.into_iter().map(|mut row| {
                row["kind"] = json!("message");
                row
            })),
            Err(error) => {
                self.stop();
                return Err(error);
            }
        }
        self.session = Some(session);
        Ok(Reply { items, error: None })
    }

    pub(super) fn receive_session(
        &mut self,
        handle: Uuid,
        selection: ReceiveSelection,
        include_payload: bool,
        approval: &Approval,
        deadline: &Deadline,
    ) -> Result<Reply, Failure> {
        self.authorize(approval)?;
        let lease_id = self.session_for(handle)?.backend;
        let limit = selection.limit();
        if limit == 0 || limit as usize > self.deliveries.available(now()) {
            return Err(Failure::new(
                ErrorKind::InvalidInput,
                "The receive limit exceeds the available handle capacity.",
            ));
        }
        let source = self.source.clone();
        let (sequence_numbers, management) = match selection {
            ReceiveSelection::Next(_) => (Vec::new(), false),
            ReceiveSelection::Deferred(sequences) => (sequences, true),
        };
        let snapshot =
            self.session_request(deadline, management, |req, ns| Command::ReceiveSession {
                req,
                ns,
                source,
                lease_id,
                count: limit,
                sequence_numbers,
            })?;
        self.verify_session_snapshot(&snapshot, lease_id)?;
        let current = self.session_for(handle)?;
        let tokens: HashSet<_> = snapshot
            .messages
            .iter()
            .filter_map(|row| row.lock_token.clone())
            .collect();
        if tokens.len() > LOCK_LIMIT as usize {
            self.stop();
            return Err(unverifiable_lock());
        }
        let rows: Vec<_> = snapshot
            .messages
            .into_iter()
            .filter(|row| {
                row.lock_token
                    .as_ref()
                    .is_some_and(|token| !current.seen_tokens.contains(token))
            })
            .collect();
        let records = records::held(&rows, &self.source, limit, include_payload);
        let result = records.and_then(|records| {
            records
                .into_iter()
                .zip(rows)
                .map(|(mut record, row)| {
                    let key = Uuid::new_v4();
                    let row_until = row.locked_until.unwrap_or(snapshot.locked_until);
                    let effective = row_until.min(snapshot.locked_until);
                    let delivery = Delivery {
                        review_row: super::held_replay::retain(&row, include_payload),
                        row_deadline: (row_until != snapshot.locked_until)
                            .then(|| {
                                handles::Deadline::new(SystemTime::from(row_until), self.end, now())
                                    .ok_or_else(unverifiable_lock)
                            })
                            .transpose()?,
                        broker: HeldDelivery {
                            sequence_number: row.sequence_number,
                            lock_token: row.lock_token.ok_or_else(unverifiable_lock)?,
                        },
                    };
                    self.deliveries
                        .insert(key, delivery, SystemTime::from(effective), now())
                        .map_err(|_| unverifiable_lock())?;
                    record["handle"] = json!(key);
                    record["locked_until"] = json!(records::timestamp(Some(effective)));
                    Ok(record)
                })
                .collect()
        });
        match result {
            Ok(items) => {
                if let Some(session) = &mut self.session {
                    session.seen_tokens = tokens;
                }
                Ok(Reply { items, error: None })
            }
            Err(error) => {
                self.stop();
                Err(error)
            }
        }
    }

    pub(super) fn renew_session(
        &mut self,
        handle: Uuid,
        approval: &Approval,
        deadline: &Deadline,
    ) -> Result<Reply, Failure> {
        self.authorize(approval)?;
        let current = self.session_for(handle)?;
        let (lease_id, previous) = (current.backend, current.locked_until);
        let source = self.source.clone();
        let snapshot = self.session_request(deadline, false, |req, ns| Command::RenewSession {
            req,
            ns,
            source,
            lease_id,
            lock_token: None,
        })?;
        self.verify_session_snapshot(&snapshot, lease_id)?;
        if snapshot.locked_until <= previous {
            self.stop();
            return Err(expired_session());
        }
        let updated = self.session_deadline(snapshot.locked_until)?;
        let session = self.session.as_mut().ok_or_else(stale_handle)?;
        session.deadline = updated;
        session.locked_until = snapshot.locked_until;
        self.deliveries
            .renew_session(updated, |delivery| delivery.row_deadline);
        let mut receipt = session.record();
        receipt["outcome"] = json!("renewed");
        Ok(Reply {
            items: vec![receipt],
            error: None,
        })
    }

    pub(super) fn settle_session(
        &mut self,
        session_handle: Uuid,
        handle: Uuid,
        action: LockAction,
        approval: &Approval,
        deadline: &Deadline,
    ) -> Result<Reply, Failure> {
        self.authorize(approval)?;
        let lease_id = self.session_for(session_handle)?.backend;
        action
            .validate(&self.source)
            .map_err(|_| Failure::invalid_target())?;
        let LockAction::Settle(disposition) = action else {
            return Err(Failure::invalid_target());
        };
        let delivery = self
            .deliveries
            .take(&handle, now())
            .ok_or_else(stale_handle)?;
        let result = settle(self, &delivery.broker, lease_id, &disposition, deadline);
        let label = match &result {
            Ok(SessionSettlement::Confirmed) => "confirmed",
            Ok(SessionSettlement::Submitted) => "submitted",
            Err(error) if matches!(error.kind, ErrorKind::PartialOrUnknown) => "unknown",
            Err(_) => "not_attempted",
        };
        Ok(Reply {
            items: vec![super::outcome_record(&delivery.broker, handle, label, None)],
            error: result.err(),
        })
    }

    pub(super) fn release_session(
        &mut self,
        handle: Uuid,
        approval: &Approval,
    ) -> Result<Reply, Failure> {
        self.authorize(approval)?;
        self.session_for(handle)?;
        // Disconnect disposes the owning broker link. Do not acknowledge a
        // broker release: the desktop bridge does not report a detach result.
        self.stop();
        Ok(Reply {
            items: vec![json!({"session_handle": handle, "outcome": "released_locally"})],
            error: None,
        })
    }

    fn session_for(&mut self, handle: Uuid) -> Result<&BrokerSession, Failure> {
        if self
            .session
            .as_ref()
            .is_some_and(|lease| !lease.deadline.is_live(now()))
        {
            self.stop();
            return Err(expired_session());
        }
        self.session
            .as_ref()
            .filter(|lease| lease.local == handle)
            .ok_or_else(stale_handle)
    }

    fn session_deadline(
        &mut self,
        locked_until: time::OffsetDateTime,
    ) -> Result<handles::Deadline, Failure> {
        handles::Deadline::new(SystemTime::from(locked_until), self.end, now()).ok_or_else(|| {
            self.stop();
            expired_session()
        })
    }

    fn verify_session_snapshot(
        &mut self,
        snapshot: &SessionSnapshot,
        expected: Uuid,
    ) -> Result<(), Failure> {
        if snapshot.lease_id == expected
            && self
                .session
                .as_ref()
                .is_some_and(|lease| lease.session_id == snapshot.session_id)
        {
            Ok(())
        } else {
            self.stop();
            Err(expired_session())
        }
    }

    pub(super) fn read_session_state(
        &mut self,
        handle: Uuid,
        include_payload: bool,
        deadline: &Deadline,
    ) -> Result<Reply, Failure> {
        let state = self.session_state_request(handle, None, deadline)?;
        let mut item = match state {
            SessionState::Missing => json!({"state": "missing"}),
            SessionState::Unavailable => {
                return Err(Failure::new(
                    ErrorKind::Failed,
                    "The broker session state is unavailable.",
                ));
            }
            SessionState::Present(bytes) => {
                let mut item = json!({"state": "present", "size_bytes": bytes.len()});
                if include_payload {
                    if bytes.len() > records::MAX_BODY_BYTES {
                        return Err(Failure::new(
                            ErrorKind::Failed,
                            "Session state exceeds the payload budget.",
                        ));
                    }
                    item["payload"] = json!({"encoding": "base64", "data": STANDARD.encode(bytes)});
                }
                item
            }
        };
        item["session_handle"] = json!(handle);
        Ok(Reply {
            items: vec![item],
            error: None,
        })
    }

    pub(super) fn write_session_state(
        &mut self,
        handle: Uuid,
        change: SessionStateChange,
        approval: &Approval,
        confirm_session: Option<&str>,
        deadline: &Deadline,
    ) -> Result<Reply, Failure> {
        let production = is_production(self.profile.environment);
        let session = self.session_for(handle)?;
        let mut item = json!({
            "session_handle": handle,
            "session_id": session.session_id,
            "outcome": "preview",
        });
        match &change {
            SessionStateChange::Set(bytes) => {
                item["operation"] = json!("set");
                item["size_bytes"] = json!(bytes.len());
            }
            SessionStateChange::Clear => item["operation"] = json!("clear"),
        }
        if approval.apply {
            if production && confirm_session != Some(session.session_id.as_str()) {
                return Err(Failure::new(
                    ErrorKind::Authorization,
                    "Confirm the exact Production session ID.",
                ));
            }
            self.authorize(approval)?;
            self.session_state_request(handle, Some(change), deadline)?;
            item["outcome"] = json!("confirmed");
        }
        Ok(Reply {
            items: vec![item],
            error: None,
        })
    }

    fn session_state_request(
        &mut self,
        handle: Uuid,
        change: Option<SessionStateChange>,
        deadline: &Deadline,
    ) -> Result<SessionState, Failure> {
        let namespace = self.connection.namespace();
        let lease = self.session_for(handle)?;
        let target = SessionStateTarget {
            ns: namespace,
            lease_id: lease.backend,
            session_id: lease.session_id.clone(),
            source: self.source.clone(),
        };
        let writing = change.is_some();
        // The event wraps backend certainty separately from its redacted error.
        let result = self.connection.exchange_observing(
            deadline,
            |req, _| Command::SessionState {
                req,
                target: target.clone(),
                change,
            },
            |event, request, _| match event {
                Event::SessionState {
                    req,
                    target: actual,
                    result,
                } if req == request && actual == target => Some(Ok(result)),
                _ => None,
            },
            |event| observe(event, namespace, &self.source, &mut self.deliveries),
        );
        match result {
            Ok(Ok(Ok(state))) => Ok(state),
            Ok(Ok(Err(failure))) => {
                if failure.error.session_lock_lost()
                    || (!writing && failure.error.management_status().is_none())
                {
                    self.stop();
                }
                if failure.outcome_unknown {
                    Err(Failure::new(
                        ErrorKind::PartialOrUnknown,
                        "Session state may have changed. Read it again before applying another change.",
                    ))
                } else {
                    Err(driver::broker_failure(&failure.error, false))
                }
            }
            Ok(Err(error)) => Err(driver::broker_failure(&error, false)),
            Err(error) if writing => {
                Err(self.exchange_error(&error, "The session state write result is unknown."))
            }
            Err(error) => {
                self.stop();
                Err(error.failure)
            }
        }
    }

    fn session_request(
        &mut self,
        deadline: &Deadline,
        deferred_lookup: bool,
        command: impl FnOnce(RequestId, NamespaceId) -> Command,
    ) -> Result<SessionSnapshot, Failure> {
        let source = &self.source;
        let namespace = self.connection.namespace();
        let deliveries = &mut self.deliveries;
        let result = self.connection.exchange_observing(
            deadline,
            command,
            |event, request, namespace| match event {
                Event::Session {
                    req,
                    ns,
                    source: actual,
                    result,
                } if req == request && ns == namespace && &actual == source => Some(result),
                _ => None,
            },
            |event| observe(event, namespace, source, deliveries),
        );
        match result {
            Ok(Ok(snapshot)) => Ok(snapshot),
            Ok(Err(error))
                if deferred_lookup
                    && !error.session_lock_lost()
                    && matches!(error.management_status(), Some(400 | 404 | 410)) =>
            {
                Err(Failure::new(
                    if error.management_status() == Some(400) {
                        ErrorKind::Failed
                    } else {
                        ErrorKind::NotFound
                    },
                    "The broker rejected the deferred sequence lookup.",
                ))
            }
            Ok(Err(_)) => {
                self.stop();
                Err(Failure::new(
                    ErrorKind::PartialOrUnknown,
                    "The broker session operation did not return a verifiable result.",
                ))
            }
            Err(error) => {
                Err(self.exchange_error(&error, "The broker session operation result is unknown."))
            }
        }
    }
}

fn settle(
    owner: &mut Owner,
    delivery: &HeldDelivery,
    lease_id: Uuid,
    disposition: &Disposition,
    deadline: &Deadline,
) -> Result<SessionSettlement, Failure> {
    let namespace = owner.connection.namespace();
    let source = &owner.source;
    let deliveries = &mut owner.deliveries;
    let expected_token = &delivery.lock_token;
    let result = owner.connection.exchange_observing(
        deadline,
        |req, ns| Command::SettleSessionMessage {
            req,
            ns,
            source: source.clone(),
            lease_id,
            lock_token: expected_token.clone(),
            disposition: disposition.clone(),
        },
        |event, request, namespace| match event {
            Event::SessionSettled {
                req,
                ns,
                source: actual,
                lease_id: actual_id,
                lock_token,
                disposition: actual_action,
                result,
            } if req == request
                && ns == namespace
                && &actual == source
                && actual_id == lease_id
                && lock_token == *expected_token
                && &actual_action == disposition =>
            {
                Some(result)
            }
            _ => None,
        },
        |event| observe(event, namespace, source, deliveries),
    );
    match result {
        Ok(Ok(effect)) => Ok(effect),
        Ok(Err(_)) => {
            owner.stop();
            Err(Failure::new(
                ErrorKind::PartialOrUnknown,
                "The broker session settlement result is unknown.",
            ))
        }
        Err(error) => {
            Err(owner.exchange_error(&error, "The broker session settlement result is unknown."))
        }
    }
}
