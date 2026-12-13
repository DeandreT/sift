use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::ValueEnum;
use serde::Deserialize;
use serde_json::Value;
use sift_core::{
    body::{self, DecodedBody},
    body_compare::MAX_DIFF_BODY_BYTES,
    message::{OutboundMessage, PropertyValue},
    message_file::MessageFile,
};

use crate::output::{ErrorKind, Failure, SCHEMA_VERSION};

use super::invalid;

const MAX_GZIP_BYTES: usize = MAX_DIFF_BODY_BYTES + 1024 * 1024;
const MAX_TEMPLATE_BYTES: usize = MAX_GZIP_BYTES.div_ceil(3) * 4 + 1024 * 1024;
const MAX_CAPTURE_BYTES: usize = MAX_DIFF_BODY_BYTES.div_ceil(3) * 4 + 1024 * 1024;
const BODY_LIMIT_MESSAGE: &str = "A local body may be at most 64 MiB.";
const ENVELOPE_LIMIT_MESSAGE: &str = "The local message envelope exceeds its byte limit.";

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum InputFormat {
    Body,
    Template,
    Capture,
}

pub(super) struct Input {
    pub bytes: Vec<u8>,
    metadata: Option<OutboundMessage>,
    template: Option<MessageFile>,
}

impl Input {
    pub fn read(path: &Path, format: InputFormat) -> Result<Self, Failure> {
        let bytes = read_path(path, format)?;
        match format {
            InputFormat::Body => Ok(Self {
                bytes,
                metadata: None,
                template: None,
            }),
            InputFormat::Template => {
                let text = std::str::from_utf8(&bytes).map_err(|_| invalid_template())?;
                let template = MessageFile::from_json(text).map_err(|_| invalid_template())?;
                drop(bytes);
                let outbound = template.to_outbound().map_err(|_| invalid_template())?;
                Self::from_outbound(outbound, Some(template))
            }
            InputFormat::Capture => {
                let outbound = parse_capture(&bytes)?;
                Self::from_outbound(outbound, None)
            }
        }
    }

    fn from_outbound(
        mut metadata: OutboundMessage,
        template: Option<MessageFile>,
    ) -> Result<Self, Failure> {
        let bytes = metadata
            .raw_bytes
            .take()
            .unwrap_or_else(|| std::mem::take(&mut metadata.body).into_bytes());
        let (limit, too_large) = if template.is_some() {
            body_budget(&bytes)
        } else {
            (MAX_DIFF_BODY_BYTES, BODY_LIMIT_MESSAGE)
        };
        if bytes.len() > limit {
            return Err(invalid(too_large));
        }
        Ok(Self {
            bytes,
            metadata: Some(metadata),
            template,
        })
    }

    pub fn into_template(self) -> MessageFile {
        if let Some(template) = self.template {
            return template;
        }
        let mut metadata = self.metadata.unwrap_or_default();
        metadata.raw_bytes = Some(self.bytes);
        MessageFile::from_outbound(&metadata)
    }

    pub fn into_parts(self) -> (DecodedBody, Option<OutboundMessage>) {
        (body::decode(self.bytes), self.metadata)
    }
}

fn body_budget(prefix: &[u8]) -> (usize, &'static str) {
    // Keep a separate bounded container budget for DEFLATE block framing.
    // The shared decoder/comparator still limits readable text to 64 MiB.
    if body::has_gzip_signature(prefix) {
        (
            MAX_GZIP_BYTES,
            "A local gzip container may be at most 65 MiB.",
        )
    } else {
        (MAX_DIFF_BODY_BYTES, BODY_LIMIT_MESSAGE)
    }
}

fn read_path(path: &Path, format: InputFormat) -> Result<Vec<u8>, Failure> {
    if path == Path::new("-") {
        return read_limited(io::stdin().lock(), format, None);
    }
    let metadata = fs::metadata(path).map_err(|_| unreadable())?;
    if !metadata.is_file() {
        return Err(invalid("Use a regular input file or '-' for stdin."));
    }
    read_limited(
        File::open(path).map_err(|_| unreadable())?,
        format,
        Some(metadata.len()),
    )
}

fn read_limited(
    mut reader: impl Read,
    format: InputFormat,
    file_size: Option<u64>,
) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    let (limit, too_large) = match format {
        InputFormat::Body => {
            reader
                .by_ref()
                .take(2)
                .read_to_end(&mut bytes)
                .map_err(|_| unreadable())?;
            body_budget(&bytes)
        }
        InputFormat::Template => (MAX_TEMPLATE_BYTES, ENVELOPE_LIMIT_MESSAGE),
        InputFormat::Capture => (MAX_CAPTURE_BYTES, ENVELOPE_LIMIT_MESSAGE),
    };
    if file_size.is_some_and(|size| size > limit as u64) {
        return Err(invalid(too_large));
    }
    let remaining = limit + 1 - bytes.len();
    reader
        .take(remaining as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| unreadable())?;
    if bytes.len() > limit {
        return Err(invalid(too_large));
    }
    Ok(bytes)
}

#[derive(Deserialize)]
struct Capture {
    body_format: String,
    body_size_bytes: usize,
    payload: Option<CaptureBody>,
    message_id: Option<String>,
    subject: Option<String>,
    content_type: Option<String>,
    correlation_id: Option<String>,
    session_id: Option<String>,
    partition_key: Option<String>,
    reply_to_session_id: Option<String>,
    scheduled_enqueue_at: Option<String>,
    reply_to: Option<String>,
    to: Option<String>,
    time_to_live: Option<CaptureTtl>,
    #[serde(default)]
    application_properties: Vec<CaptureProperty>,
}

#[derive(Deserialize)]
struct CaptureBody {
    encoding: String,
    data: String,
}

#[derive(Deserialize)]
struct CaptureProperty {
    name: String,
    value: Value,
}

#[derive(Deserialize)]
struct CaptureTtl {
    seconds: String,
    nanoseconds: u32,
}

fn parse_capture(bytes: &[u8]) -> Result<OutboundMessage, Failure> {
    let mut envelope: Value = serde_json::from_slice(bytes).map_err(|_| invalid_capture())?;
    if envelope["schema_version"].as_u64() != Some(u64::from(SCHEMA_VERSION))
        || envelope["command"] != "message.peek"
    {
        return Err(invalid_capture());
    }
    let row = if envelope["type"] == "item" {
        envelope["item"].take()
    } else if envelope["status"] == "ok" {
        let items = envelope["items"]
            .as_array_mut()
            .ok_or_else(invalid_capture)?;
        if items.len() != 1 {
            return Err(invalid_capture());
        }
        items.pop().ok_or_else(invalid_capture)?
    } else {
        return Err(invalid_capture());
    };
    let capture: Capture = serde_json::from_value(row).map_err(|_| invalid_capture())?;
    capture.into_outbound()
}

impl Capture {
    fn into_outbound(self) -> Result<OutboundMessage, Failure> {
        let payload = self.payload.ok_or_else(|| {
            Failure::new(
                ErrorKind::Unsupported,
                "The capture has no original data bytes. Use one Peek item with --include-payload.",
            )
        })?;
        if !matches!(self.body_format.as_str(), "data" | "empty")
            || payload.encoding != "base64"
            || self.body_size_bytes > MAX_DIFF_BODY_BYTES
        {
            return Err(invalid_capture());
        }
        let raw_bytes = STANDARD
            .decode(payload.data)
            .map_err(|_| invalid_capture())?;
        if raw_bytes.len() != self.body_size_bytes
            || (self.body_format == "empty" && !raw_bytes.is_empty())
        {
            return Err(invalid_capture());
        }
        let scheduled_enqueue_time = self
            .scheduled_enqueue_at
            .map(|text| {
                time::OffsetDateTime::parse(&text, &time::format_description::well_known::Rfc3339)
            })
            .transpose()
            .map_err(|_| invalid_capture())?;
        let time_to_live = self
            .time_to_live
            .map(|ttl| {
                if ttl.nanoseconds >= 1_000_000_000 {
                    return Err(invalid_capture());
                }
                let seconds = ttl.seconds.parse().map_err(|_| invalid_capture())?;
                Ok(Duration::new(seconds, ttl.nanoseconds))
            })
            .transpose()?;
        let application_properties = self
            .application_properties
            .into_iter()
            .map(|property| Ok((property.name, capture_property(property.value)?)))
            .collect::<Result<_, Failure>>()?;
        Ok(OutboundMessage {
            body: String::new(),
            raw_bytes: Some(raw_bytes),
            message_id: self.message_id,
            subject: self.subject,
            content_type: self.content_type,
            correlation_id: self.correlation_id,
            session_id: self.session_id,
            partition_key: self.partition_key,
            reply_to_session_id: self.reply_to_session_id,
            scheduled_enqueue_time,
            reply_to: self.reply_to,
            to: self.to,
            time_to_live,
            application_properties,
        })
    }
}

fn capture_property(mut property: Value) -> Result<PropertyValue, Failure> {
    // Peek emits the full-width integer and double-bit values as decimal strings.
    let kind = property["type"].as_str();
    if let (Some(kind), Some(value)) = (kind, property["value"].as_str()) {
        let number = match kind {
            "long" | "timestamp" => value.parse::<i64>().map(serde_json::Number::from),
            "ulong" | "double" => value.parse::<u64>().map(serde_json::Number::from),
            _ => return serde_json::from_value(property).map_err(|_| invalid_capture()),
        }
        .map_err(|_| invalid_capture())?;
        property["value"] = Value::Number(number);
    }
    serde_json::from_value(property).map_err(|_| invalid_capture())
}

const fn invalid_template() -> Failure {
    invalid("Expected one valid Sift message template.")
}

const fn invalid_capture() -> Failure {
    invalid("Expected a version 1 Peek JSON envelope with one item, or a single JSONL item record.")
}

const fn unreadable() -> Failure {
    invalid("Could not read the local payload input.")
}
