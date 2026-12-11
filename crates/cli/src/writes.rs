use std::{path::Path, time::Duration};

use serde::Serialize;
use serde_json::{Value, json};
use sift_backend::{
    BackendError, BatchProgress, BatchSendReport, EntityPath, MessageSource, ReplayEntry,
    ReplayMode, ReplayOutcome, ReplayPlan, ReplayProgress, ReplayReport, ReplayScope,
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
enum Effect {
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
        let secret = driver::credential(&deadline, saved.clone(), input)?;
        driver::check_write_scope(saved, &secret)?;
        let connection = Connection::open(saved.clone(), secret, config.retry, &deadline)?;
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
    let patch = template::replay_patch(args.overrides.as_deref())?;
    let config = profile::load()?;
    let origin = profile::select(&config, &args.profile)?;
    let destination = match args.destination_profile.as_deref() {
        Some(selector) => profile::select(&config, selector)?,
        None => origin,
    };
    let mode = args.mode();
    if !args.apply {
        return Ok(Outcome {
            error: None,
            items: vec![json!({
                "effect": Effect::Preview,
                "source": endpoint(origin, &source.entity),
                "source_sub_queue": "dead-letter",
                "destination": endpoint(destination, &target),
                "mode": if mode == ReplayMode::Copy { "copy" } else { "move" },
                "limit": args.limit,
                "property_override_count": patch.application_properties.len(),
            })],
        });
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
    let secret = driver::credential(&deadline, origin.clone(), WriteCredential::Saved)?;
    driver::check_write_scope(origin, &secret)?;
    let peer_secret = if destination.id == origin.id {
        None
    } else {
        let secret = driver::credential(&deadline, destination.clone(), WriteCredential::Saved)?;
        driver::check_write_scope(destination, &secret)?;
        Some(secret)
    };
    let connection = Connection::open(origin.clone(), secret, config.retry, &deadline)?;
    let peer = match peer_secret {
        Some(secret) => connection.connect_peer(&deadline, destination.clone(), secret)?,
        None => connection.route(),
    };
    connection.validate_endpoint(&deadline, connection.route(), &source.entity, false)?;
    connection.validate_endpoint(&deadline, peer, &target, true)?;
    let selected = connection.receive_for_replay(&deadline, &source, args.limit)?;
    if selected.is_empty() {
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
        scope: ReplayScope::Selected(selected.clone()),
        mode,
        patch,
    };
    let progress = ReplayProgress::default();
    Ok(complete_replay(
        connection.replay(&deadline, &source, plan, progress.clone()),
        &source,
        &target,
        &selected,
        mode,
        &progress,
    ))
}

fn complete_replay(
    result: Result<Result<ReplayReport, BackendError>, WriteWait>,
    source: &MessageSource,
    target: &EntityPath,
    selected: &[ReplaySelection],
    mode: ReplayMode,
    progress: &ReplayProgress,
) -> Outcome {
    match result {
        Ok(Ok(report))
            if &report.source == source
                && &report.destination == target
                && report
                    .entries
                    .iter()
                    .map(|entry| &entry.selection)
                    .eq(selected) =>
        {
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
enum SourceEffect {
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

fn unauthorized(error: ApplyError) -> Failure {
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

fn endpoint(saved: &NamespaceProfile, target: &EntityPath) -> Value {
    json!({
        "profile_id": saved.id,
        "environment": saved.environment,
        "entity": records::address(target),
        "production_confirmation_required": is_production(saved.environment),
    })
}

fn confirmation<'a>(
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
