use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use serde_json::{Value, json};
use sift_backend::ReplayPatch;
use sift_core::message::OutboundMessage;
use sift_core::message_batch::{ImportedBatch, MAX_BATCH_FILE_BYTES};

use crate::output::{ErrorKind, Failure};

pub fn validate(file: &Path) -> Result<Vec<Value>, Failure> {
    let batch = read(file, false)?;
    Ok(batch
        .items()
        .iter()
        .map(|item| summary(&item.message))
        .collect())
}

pub fn read(file: &Path, bulk: bool) -> Result<ImportedBatch, Failure> {
    let bytes = read_file(file)?;
    let batch = if bulk {
        ImportedBatch::parse(&bytes)
    } else {
        ImportedBatch::parse_single(&bytes)
    }
    .map_err(|_| {
        invalid("Expected valid Sift message templates within the supported size limits.")
    })?;
    for item in batch.items() {
        sift_backend::validate_publish_message(&item.message)
            .map_err(|_| invalid("A template contains fields that cannot be sent as supplied."))?;
    }
    Ok(batch)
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

fn read_template(reader: impl Read) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_BATCH_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable())?;
    if bytes.len() > MAX_BATCH_FILE_BYTES {
        return Err(invalid("A message file may be at most 4 MiB."));
    }
    Ok(bytes)
}

fn read_file(file: &Path) -> Result<Vec<u8>, Failure> {
    if file == Path::new("-") {
        read_template(io::stdin().lock())
    } else {
        read_template(File::open(file).map_err(|_| unreadable())?)
    }
}

const fn invalid(message: &'static str) -> Failure {
    Failure::new(ErrorKind::InvalidInput, message)
}

const fn unreadable() -> Failure {
    invalid("Could not read the message template.")
}
