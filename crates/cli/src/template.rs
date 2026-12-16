use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use serde_json::{Value, json};
use sift_backend::{BackendError, ReplayPatch};
use sift_core::message::OutboundMessage;
use sift_core::message_batch::{BatchPreflight, ImportedBatch, ItemLocation, MAX_BATCH_FILE_BYTES};
use sift_core::message_file::MessageFile;

use crate::output::{ErrorKind, Failure, Outcome};

pub fn preset(args: &crate::args::PresetArgs) -> Result<Vec<Value>, Failure> {
    use sift_core::send_preset::{OVER_BUDGET, Preset, payload_draft};

    let config = crate::profile::load()?;
    let profile = crate::profile::select(&config, &args.profile)?;
    let preset = Preset::read(File::open(&args.preset).map_err(|_| unreadable())?)
        .map_err(|_| invalid("Expected a valid v1 send preset."))?;
    let target = preset.destination().scope();
    let scopes = [
        profile.sas_credential_scope.as_ref(),
        profile.data_scope.as_ref(),
    ];
    if preset
        .check_profile(profile.id, profile.environment)
        .is_err()
        || scopes.into_iter().flatten().any(|scope| scope != &target)
    {
        return Err(invalid("Preset does not match this profile or scope."));
    }
    let bytes = read_file(&args.file)?;
    let (filename, draft) = if args.template {
        // A preset can supply missing broker fields. Parse as a composer draft,
        // not a publish-ready batch row, and validate the wire message below.
        let text = std::str::from_utf8(&bytes).map_err(|_| invalid("Expected UTF-8 JSON."))?;
        let draft = MessageFile::from_json(text)
            .and_then(|file| file.to_outbound())
            .map_err(|_| invalid("Expected a valid Sift message template."))?;
        (None, draft)
    } else {
        let draft = payload_draft(bytes);
        let filename = args
            .file
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| *name != "-");
        (filename, draft)
    };
    let resolved = preset
        .resolve(profile.id, profile.environment, filename, draft)
        .map_err(|error| {
            if error == OVER_BUDGET {
                invalid(OVER_BUDGET)
            } else {
                invalid("Check required fields, payload types and property conflicts.")
            }
        })?;
    sift_backend::validate_publish_message(&resolved.message)
        .map_err(|_| invalid("The resolved message cannot be published."))?;
    let mut item = json!({
        "profile": crate::profile::summary(profile),
        "alias": preset.alias(),
        "destination": resolved.destination,
        "message": summary(&resolved.message),
    });
    if args.include_message {
        item["fields"] = json!(resolved.review);
        item["template"] = json!(MessageFile::from_outbound(&resolved.message));
    }
    Ok(vec![item])
}

pub fn validate(args: &crate::args::Validation) -> Outcome {
    if args.batch {
        validate_batch(&args.file, args.include_message)
    } else {
        validate_single(&args.file).into()
    }
}

fn validate_single(file: &Path) -> Result<Vec<Value>, Failure> {
    let batch = read(file, false)?;
    Ok(batch
        .items()
        .iter()
        .map(|item| summary(&item.message))
        .collect())
}

fn validate_batch(file: &Path, include_message: bool) -> Outcome {
    let bytes = match read_file_prefix(file) {
        Ok(bytes) => bytes,
        Err(error) => return Err(error).into(),
    };
    let batch = match preflight(file, &bytes) {
        BatchPreflight::Ready(batch) => batch,
        BatchPreflight::Blocked { issue, .. } => {
            return batch_error(issue.location, &issue.detail, include_message);
        }
    };
    if let Some((location, error)) = wire_error(&batch) {
        return batch_error(Some(location), &error.message, include_message);
    }
    batch
        .items()
        .iter()
        .map(|item| {
            let mut result = json!({
                "location": location_record(item.location),
                "message": summary(&item.message),
            });
            if include_message {
                result["template"] = serde_json::to_value(MessageFile::from_outbound(
                    &item.message,
                ))
                .map_err(|_| invalid("Could not represent the message as a Sift template."))?;
            }
            Ok(result)
        })
        .collect::<Result<Vec<_>, Failure>>()
        .into()
}

fn batch_error(location: Option<ItemLocation>, detail: &str, include_message: bool) -> Outcome {
    let error = invalid("Expected valid Sift message templates within the supported size limits.");
    if !include_message {
        return Err(error).into();
    }
    Outcome {
        items: vec![json!({
            "diagnostic": {
                "location": location.map(location_record),
                "message": detail,
            },
        })],
        error: Some(error),
    }
}

fn location_record(location: ItemLocation) -> Value {
    match location {
        ItemLocation::Line(line) => json!({ "line": line }),
        ItemLocation::ArrayItem(index) => json!({ "array_item": index }),
    }
}

pub fn read(file: &Path, bulk: bool) -> Result<ImportedBatch, Failure> {
    let bytes = read_file(file)?;
    let rejected =
        || invalid("Expected valid Sift message templates within the supported size limits.");
    let batch = if bulk {
        match preflight(file, &bytes) {
            BatchPreflight::Ready(batch) => Ok(batch),
            BatchPreflight::Blocked { .. } => Err(rejected()),
        }
    } else {
        ImportedBatch::parse_single(&bytes).map_err(|_| rejected())
    }?;
    if wire_error(&batch).is_some() {
        return Err(invalid(
            "A template contains fields that cannot be sent as supplied.",
        ));
    }
    Ok(batch)
}

fn preflight(file: &Path, bytes: &[u8]) -> BatchPreflight {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    BatchPreflight::inspect(&name, bytes)
}

fn wire_error(batch: &ImportedBatch) -> Option<(ItemLocation, BackendError)> {
    batch.items().iter().find_map(|item| {
        sift_backend::validate_publish_message(&item.message)
            .err()
            .map(|error| (item.location, error))
    })
}

pub fn replay_patch(file: Option<&Path>) -> Result<ReplayPatch, Failure> {
    let Some(file) = file else {
        return Ok(ReplayPatch::default());
    };
    let patch: ReplayPatch = serde_json::from_slice(&read_file(file)?)
        .map_err(|_| invalid("Expected a valid replay overrides object."))?;
    patch.validate().map_err(|_| {
        invalid("The replay overrides contain fields that cannot be sent as supplied.")
    })?;
    Ok(patch)
}

pub fn summary(message: &OutboundMessage) -> Value {
    let (body_encoding, body_bytes) = match &message.raw_bytes {
        Some(raw) => ("base64", raw.len()),
        None => ("utf8", message.body.len()),
    };
    json!({
        "body_encoding": body_encoding,
        "body_bytes": body_bytes,
        "application_property_count": message.application_properties.len(),
        "ttl_ms": message.time_to_live.map(|ttl| ttl.as_millis()),
    })
}

fn read_prefix(reader: impl Read) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_BATCH_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable())?;
    Ok(bytes)
}

fn read_file_prefix(file: &Path) -> Result<Vec<u8>, Failure> {
    if file == Path::new("-") {
        read_prefix(io::stdin().lock())
    } else {
        read_prefix(File::open(file).map_err(|_| unreadable())?)
    }
}

fn read_file(file: &Path) -> Result<Vec<u8>, Failure> {
    let bytes = read_file_prefix(file)?;
    if bytes.len() > MAX_BATCH_FILE_BYTES {
        return Err(invalid("A message file may be at most 4 MiB."));
    }
    Ok(bytes)
}

const fn invalid(message: &'static str) -> Failure {
    Failure::new(ErrorKind::InvalidInput, message)
}

const fn unreadable() -> Failure {
    invalid("Could not read the message template.")
}
