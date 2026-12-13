use std::{collections::HashSet, path::Path, time::Duration};

use serde::Serialize;
use serde_json::{Value, json};
use sift_backend::{
    BackendError, BatchProgress, BatchSendReport, EntityPath, MessageSource, ReplayEntry,
    ReplayMode, ReplayOutcome, ReplayPatch, ReplayPlan, ReplayProgress, ReplayReport, ReplayScope,
    ReplaySelection, ReplayTarget,
};
use sift_core::config::NamespaceProfile;
use sift_core::write_confirmation::{ApplyError, WriteEndpoint, authorize_apply, is_production};

use crate::args::{Publish, Replay};
use crate::driver::{self, Connection, Deadline, WriteCredential, WriteWait};
use crate::output::{ErrorKind, Failure, Outcome};
use crate::{profile, records, template};

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Effect {
    Preview,
    Confirmed,
    NotSent,
    Unknown,
}

pub fn publish(args: &Publish, bulk: bool, timeout: Duration) -> Outcome {
    match plan_publish(args, bulk, timeout) {
        Ok(outcome) => outcome,
        Err(error) => Outcome::from(Err(error)),
    }
}

fn plan_publish(args: &Publish, bulk: bool, timeout: Duration) -> Result<Outcome, Failure> {
    let target = args.destination()?;
    if args.emulator_connection_string_stdin && args.file == Path::new("-") {
        return Err(Failure::new(
            ErrorKind::InvalidInput,
            "Use a template file when stdin supplies the emulator credential.",
        ));
    }
    let batch = template::read(&args.file, bulk)?;
    let config = profile::load()?;
    let saved = profile::select(&config, &args.profile)?;
    let count = batch.items().len();
    let destination = endpoint(saved, &target);
    let mut items: Vec<_> = batch
        .items()
        .iter()
        .enumerate()
        .map(|(i, item)| {
            json!({
                "index": i + 1,
                "destination": destination,
                "message": template::summary(&item.message),
                "effect": Effect::Preview,
            })
        })
        .collect();
    if !args.apply {
        return Ok(Outcome { items, error: None });
    }

    let submit = || {
        authorize_apply(
            args.apply,
            None,
            Some(confirmation(
                saved,
                &target,
                args.confirm_destination.as_deref(),
            )),
        )
        .map_err(unauthorized)?;
        let deadline = Deadline::new(timeout)?;
        let input = if args.emulator_connection_string_stdin {
            WriteCredential::EmulatorStdin
        } else {
            WriteCredential::Saved
        };
        let (secret, scope) = driver::credential(&deadline, saved.clone(), input)?;
        driver::check_write_targets(scope.as_ref(), &[&target])?;
        let connection = Connection::open_write(
            saved.clone(),
            secret,
            config.retry,
            &deadline,
            scope.as_ref(),
        )?;
        connection.validate_endpoint(&deadline, connection.route(), &target, true)?;
        let progress = BatchProgress::default();
        Ok(
            match connection.publish(&deadline, &target, batch, progress.clone()) {
                Ok(report) => batch_outcome(&report, count),
                Err(WriteWait::Submitted(error)) => {
                    let report = progress.stop_and_report(count);
                    if report.sent == 0 && report.unknown == 0 {
                        (0, 0, Some(error))
                    } else {
                        batch_outcome(&report, count)
                    }
                }
                Err(WriteWait::NotSubmitted(error)) => (0, 0, Some(error)),
            },
        )
    };
    let (sent, unknown, error) = submit().unwrap_or_else(|error| (0, 0, Some(error)));
    for (index, item) in items.iter_mut().enumerate() {
        let effect = if index < sent {
            Effect::Confirmed
        } else if index < sent + unknown {
            Effect::Unknown
        } else {
            Effect::NotSent
        };
        item["effect"] = json!(effect);
    }
    Ok(Outcome { items, error })
}

pub fn replay(args: &Replay, timeout: Duration) -> Outcome {
    match plan_replay(args, timeout) {
        Ok(outcome) => outcome,
        Err(error) => Outcome::from(Err(error)),
    }
}

fn plan_replay(args: &Replay, timeout: Duration) -> Result<Outcome, Failure> {
    let (source, target) = args.route()?;
    validate_selection(args)?;
    let patch = template::replay_patch(args.overrides.as_deref())?;
    let config = profile::load()?;
    let origin = profile::select(&config, &args.profile)?;
    let destination = match args.destination_profile.as_deref() {
        Some(selector) => profile::select(&config, selector)?,
        None => origin,
    };
    let mode = args.mode();
    if !args.apply {
        return Ok(Ok(vec![preview_replay(
            args,
            &endpoint(origin, &source.entity),
            &endpoint(destination, &target),
            patch.application_properties.len(),
        )])
        .into());
    }

    authorize_apply(
        args.apply,
        Some(confirmation(
            origin,
            &source.entity,
            args.confirm_source.as_deref(),
        )),
        Some(confirmation(
            destination,
            &target,
            args.confirm_destination.as_deref(),
        )),
    )
    .map_err(unauthorized)?;
    let deadline = Deadline::new(timeout)?;
    let (secret, scope) = driver::credential(&deadline, origin.clone(), WriteCredential::Saved)?;
    driver::check_write_targets(scope.as_ref(), &[&source.entity, &target])?;
    if scope.is_some() && !args.default_resubmit {
        return Err(explicit_replay_needs_namespace());
    }
    let peer_secret = (destination.id != origin.id)
        .then(|| replay_peer_secret(&deadline, destination))
        .transpose()?;
    let connection = Connection::open_write(
        origin.clone(),
        secret,
        config.retry,
        &deadline,
        scope.as_ref(),
    )?;
    let peer = match peer_secret {
        Some(secret) => connection.connect_peer(&deadline, destination.clone(), secret)?,
        None => connection.route(),
    };
    connection.validate_endpoint(&deadline, connection.route(), &source.entity, false)?;
    connection.validate_endpoint(&deadline, peer, &target, true)?;
    let selected = if args.drain {
        Vec::new()
    } else {
        match select_deliveries(args, &connection, &deadline, &source)? {
            Some(found) => found,
            None => return Ok(missing_replay(args)),
        }
    };
    if !args.drain && selected.is_empty() {
        return Ok(Outcome {
            items: Vec::new(),
            error: None,
        });
    }
    let plan = ReplayPlan {
        source_connection: connection.route(),
        target: ReplayTarget {
            connection: peer,
            entity: target.clone(),
        },
        scope: if args.default_resubmit {
            ReplayScope::BoundedResubmit(args.limit)
        } else if args.drain {
            ReplayScope::BoundedDrain(args.limit)
        } else {
            ReplayScope::Selected(selected.clone())
        },
        mode,
        patch,
    };
    let progress = ReplayProgress::default();
    let result = connection.replay(&deadline, &source, plan, progress.clone(), || {});
    if args.drain {
        return Ok(complete_drain(
            result, &source, &target, args.limit, &progress,
        ));
    }
    Ok(complete_replay(
        result, &source, &target, &selected, mode, &progress,
    ))
}

fn replay_peer_secret(
    deadline: &Deadline,
    destination: &NamespaceProfile,
) -> Result<sift_core::secrets::SecretString, Failure> {
    let (secret, scope) =
        driver::credential(deadline, destination.clone(), WriteCredential::Saved)?;
    if scope.is_some() {
        return Err(explicit_replay_needs_namespace());
    }
    Ok(secret)
}

const fn explicit_replay_needs_namespace() -> Failure {
    Failure::new(
        ErrorKind::Authorization,
        "Explicit replay requires namespace connections at both endpoints.",
    )
}

fn preview_replay(
    args: &Replay,
    source: &Value,
    destination: &Value,
    override_count: usize,
) -> Value {
    let mut item = json!({
        "effect": Effect::Preview,
        "source": source,
        "source_sub_queue": "dead-letter",
        "destination": destination,
        "mode": if args.mode() == ReplayMode::Copy { "copy" } else { "move" },
        "limit": args.limit,
        "property_override_count": override_count,
    });
    if args.drain {
        item["drain"] = json!(true);
    } else if let Some(reason) = &args.reason {
        item["reason"] = json!(reason);
    } else if !args.sequences.is_empty() {
        item["sequences"] = json!(
            args.sequences
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
        );
    }
    item
}

fn complete_drain(
    result: Result<Result<ReplayReport, BackendError>, WriteWait>,
    source: &MessageSource,
    target: &EntityPath,
    limit: u32,
    progress: &ReplayProgress,
) -> Outcome {
    match result {
        Ok(Ok(mut report))
            if &report.source == source
                && &report.destination == target
                && report.entries.len() <= limit as usize =>
        {
            if report
                .entries
                .iter()
                .all(|entry| replay_effect(entry).0 == Effect::NotSent)
            {
                report.stopped = None;
            }
            replay_receipt(&report, ReplayMode::Move)
        }
        Err(WriteWait::Submitted(error)) => {
            interrupted_replay(progress, &[], source, target, ReplayMode::Move, error)
        }
        Err(WriteWait::NotSubmitted(error)) => Err(error).into(),
        Ok(Err(_)) => Err(Failure::new(
            ErrorKind::Failed,
            "The drain stopped before replaying a delivery.",
        ))
        .into(),
        Ok(Ok(_)) => Err(Failure::new(
            ErrorKind::PartialOrUnknown,
            "The broker report did not establish the drain results.",
        ))
        .into(),
    }
}

fn validate_selection(args: &Replay) -> Result<(), Failure> {
    let distinct = args.sequences.iter().collect::<HashSet<_>>().len();
    if (args.drain && args.mode() == ReplayMode::Copy)
        || args
            .reason
            .as_ref()
            .is_some_and(|reason| reason.trim().is_empty() || reason.len() > 4096)
        || distinct != args.sequences.len()
        || distinct > args.limit as usize
    {
        return Err(Failure::new(
            ErrorKind::InvalidInput,
            "Use a distinct bounded sequence selection, a nonempty reason, or a Move drain.",
        ));
    }
    Ok(())
}

fn select_deliveries(
    args: &Replay,
    connection: &Connection,
    deadline: &Deadline,
    source: &MessageSource,
) -> Result<Option<Vec<ReplaySelection>>, Failure> {
    if args.reason.is_none() && args.sequences.is_empty() {
        return connection
            .receive_for_replay(deadline, source, args.limit)
            .map(Some);
    }
    let rows = connection.receive_locked(deadline, source, args.limit)?;
    if let Some(reason) = &args.reason {
        return rows
            .iter()
            .filter(|row| row.dead_letter_reason.as_ref() == Some(reason))
            .map(driver::replay_selection)
            .collect::<Result<_, _>>()
            .map(Some);
    }
    let mut selection = Vec::with_capacity(args.sequences.len());
    for sequence in &args.sequences {
        let mut matches = rows.iter().filter(|row| row.sequence_number == *sequence);
        let (Some(row), None) = (matches.next(), matches.next()) else {
            return Ok(None);
        };
        selection.push(driver::replay_selection(row)?);
    }
    Ok(Some(selection))
}

fn missing_replay(args: &Replay) -> Outcome {
    Outcome {
        items: args
            .sequences
            .iter()
            .map(|sequence| {
                json!({
                    "sequence_number": sequence.to_string(),
                    "effect": Effect::NotSent,
                    "source_effect": SourceEffect::Untouched,
                    "destination_id": Value::Null,
                })
            })
            .collect(),
        error: Some(Failure::new(
            ErrorKind::NotFound,
            "The bounded scan did not return all exact source sequences. Nothing was replayed.",
        )),
    }
}

pub(crate) fn replay_preview(
    origin: &NamespaceProfile,
    source: &MessageSource,
    destination: &NamespaceProfile,
    target: &EntityPath,
    mode: ReplayMode,
    limit: usize,
    patch: &ReplayPatch,
) -> Outcome {
    Outcome {
        error: None,
        items: vec![json!({
            "effect": Effect::Preview,
            "source": endpoint(origin, &source.entity),
            "source_sub_queue": "dead-letter",
            "destination": endpoint(destination, target),
            "mode": if mode == ReplayMode::Copy { "copy" } else { "move" },
            "limit": limit,
            "property_override_count": patch.application_properties.len(),
        })],
    }
}

pub(crate) fn matches_replay(
    report: &ReplayReport,
    source: &MessageSource,
    target: &EntityPath,
    selected: &[ReplaySelection],
) -> bool {
    &report.source == source
        && &report.destination == target
        && report
            .entries
            .iter()
            .map(|entry| &entry.selection)
            .eq(selected)
}

pub(crate) fn complete_replay(
    result: Result<Result<ReplayReport, BackendError>, WriteWait>,
    source: &MessageSource,
    target: &EntityPath,
    selected: &[ReplaySelection],
    mode: ReplayMode,
    progress: &ReplayProgress,
) -> Outcome {
    match result {
        Ok(Ok(report)) if matches_replay(&report, source, target, selected) => {
            replay_receipt(&report, mode)
        }
        Ok(Err(_)) => unavailable_replay(
            selected,
            false,
            mode,
            Failure::new(ErrorKind::Failed, "Replay stopped before sending."),
        ),
        Ok(Ok(_)) => unavailable_replay(
            selected,
            true,
            mode,
            Failure::new(
                ErrorKind::PartialOrUnknown,
                "The broker report did not establish the replay results.",
            ),
        ),
        Err(WriteWait::NotSubmitted(error)) => unavailable_replay(selected, false, mode, error),
        Err(WriteWait::Submitted(error)) => {
            interrupted_replay(progress, selected, source, target, mode, error)
        }
    }
}

fn interrupted_replay(
    progress: &ReplayProgress,
    selected: &[ReplaySelection],
    source: &MessageSource,
    target: &EntityPath,
    mode: ReplayMode,
    error: Failure,
) -> Outcome {
    let report = ReplayReport {
        source: source.clone(),
        destination: target.clone(),
        entries: progress.stop_and_snapshot(selected),
        stopped: None,
    };
    let no_effects = report
        .entries
        .iter()
        .all(|entry| replay_effect(entry).0 == Effect::NotSent);
    let mut outcome = replay_receipt(&report, mode);
    if no_effects {
        outcome.error = Some(error);
    }
    outcome
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SourceEffect {
    Untouched,
    Submitted,
    Confirmed,
    Unknown,
}

/// The receipts deliberately expose neither a raw lock token nor broker text.
pub fn replay_receipt(report: &ReplayReport, mode: ReplayMode) -> Outcome {
    let mut any_confirmed = false;
    let mut any_not_sent = false;
    let mut unconfirmed = report.stopped.is_some();
    let items = report
        .entries
        .iter()
        .map(|entry| {
            let (effect, source, destination_id) = replay_effect(entry);
            any_confirmed |= effect == Effect::Confirmed;
            any_not_sent |= effect == Effect::NotSent;
            unconfirmed |= effect == Effect::Unknown
                || (effect == Effect::Confirmed
                    && mode == ReplayMode::Move
                    && source != SourceEffect::Confirmed);
            replay_item(&entry.selection, effect, source, destination_id)
        })
        .collect();
    let error = if unconfirmed || (any_confirmed && any_not_sent) {
        Some(Failure::new(
            ErrorKind::PartialOrUnknown,
            "Replay was partial or could not be confirmed. Reconcile before retrying.",
        ))
    } else if any_not_sent {
        Some(Failure::new(
            ErrorKind::Failed,
            "No messages were replayed.",
        ))
    } else {
        None
    };
    Outcome { items, error }
}

fn replay_effect(entry: &ReplayEntry) -> (Effect, SourceEffect, Option<&str>) {
    use Effect as Publish;
    use ReplayOutcome as Replay;
    use SourceEffect as Source;
    match &entry.outcome {
        Replay::Rejected { destination_id, .. } => {
            (Publish::NotSent, Source::Untouched, Some(destination_id))
        }
        Replay::Failed { .. } => (Publish::NotSent, Source::Untouched, None),
        Replay::Copied { destination_id } => {
            (Publish::Confirmed, Source::Untouched, Some(destination_id))
        }
        Replay::Completed { destination_id } => {
            (Publish::Confirmed, Source::Confirmed, Some(destination_id))
        }
        Replay::Published {
            destination_id,
            completion_requested,
        } => (
            Publish::Confirmed,
            if *completion_requested {
                Source::Submitted
            } else {
                Source::Untouched
            },
            Some(destination_id),
        ),
        Replay::PublishedNotCompleted { destination_id, .. } => {
            (Publish::Confirmed, Source::Unknown, Some(destination_id))
        }
        Replay::PublishUncertain { destination_id, .. } => {
            (Publish::Unknown, Source::Untouched, Some(destination_id))
        }
        Replay::Ambiguous {
            destination_id,
            publication_confirmed: true,
            ..
        } => (
            Publish::Confirmed,
            Source::Unknown,
            destination_id.as_deref(),
        ),
        Replay::Ambiguous {
            destination_id,
            publication_confirmed: false,
            ..
        } => (
            Publish::Unknown,
            Source::Untouched,
            destination_id.as_deref(),
        ),
    }
}

fn unavailable_replay(
    selected: &[ReplaySelection],
    submitted: bool,
    mode: ReplayMode,
    error: Failure,
) -> Outcome {
    let effect = if submitted {
        Effect::Unknown
    } else {
        Effect::NotSent
    };
    let source = if submitted && mode == ReplayMode::Move {
        SourceEffect::Unknown
    } else {
        SourceEffect::Untouched
    };
    let items = selected
        .iter()
        .map(|selection| replay_item(selection, effect, source, None))
        .collect();
    Outcome {
        items,
        error: Some(error),
    }
}

fn replay_item(
    selection: &ReplaySelection,
    effect: Effect,
    source: SourceEffect,
    destination_id: Option<&str>,
) -> Value {
    json!({
        "sequence_number": selection.sequence_number.to_string(),
        "effect": effect,
        "source_effect": source,
        "destination_id": destination_id,
    })
}

fn batch_outcome(report: &BatchSendReport, count: usize) -> (usize, usize, Option<Failure>) {
    let total = report
        .sent
        .checked_add(report.unknown)
        .and_then(|n| n.checked_add(report.not_sent));
    if total != Some(count) {
        return (
            0,
            count,
            Some(Failure::new(
                ErrorKind::PartialOrUnknown,
                "The broker report did not establish the write results.",
            )),
        );
    }
    let error = if report.sent == count {
        None
    } else if report.sent != 0 || report.unknown != 0 {
        Some(Failure::new(
            ErrorKind::PartialOrUnknown,
            "The write was partial or could not be confirmed. Reconcile before retrying.",
        ))
    } else {
        Some(Failure::new(ErrorKind::Failed, "No messages were sent."))
    };
    (report.sent, report.unknown, error)
}

pub(crate) fn unauthorized(error: ApplyError) -> Failure {
    let message = match error {
        ApplyError::ConfirmSource => {
            "Type the actual Production source name with --confirm-source."
        }
        ApplyError::ConfirmDestination => {
            "Type the actual Production destination name with --confirm-destination."
        }
        _ => "The operation is not authorized for this route.",
    };
    Failure::new(ErrorKind::Authorization, message)
}

pub(crate) fn endpoint(saved: &NamespaceProfile, target: &EntityPath) -> Value {
    json!({
        "profile_id": saved.id,
        "environment": saved.environment,
        "entity": records::address(target),
        "production_confirmation_required": is_production(saved.environment),
    })
}

pub(crate) fn confirmation<'a>(
    saved: &NamespaceProfile,
    target: &'a EntityPath,
    typed: Option<&'a str>,
) -> WriteEndpoint<'a> {
    WriteEndpoint {
        actual_name: target.name(),
        environment: saved.environment,
        typed_name: typed,
    }
}
