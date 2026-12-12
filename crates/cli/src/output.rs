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

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Failure {
    pub kind: ErrorKind,
    pub message: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import_progress: Option<ImportProgress>,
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
        "commands": ["capabilities", "profile.list", "entity.list", "entity.get", "message.peek", "message.validate", "message.send", "message.batch", "message.replay",
            "profile.get", "profile.check", "namespace.export",
            "profile.add", "profile.update", "profile.remove", "profile.import-legacy",
            "entity.create", "entity.update", "entity.delete", "namespace.import",
            "message.schedule", "message.cancel-scheduled", "message.receive",
            "message.purge", "message.resubmit-all", "message.resend",
            "rule.list", "rule.show", "rule.preview", "rule.create", "rule.edit", "rule.delete",
            "namespace.summary", "message.export", "view.list", "view.apply", "view.save", "view.update", "view.rename", "view.remove",
            "payload.inspect", "payload.find", "payload.diff", "payload.export",
            "settings.get", "settings.set", "settings.import", "settings.export", "settings.reset", "diagnostics",
            "demo.entity.list", "demo.entity.get", "demo.message.peek"],
        "demo": {"offline": true, "max_events": MAX_DEMO_EVENTS, "reset": "--events 0"},
        "write_commands": ["message.send", "message.batch", "message.replay",
            "profile.add", "profile.update", "profile.remove", "profile.import-legacy",
            "entity.create", "entity.update", "entity.delete", "namespace.import",
            "message.schedule", "message.cancel-scheduled", "message.receive",
            "message.purge", "message.resubmit-all", "message.resend",
            "rule.create", "rule.edit", "rule.delete",
            "view.save", "view.update", "view.rename", "view.remove",
            "settings.set", "settings.import", "settings.export", "settings.reset"],
        "local_apply_commands": ["profile.add", "profile.update", "profile.remove", "profile.import-legacy",
            "view.save", "view.update", "view.rename", "view.remove",
            "settings.set", "settings.import", "settings.export", "settings.reset"],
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

pub fn write_item(out: &mut impl Write, command: &'static str, value: &Value) -> io::Result<()> {
    line(
        out,
        &ItemRecord {
            schema_version: SCHEMA_VERSION,
            command,
            record_type: "item",
            value,
        },
    )
}

pub fn write_stream_status(
    out: &mut impl Write,
    command: &'static str,
    count: usize,
    error: Option<Failure>,
) -> io::Result<()> {
    write_terminal(out, command, count, None, true, error)
}

pub fn write_result(
    out: &mut impl Write,
    format: Output,
    command: &'static str,
    result: Outcome,
) -> io::Result<()> {
    let Outcome { items, error } = result;
    let jsonl = matches!(format, Output::Jsonl);
    if jsonl {
        for item in &items {
            write_item(out, command, item)?;
        }
    }
    write_terminal(
        out,
        command,
        items.len(),
        (!jsonl).then_some(items.as_slice()),
        jsonl,
        error,
    )
}

fn write_terminal(
    out: &mut impl Write,
    command: &'static str,
    count: usize,
    items: Option<&[Value]>,
    jsonl: bool,
    error: Option<Failure>,
) -> io::Result<()> {
    line(
        out,
        &Terminal {
            schema_version: SCHEMA_VERSION,
            command,
            status: if error.is_none() { "ok" } else { "error" },
            count,
            record_type: jsonl.then_some("status"),
            items,
            error,
        },
    )?;
    out.flush()
}

pub struct Outcome {
    pub items: Vec<Value>,
    pub error: Option<Failure>,
}

impl Outcome {
    pub fn could_have_written(&self) -> bool {
        self.error.is_some_and(|error| {
            matches!(
                error.kind,
                ErrorKind::PartialOrUnknown
                    | ErrorKind::RuleRestorationFailed
                    | ErrorKind::RuleReplacementRestored
            )
        }) || self.items.iter().any(|item| {
            item["applied"] == true
                || matches!(item["effect"].as_str(), Some("confirmed" | "unknown"))
        })
    }
}

impl From<Result<Vec<Value>, Failure>> for Outcome {
    fn from(result: Result<Vec<Value>, Failure>) -> Self {
        match result {
            Ok(items) => Self { items, error: None },
            Err(error) => Self {
                items: Vec::new(),
                error: Some(error),
            },
        }
    }
}
