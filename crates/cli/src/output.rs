use std::io::{self, Write};

use serde::Serialize;
use serde_json::{Value, json};

use crate::args::{DEFAULT_TIMEOUT_MS, MAX_PEEK, MAX_TIMEOUT_MS, Output};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    InvalidInput,
    Authorization,
    NotFound,
    Unsupported,
    Failed,
    Timeout,
    Cancelled,
}

impl ErrorKind {
    pub const fn exit(self) -> u8 {
        match self {
            Self::InvalidInput => 2,
            Self::Authorization => 3,
            Self::NotFound | Self::Unsupported | Self::Failed => 4,
            Self::Timeout => 5,
            Self::Cancelled => 130,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Failure {
    pub kind: ErrorKind,
    pub message: &'static str,
}

impl Failure {
    pub const fn new(kind: ErrorKind, message: &'static str) -> Self {
        Self { kind, message }
    }

    pub const fn invalid_target() -> Self {
        Self::new(
            ErrorKind::InvalidInput,
            "Specify a valid entity and its required parent names.",
        )
    }

    pub const fn invalid_profile() -> Self {
        Self::new(
            ErrorKind::InvalidInput,
            "Specify exactly one saved profile by name or ID.",
        )
    }

    pub const fn cancelled() -> Self {
        Self::new(ErrorKind::Cancelled, "The read was cancelled.")
    }

    pub const fn timeout() -> Self {
        Self::new(ErrorKind::Timeout, "The read exceeded its deadline.")
    }
}

pub fn capabilities() -> Value {
    json!({
        "program": "sift-cli",
        "version": env!("CARGO_PKG_VERSION"),
        "access": "read_only",
        "commands": ["capabilities", "profile.list", "entity.list", "entity.get", "message.peek"],
        "outputs": ["json", "jsonl"],
        "sources": ["main", "dead-letter", "transfer-dead-letter"],
        "transfer_dead_letter": "broker_dependent",
        "max_peek_limit": MAX_PEEK,
        "default_timeout_ms": DEFAULT_TIMEOUT_MS,
        "max_timeout_ms": MAX_TIMEOUT_MS,
        "payload_opt_in": "--include-payload",
        "exit_codes": {
            "ok": 0, "invalid_input": 2, "authorization": 3, "failed": 4,
            "timeout": 5, "partial_or_unknown_reserved": 6, "cancelled": 130
        }
    })
}

fn line(out: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    out.write_all(b"\n")
}

#[derive(Serialize)]
struct Terminal<'a> {
    schema_version: u32,
    command: &'static str,
    status: &'static str,
    count: usize,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    record_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    items: Option<&'a [Value]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Failure>,
}

#[derive(Serialize)]
struct ItemRecord<'a> {
    schema_version: u32,
    command: &'static str,
    #[serde(rename = "type")]
    record_type: &'static str,
    #[serde(rename = "item")]
    value: &'a Value,
}

pub fn write_result(
    out: &mut impl Write,
    format: Output,
    command: &'static str,
    result: Result<Vec<Value>, Failure>,
) -> io::Result<()> {
    let (items, error) = match result {
        Ok(items) => (items, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    let jsonl = matches!(format, Output::Jsonl);
    if jsonl {
        for item in &items {
            line(
                out,
                &ItemRecord {
                    schema_version: SCHEMA_VERSION,
                    command,
                    record_type: "item",
                    value: item,
                },
            )?;
        }
    }
    line(
        out,
        &Terminal {
            schema_version: SCHEMA_VERSION,
            command,
            status: if error.is_none() { "ok" } else { "error" },
            count: items.len(),
            record_type: jsonl.then_some("status"),
            items: (!jsonl).then_some(items.as_slice()),
            error,
        },
    )?;
    out.flush()
}
