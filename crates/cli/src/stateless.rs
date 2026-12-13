use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use sift_backend::{
    EntityPath, HeldDelivery, MessageSubQueue, ReplayTarget, StatelessReceipt, StatelessWrite,
};
use sift_core::config::{AppConfig, NamespaceProfile};
use sift_core::write_confirmation::authorize_apply;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::args::{CancelScheduled, Resend, Schedule, SourceWrite};
use crate::driver::{self, Connection, Deadline, WriteCredential, WriteWait};
use crate::output::{ErrorKind, Failure, Outcome};
use crate::writes::{Effect, SourceEffect, confirmation, endpoint, unauthorized};
use crate::{profile, records, template};

pub fn schedule(args: Schedule, timeout: Duration) -> Result<Outcome, Failure> {
    let at = OffsetDateTime::parse(&args.at, &Rfc3339)
        .ok()
        .filter(|at| *at > OffsetDateTime::now_utc())
        .ok_or(Failure::new(
            ErrorKind::InvalidInput,
            "Choose a future RFC 3339 enqueue time.",
        ))?;
    let args = args.publish;
    if args.emulator_connection_string_stdin && args.file == Path::new("-") {
        return Err(Failure::new(
            ErrorKind::InvalidInput,
            "Use a template file when stdin supplies the emulator credential.",
        ));
    }
    let target = args.destination()?;
    let batch = template::read(&args.file, false)?;
    let Some(row) = batch.into_items().pop() else {
        return Err(Failure::new(
            ErrorKind::InvalidInput,
            "A message template is required.",
        ));
    };
    if row
        .message
        .scheduled_enqueue_time
        .is_some_and(|existing| existing != at)
    {
        return Err(Failure::new(
            ErrorKind::InvalidInput,
            "The template and --at specify different enqueue times.",
        ));
    }
    let config = profile::load()?;
    let saved = profile::select(&config, &args.profile)?;
    let item = json!({
        "index": 1,
        "destination": endpoint(saved, &target),
        "message": template::summary(&row.message),
        "scheduled_enqueue_at": at.format(&Rfc3339).ok(),
        "sequence_number": Value::Null,
    });
    if !args.apply {
        return Ok(preview(item));
    }
    confirm_destination(saved, &target, args.confirm_destination.as_deref())?;
    let input = destination_credential(args.emulator_connection_string_stdin);
    let deadline = Deadline::new(timeout)?;
    let connection = connect(&config, saved, &deadline, input, &[&target])?;
    connection.validate_endpoint(&deadline, connection.route(), &target, true)?;
    let result = connection.stateless(
        &deadline,
        &target,
        StatelessWrite::Schedule {
            message: Box::new(row.message),
            at,
        },
    );
    Ok(destination_receipt(item, result))
}

pub fn cancel(args: &CancelScheduled, timeout: Duration) -> Result<Outcome, Failure> {
    let target = args.destination.path()?;
    let config = profile::load()?;
    let saved = profile::select(&config, &args.destination.profile)?;
    let item = json!({
        "destination": endpoint(saved, &target),
        "sequence_number": args.sequence.to_string(),
    });
    if !args.destination.apply {
        return Ok(preview(item));
    }
    confirm_destination(
        saved,
        &target,
        args.destination.confirm_destination.as_deref(),
    )?;
    let deadline = Deadline::new(timeout)?;
    let connection = connect(
        &config,
        saved,
        &deadline,
        destination_credential(args.emulator_connection_string_stdin),
        &[&target],
    )?;
    connection.validate_endpoint(&deadline, connection.route(), &target, true)?;
    Ok(destination_receipt(
        item,
        connection.stateless(
            &deadline,
            &target,
            StatelessWrite::CancelScheduled(args.sequence),
        ),
    ))
}

const fn destination_credential(emulator_stdin: bool) -> WriteCredential {
    if emulator_stdin {
        WriteCredential::EmulatorStdin
    } else {
        WriteCredential::Saved
    }
}

pub fn resend(args: Resend, timeout: Duration) -> Result<Outcome, Failure> {
    let source = args.source.path()?;
    let target = match (args.to_queue, args.to_topic) {
        (Some(queue), None) => EntityPath::Queue(queue),
        (None, Some(topic)) => EntityPath::Topic(topic),
        (None, None) => match &source.entity {
            EntityPath::Subscription { topic, .. } => EntityPath::Topic(topic.clone()),
            entity => entity.clone(),
        },
        _ => return Err(Failure::invalid_target()),
    };
    if !ReplayTarget::valid_entity(&target) {
        return Err(Failure::invalid_target());
    }
    let config = profile::load()?;
    let saved = profile::select(&config, &args.profile)?;
    let item = json!({
        "source": endpoint(saved, &source.entity),
        "source_sub_queue": subqueue(source.sub_queue),
        "sequence_number": args.sequence.to_string(),
        "destination": endpoint(saved, &target),
        "destination_id": Value::Null,
        "source_effect": SourceEffect::Untouched,
    });
    if !args.apply {
        return Ok(preview(item));
    }
    confirm_destination(saved, &target, args.confirm_destination.as_deref())?;
    let deadline = Deadline::new(timeout)?;
    let connection = connect(
        &config,
        saved,
        &deadline,
        WriteCredential::Saved,
        &[&source.entity, &target],
    )?;
    connection.validate_endpoint(&deadline, connection.route(), &source.entity, false)?;
    connection.validate_endpoint(&deadline, connection.route(), &target, true)?;
    Ok(destination_receipt(
        item,
        connection.stateless(
            &deadline,
            &target,
            StatelessWrite::Resend {
                source,
                sequence: args.sequence,
            },
        ),
    ))
}

pub fn delete(
    args: &SourceWrite,
    receive: Option<bool>,
    timeout: Duration,
) -> Result<Outcome, Failure> {
    let source = args.source.path()?;
    let config = profile::load()?;
    let saved = profile::select(&config, &args.profile)?;
    let origin = endpoint(saved, &source.entity);
    if !args.apply {
        return Ok(preview(json!({
            "source": origin,
            "source_sub_queue": subqueue(source.sub_queue),
            "limit": args.limit,
        })));
    }
    authorize_apply(
        true,
        Some(confirmation(
            saved,
            &source.entity,
            args.confirm_source.as_deref(),
        )),
        None,
    )
    .map_err(unauthorized)?;
    let deadline = Deadline::new(timeout)?;
    let connection = connect(
        &config,
        saved,
        &deadline,
        WriteCredential::Saved,
        &[&source.entity],
    )?;
    connection.validate_endpoint(&deadline, connection.route(), &source.entity, false)?;
    let rows = connection.receive_locked(&deadline, &source, args.limit)?;
    let selections = rows
        .iter()
        .map(driver::replay_selection)
        .collect::<Result<Vec<_>, _>>()?;
    let mut items = match receive {
        Some(include_payload) => records::received(&rows, &source, include_payload)?,
        None => rows
            .iter()
            .map(|row| {
                json!({
                    "sequence_number": row.sequence_number.to_string(),
                    "source": origin,
                    "source_sub_queue": subqueue(source.sub_queue),
                })
            })
            .collect(),
    };
    let mut failure = None;
    let mut possible_effects = false;
    for (item, selection) in items.iter_mut().zip(selections) {
        let (effect, source_effect) = if failure.is_some() {
            (Effect::NotSent, SourceEffect::Untouched)
        } else {
            let delivery = HeldDelivery {
                sequence_number: selection.sequence_number,
                lock_token: selection.lock_token,
            };
            let result = connection.stateless(
                &deadline,
                &source.entity,
                StatelessWrite::Complete {
                    source: source.clone(),
                    delivery,
                },
            );
            match result {
                Ok(StatelessReceipt::Completed) => (Effect::Confirmed, SourceEffect::Confirmed),
                Ok(StatelessReceipt::Submitted) => (Effect::Unknown, SourceEffect::Submitted),
                Ok(StatelessReceipt::NotSent) => {
                    failure = Some(not_sent());
                    (Effect::NotSent, SourceEffect::Untouched)
                }
                Err(WriteWait::NotSubmitted(error)) => {
                    failure = Some(error);
                    (Effect::NotSent, SourceEffect::Untouched)
                }
                _ => {
                    failure = Some(unknown());
                    (Effect::Unknown, SourceEffect::Unknown)
                }
            }
        };
        possible_effects |= effect != Effect::NotSent;
        item["effect"] = json!(effect);
        item["source_effect"] = json!(source_effect);
    }
    if items.iter().any(|item| item["effect"] == "unknown")
        || (possible_effects && failure.is_some())
    {
        failure = Some(unknown());
    }
    Ok(Outcome {
        items,
        error: failure,
    })
}

fn confirm_destination(
    saved: &NamespaceProfile,
    target: &EntityPath,
    typed: Option<&str>,
) -> Result<(), Failure> {
    authorize_apply(true, None, Some(confirmation(saved, target, typed))).map_err(unauthorized)
}

fn connect(
    config: &AppConfig,
    saved: &NamespaceProfile,
    deadline: &Deadline,
    credential: WriteCredential,
    paths: &[&EntityPath],
) -> Result<Connection, Failure> {
    let (secret, scope) = driver::credential(deadline, saved.clone(), credential)?;
    driver::check_write_targets(scope.as_ref(), paths)?;
    Connection::open_write(
        saved.clone(),
        secret,
        config.retry,
        deadline,
        scope.as_ref(),
    )
}

fn preview(mut item: Value) -> Outcome {
    item["effect"] = json!(Effect::Preview);
    Outcome {
        items: vec![item],
        error: None,
    }
}

fn destination_receipt(mut item: Value, result: Result<StatelessReceipt, WriteWait>) -> Outcome {
    let (effect, error) = match result {
        Ok(StatelessReceipt::Scheduled(sequence)) => {
            item["sequence_number"] = json!(sequence.to_string());
            (Effect::Confirmed, None)
        }
        Ok(StatelessReceipt::Cancelled) => (Effect::Confirmed, None),
        Ok(StatelessReceipt::Resent(id)) => {
            item["destination_id"] = json!(id);
            (Effect::Confirmed, None)
        }
        Ok(StatelessReceipt::NotSent) => (Effect::NotSent, Some(not_sent())),
        Err(WriteWait::NotSubmitted(error)) => (Effect::NotSent, Some(error)),
        Ok(StatelessReceipt::Unknown { destination_id }) => {
            if let Some(id) = destination_id {
                item["destination_id"] = json!(id);
            }
            (Effect::Unknown, Some(unknown()))
        }
        _ => (Effect::Unknown, Some(unknown())),
    };
    item["effect"] = json!(effect);
    Outcome {
        items: vec![item],
        error,
    }
}

const fn not_sent() -> Failure {
    Failure::new(
        ErrorKind::Failed,
        "The operation did not mutate the broker.",
    )
}

const fn unknown() -> Failure {
    Failure::new(
        ErrorKind::PartialOrUnknown,
        "Effects were partial or not confirmed. Reconcile before retrying.",
    )
}

const fn subqueue(source: MessageSubQueue) -> &'static str {
    match source {
        MessageSubQueue::Main => "main",
        MessageSubQueue::DeadLetter => "dead-letter",
        MessageSubQueue::TransferDeadLetter => "transfer-dead-letter",
    }
}
