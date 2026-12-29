//! In-memory delivery and session transitions shared by the two demos.

use std::collections::HashMap;
use std::time::Duration;

use sift_core::message::{MessageState, SiftMessage, is_dead_letter_property};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{
    Disposition, EntityPath, HeldDelivery, LockAction, LockEntry, LockOutcome, LockReport,
    MessageSource, ReceiveMode, ReplayMode, ReplayPatch, SessionSnapshot, SessionState,
    SessionStateChange,
};

pub type Messages = HashMap<MessageSource, Vec<SiftMessage>>;
pub type SessionStates = HashMap<(MessageSource, String), SessionState>;
pub type Deliveries = Vec<(EntityPath, Vec<SiftMessage>)>;

fn lock_until(now: OffsetDateTime) -> OffsetDateTime {
    now + time::Duration::minutes(1)
}

#[must_use]
pub fn has_live_lock(row: &SiftMessage, now: OffsetDateTime) -> bool {
    row.lock_token.is_some() && row.locked_until.is_some_and(|until| until > now)
}

pub fn lock_message(row: &mut SiftMessage, now: OffsetDateTime) {
    row.lock_token = Some(format!("demo-lock-{}", Uuid::new_v4()));
    row.locked_until = Some(lock_until(now));
}

pub fn clear_lock(row: &mut SiftMessage) {
    row.lock_token = None;
    row.locked_until = None;
}

pub fn receive(
    rows: &mut Vec<SiftMessage>,
    mode: ReceiveMode,
    limit: u32,
    now: OffsetDateTime,
) -> Vec<SiftMessage> {
    let available =
        |row: &SiftMessage| row.state == MessageState::Active && !has_live_lock(row, now);
    match mode {
        ReceiveMode::PeekLock => rows
            .iter_mut()
            .filter(|row| available(row))
            .take(limit as usize)
            .map(|row| {
                lock_message(row, now);
                row.delivery_count = Some(row.delivery_count.unwrap_or(0) + 1);
                row.clone()
            })
            .collect(),
        ReceiveMode::ReceiveAndDelete => rows
            .extract_if(.., |row| available(row))
            .take(limit as usize)
            .map(|mut row| {
                clear_lock(&mut row);
                row
            })
            .collect(),
    }
}

pub fn receive_deferred(
    rows: &mut [SiftMessage],
    sequences: &[i64],
    now: OffsetDateTime,
) -> Vec<SiftMessage> {
    rows.iter_mut()
        .filter(|row| {
            row.state == MessageState::Deferred
                && sequences.contains(&row.sequence_number)
                && !has_live_lock(row, now)
        })
        .map(|row| {
            lock_message(row, now);
            row.clone()
        })
        .collect()
}

pub fn act_on_locks(
    messages: &mut Messages,
    source: &MessageSource,
    selected: Vec<HeldDelivery>,
    action: LockAction,
    now: OffsetDateTime,
) -> LockReport {
    let validation = action.validate(source);
    let mut outcomes = HashMap::new();
    let mut entries = Vec::with_capacity(selected.len());
    for delivery in selected {
        let key = (delivery.lock_token.clone(), delivery.sequence_number);
        if let std::collections::hash_map::Entry::Vacant(entry) = outcomes.entry(key) {
            entry.insert(entries.len());
            entries.push(LockEntry {
                delivery,
                outcome: match &validation {
                    Ok(()) => LockOutcome::Unavailable(
                        "This simulated delivery is no longer held on this source.".into(),
                    ),
                    Err(error) => LockOutcome::NotAttempted(error.message.clone()),
                },
            });
        }
    }
    if validation.is_ok()
        && let Some(rows) = messages.get_mut(source)
    {
        let settled: Vec<_> = rows
            .extract_if(.., |row| {
                let Some(token) = &row.lock_token else {
                    return false;
                };
                let Some(&index) = outcomes.get(&(token.clone(), row.sequence_number)) else {
                    return false;
                };
                let outcome = &mut entries[index].outcome;
                if let Some(until) = row.locked_until.filter(|&until| until <= now) {
                    *outcome = LockOutcome::Expired(until);
                    return false;
                }
                match &action {
                    LockAction::Renew => {
                        let until = lock_until(now);
                        row.locked_until = Some(until);
                        *outcome = LockOutcome::Renewed(until);
                        false
                    }
                    LockAction::Settle(disposition) => {
                        *outcome = LockOutcome::Settled;
                        clear_lock(row);
                        disposition != &Disposition::Abandon
                    }
                }
            })
            .collect();
        if let LockAction::Settle(disposition) = &action {
            for row in settled {
                store_disposition(messages, source, row, disposition);
            }
        }
    }
    LockReport { action, entries }
}

fn store_disposition(
    messages: &mut Messages,
    source: &MessageSource,
    mut row: SiftMessage,
    disposition: &Disposition,
) {
    let destination = match disposition {
        Disposition::Defer => {
            row.state = MessageState::Deferred;
            source.clone()
        }
        Disposition::DeadLetter {
            reason,
            description,
        } => {
            row.dead_letter_reason.clone_from(reason);
            row.dead_letter_error_description.clone_from(description);
            row.dead_letter_source = Some(source.entity.to_string());
            MessageSource::dead_letter(source.entity.clone())
        }
        Disposition::Complete | Disposition::Abandon => return,
    };
    messages.entry(destination).or_default().push(row);
}

#[must_use]
pub fn browse_session(
    messages: &Messages,
    states: &SessionStates,
    source: &MessageSource,
    session_id: Option<String>,
    limit: u32,
    now: OffsetDateTime,
) -> SessionSnapshot {
    let session_id = session_id.unwrap_or_else(|| super::SEEDED_SESSION.to_owned());
    let rows = messages
        .get(source)
        .into_iter()
        .flatten()
        .filter(|row| row.session_id.as_deref() == Some(&session_id))
        .take(limit as usize)
        .cloned()
        .map(|mut row| {
            clear_lock(&mut row);
            row
        })
        .collect();
    let state = states
        .get(&(source.clone(), session_id.clone()))
        .cloned()
        .unwrap_or_default();
    SessionSnapshot {
        lease_id: Uuid::new_v4(),
        session_id,
        locked_until: lock_until(now),
        state,
        messages: rows,
    }
}

pub fn session_state(
    states: &mut SessionStates,
    source: &MessageSource,
    session_id: &str,
    change: Option<&SessionStateChange>,
) -> SessionState {
    let key = (source.clone(), session_id.to_owned());
    let state = match change {
        Some(SessionStateChange::Set(bytes)) => SessionState::Present(bytes.clone()),
        Some(SessionStateChange::Clear) => SessionState::Missing,
        None => return states.get(&key).cloned().unwrap_or_default(),
    };
    states.insert(key, state.clone());
    state
}

/// The session lease owns its deliveries independently of ordinary locks.
pub fn receive_session(
    messages: &Messages,
    source: &MessageSource,
    snapshot: &mut SessionSnapshot,
    limit: u32,
    sequences: &[i64],
) -> Vec<SiftMessage> {
    let mut rows: Vec<_> = messages
        .get(source)
        .into_iter()
        .flatten()
        .filter(|row| {
            row.session_id.as_deref() == Some(&snapshot.session_id)
                && if sequences.is_empty() {
                    row.state == MessageState::Active
                } else {
                    row.state == MessageState::Deferred && sequences.contains(&row.sequence_number)
                }
        })
        .filter(|row| {
            !snapshot.messages.iter().any(|held| {
                held.sequence_number == row.sequence_number && held.lock_token.is_some()
            })
        })
        .take(limit as usize)
        .cloned()
        .collect();
    for row in &mut rows {
        row.lock_token = Some(format!("demo-session-lock-{}", Uuid::new_v4()));
        row.locked_until = Some(snapshot.locked_until);
        snapshot
            .messages
            .retain(|message| message.sequence_number != row.sequence_number);
        snapshot.messages.push(row.clone());
    }
    snapshot.messages.sort_by_key(|row| row.sequence_number);
    rows
}

pub fn renew_session(snapshot: &mut SessionSnapshot, now: OffsetDateTime) {
    snapshot.locked_until = lock_until(now);
    for row in &mut snapshot.messages {
        if row.lock_token.is_some() {
            row.locked_until = Some(snapshot.locked_until);
        }
    }
}

pub fn settle_session(
    messages: &mut Messages,
    source: &MessageSource,
    snapshot: &mut SessionSnapshot,
    token: &str,
    disposition: &Disposition,
) -> Option<i64> {
    let index = snapshot
        .messages
        .iter()
        .position(|row| row.lock_token.as_deref() == Some(token))?;
    let mut row = snapshot.messages.remove(index);
    let sequence = row.sequence_number;
    if *disposition != Disposition::Abandon {
        if let Some(rows) = messages.get_mut(source)
            && let Some(index) = rows.iter().position(|row| row.sequence_number == sequence)
        {
            rows.remove(index);
        }
        clear_lock(&mut row);
        if let Disposition::DeadLetter {
            reason: None,
            description,
        } = disposition
        {
            store_disposition(
                messages,
                source,
                row,
                &Disposition::DeadLetter {
                    reason: Some("sift demo".to_owned()),
                    description: description.clone(),
                },
            );
        } else {
            store_disposition(messages, source, row, disposition);
        }
    }
    Some(sequence)
}

#[must_use]
pub fn prepare_replay(row: &mut SiftMessage, sequence: i64) -> String {
    let id = Uuid::new_v4().to_string();
    row.sequence_number = sequence;
    row.message_id = Some(id.clone());
    row.dead_letter_reason = None;
    row.dead_letter_error_description = None;
    row.dead_letter_source = None;
    row.delivery_count = None;
    row.enqueued_sequence_number = None;
    row.scheduled_enqueue_time = None;
    row.state = MessageState::Active;
    clear_lock(row);
    id
}

fn apply_replay_patch(row: &mut SiftMessage, patch: &ReplayPatch) {
    for (value, replacement) in [
        (&mut row.subject, &patch.subject),
        (&mut row.content_type, &patch.content_type),
        (&mut row.correlation_id, &patch.correlation_id),
    ] {
        if let Some(replacement) = replacement {
            *value = Some(replacement.clone());
        }
    }
    if let Some(ms) = patch.ttl_ms {
        row.time_to_live = Some(Duration::from_millis(u64::from(ms)));
    }
    row.application_properties.retain(|(key, _)| {
        !is_dead_letter_property(key)
            && !patch
                .application_properties
                .iter()
                .any(|(patched, _)| patched == key)
    });
    row.application_properties
        .extend(patch.application_properties.iter().cloned());
}

pub fn replay_delivery(
    originals: &mut Vec<SiftMessage>,
    selection: &HeldDelivery,
    mode: ReplayMode,
    patch: Option<&ReplayPatch>,
    sequence: i64,
    now: OffsetDateTime,
    route: impl FnOnce(SiftMessage) -> Result<Deliveries, String>,
) -> Result<(String, Deliveries), String> {
    let index = originals
        .iter()
        .position(|row| {
            row.sequence_number == selection.sequence_number
                && row.lock_token.as_ref() == Some(&selection.lock_token)
                && has_live_lock(row, now)
        })
        .ok_or("The selected delivery no longer has a simulated lock.")?;
    let mut row = originals[index].clone();
    let id = prepare_replay(&mut row, sequence);
    if let Some(patch) = patch {
        if let Some(text) = patch.replacement(selection, &row.body.bytes)? {
            row.body = sift_core::body::decode(text.as_bytes().to_vec());
        }
        apply_replay_patch(&mut row, patch);
    }
    let deliveries = route(row)?;
    if mode == ReplayMode::Move {
        originals.remove(index);
    }
    Ok((id, deliveries))
}
