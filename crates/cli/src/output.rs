use std::io::{self, Write};

use serde::Serialize;
use serde_json::{Value, json};

use crate::args::{DEFAULT_TIMEOUT_MS, MAX_DEMO_EVENTS, MAX_PEEK, MAX_TIMEOUT_MS, Output};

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
    Conflict,
    PartialOrUnknown,
    RuleReplacementRestored,
    RuleRestorationFailed,
    Cancelled,
}

impl ErrorKind {
    pub const fn exit(self) -> u8 {
        match self {
            Self::InvalidInput => 2,
            Self::Authorization => 3,
            Self::NotFound
            | Self::Unsupported
            | Self::Failed
            | Self::Conflict
            | Self::RuleReplacementRestored => 4,
            Self::Timeout => 5,
            Self::PartialOrUnknown | Self::RuleRestorationFailed => 6,
            Self::Cancelled => 130,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Failure {
    pub kind: ErrorKind,
    pub message: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import_progress: Option<ImportProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import_rows: Option<Vec<Value>>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ImportProgress {
    pub created: usize,
    pub updated: usize,
    pub skipped: usize,
    pub errors: usize,
}

impl Failure {
    pub const fn new(kind: ErrorKind, message: &'static str) -> Self {
        Self {
            kind,
            message,
            import_progress: None,
            import_rows: None,
        }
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

    pub const fn unknown_write() -> Self {
        Self::new(
            ErrorKind::PartialOrUnknown,
            "The management change may have reached Service Bus; verify the entity before retrying.",
        )
    }
}

pub fn capabilities() -> Value {
    json!({
        "program": "sift-cli",
        "version": env!("CARGO_PKG_VERSION"),
        "access": "guarded_writes",
        "commands": ["capabilities", "profile.list", "entity.list", "entity.get", "message.peek", "message.validate", "message.preset", "message.send", "message.batch", "message.replay",
            "profile.get", "profile.check", "namespace.export",
            "profile.add", "profile.update", "profile.remove", "profile.import-legacy",
            "entity.create", "entity.update", "entity.delete", "namespace.import",
            "message.schedule", "message.cancel-scheduled", "message.receive",
            "message.purge", "message.resubmit-all", "message.resend",
            "rule.list", "rule.show", "rule.preview", "rule.create", "rule.edit", "rule.delete",
            "namespace.summary", "namespace.investigate", "namespace.find", "namespace.trace", "namespace.reopen", "message.export", "message.archive", "view.list", "view.apply", "view.save", "view.update", "view.rename", "view.remove",
            "payload.inspect", "payload.find", "payload.diff", "payload.export",
            "settings.get", "settings.set", "settings.import", "settings.export", "settings.reset", "diagnostics",
            "demo.entity.list", "demo.entity.get", "demo.message.peek", "message.receive_and_settle", "message.bulk", "session.stdio", "demo.stdio"],
        "demo": {"offline": true, "max_events": MAX_DEMO_EVENTS, "reset": "--events 0",
            "stdio": "demo.stdio", "snapshot_command": "demo.message.peek"},
        "write_commands": ["message.send", "message.batch", "message.replay",
            "profile.add", "profile.update", "profile.remove", "profile.import-legacy",
            "entity.create", "entity.update", "entity.delete", "namespace.import",
            "message.schedule", "message.cancel-scheduled", "message.receive",
            "message.purge", "message.resubmit-all", "message.resend",
            "rule.create", "rule.edit", "rule.delete",
            "view.save", "view.update", "view.rename", "view.remove",
            "settings.set", "settings.import", "settings.export", "settings.reset", "message.receive_and_settle", "message.bulk"],
        "local_apply_commands": ["profile.add", "profile.update", "profile.remove", "profile.import-legacy",
            "view.save", "view.update", "view.rename", "view.remove",
            "settings.set", "settings.import", "settings.export", "settings.reset"],
        "stdio_commands": [
            "message.receive", "message.receive_deferred", "message.renew", "message.settle", "message.replay",
            "session.accept", "session.receive", "session.receive_deferred",
            "session.renew", "session.settle", "session.release",
            "session.state_read", "session.state_set", "session.state_clear",
            "session.close",
        ],
        "stdio_apply_field": "approval.apply",
        "apply_flag": "--apply",
        "outputs": ["json", "jsonl"],
        "sources": ["main", "dead-letter", "transfer-dead-letter"],
        "transfer_dead_letter": "broker_dependent",
        "max_peek_limit": MAX_PEEK,
        "default_timeout_ms": DEFAULT_TIMEOUT_MS,
        "max_timeout_ms": MAX_TIMEOUT_MS,
        "payload_opt_in": "--include-payload",
        "exit_codes": {
            "ok": 0, "invalid_input": 2, "authorization": 3, "failed": 4,
            "timeout": 5, "partial_or_unknown": 6, "cancelled": 130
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
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<u32>,
    status: &'static str,
    count: usize,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    record_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    items: Option<&'a [Value]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a Failure>,
}

#[derive(Serialize)]
struct ItemRecord<'a> {
    schema_version: u32,
    command: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<u32>,
    #[serde(rename = "type")]
    record_type: &'static str,
    #[serde(rename = "item")]
    value: &'a Value,
}

pub fn write_item(out: &mut impl Write, command: &'static str, value: &Value) -> io::Result<()> {
    line(
        out,
        &ItemRecord {
            schema_version: SCHEMA_VERSION,
            command,
            request_id: None,
            record_type: "item",
            value,
        },
    )
}

pub fn write_stream_status(
    out: &mut impl Write,
    command: &'static str,
    count: usize,
    error: Option<&Failure>,
) -> io::Result<()> {
    write_terminal(out, command, None, count, None, true, error)
}

pub fn write_result(
    out: &mut impl Write,
    format: Output,
    command: &'static str,
    result: &Outcome,
) -> io::Result<()> {
    write_reply(
        out,
        format,
        command,
        None,
        &result.items,
        result.error.as_ref(),
    )
}
pub(crate) fn write_reply(
    out: &mut impl Write,
    format: Output,
    command: &'static str,
    request_id: Option<u32>,
    items: &[Value],
    error: Option<&Failure>,
) -> io::Result<()> {
    let jsonl = matches!(format, Output::Jsonl);
    if jsonl {
        for item in items {
            line(
                out,
                &ItemRecord {
                    schema_version: SCHEMA_VERSION,
                    command,
                    request_id,
                    record_type: "item",
                    value: item,
                },
            )?;
        }
    }
    write_terminal(
        out,
        command,
        request_id,
        items.len(),
        (!jsonl).then_some(items),
        jsonl,
        error,
    )
}

fn write_terminal(
    out: &mut impl Write,
    command: &'static str,
    request_id: Option<u32>,
    count: usize,
    items: Option<&[Value]>,
    jsonl: bool,
    error: Option<&Failure>,
) -> io::Result<()> {
    line(
        out,
        &Terminal {
            schema_version: SCHEMA_VERSION,
            command,
            request_id,
            status: if error.is_none() { "ok" } else { "error" },
            count,
            record_type: jsonl.then_some("status"),
            items,
            error,
        },
    )?;
    out.flush()
}

#[derive(Default)]
pub(crate) struct Outcome {
    pub items: Vec<Value>,
    pub error: Option<Failure>,
}

impl Outcome {
    pub fn could_have_written(&self) -> bool {
        self.error.as_ref().is_some_and(|error| {
            matches!(
                error.kind,
                ErrorKind::PartialOrUnknown
                    | ErrorKind::RuleRestorationFailed
                    | ErrorKind::RuleReplacementRestored
            )
        }) || self.items.iter().any(|item| {
            item["applied"] == true
                || matches!(
                    item["outcome"].as_str(),
                    Some("submitted" | "confirmed" | "renewed" | "unknown")
                )
                || matches!(
                    item["effect"].as_str(),
                    Some("confirmed" | "submitted" | "unknown")
                )
        })
    }
}

impl From<Failure> for Outcome {
    fn from(error: Failure) -> Self {
        Self {
            items: Vec::new(),
            error: Some(error),
        }
    }
}

impl From<Vec<Value>> for Outcome {
    fn from(items: Vec<Value>) -> Self {
        Self { items, error: None }
    }
}

impl From<Result<Vec<Value>, Failure>> for Outcome {
    fn from(result: Result<Vec<Value>, Failure>) -> Self {
        match result {
            Ok(items) => items.into(),
            Err(error) => error.into(),
        }
    }
}
