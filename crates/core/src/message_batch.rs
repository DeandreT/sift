//! Bounded transfer of message templates and captured message rows.

use std::fmt;
use std::io::{self, Write};
use std::sync::Arc;
use std::time::Duration;

use serde::de::{Error as _, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer as _, Serialize};
use serde_json::value::RawValue;
use time::OffsetDateTime;

use crate::body::BodyFormat;
use crate::message::{OutboundMessage, SiftMessage};
use crate::message_file::MessageFile;

pub const MAX_BATCH_FILE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_BATCH_ITEM_BYTES: usize = 1024 * 1024;
pub const MAX_BATCH_ROWS: usize = 500;
pub const BATCH_FILE_FORMATS: &str =
    "JSONL or a JSON array can be sent. CSV is for spreadsheets; export replayable JSONL instead.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemLocation {
    Line(usize),
    ArrayItem(usize),
}

impl fmt::Display for ItemLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Line(n) => write!(f, "Line {n}"),
            Self::ArrayItem(n) => write!(f, "Array item {n}"),
        }
    }
}

#[derive(Debug)]
pub struct ImportedMessage {
    pub location: ItemLocation,
    pub message: OutboundMessage,
}

/// A nonempty, fully validated file. No messages are returned for an invalid file.
#[derive(Debug)]
pub struct ImportedBatch(Vec<ImportedMessage>);

impl ImportedBatch {
    /// Validate a single template, including the multiline JSON exported by Sift.
    pub fn parse_single(bytes: &[u8]) -> Result<Self, String> {
        let text = std::str::from_utf8(bytes).map_err(|_| "A template must be UTF-8 JSON.")?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        parse_item(text, ItemLocation::Line(1), 0)
            .map(|message| Self(vec![message]))
            .map_err(|issue| issue.to_string())
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, String> {
        match BatchPreflight::parse(bytes) {
            BatchPreflight::Ready(batch) => Ok(batch),
            BatchPreflight::Blocked { issue, .. } => Err(issue.to_string()),
        }
    }

    pub fn items(&self) -> &[ImportedMessage] {
        &self.0
    }

    pub fn into_items(self) -> Vec<ImportedMessage> {
        self.0
    }
}

#[derive(Debug)]
pub struct BatchIssue {
    pub location: Option<ItemLocation>,
    pub detail: String,
}

impl BatchIssue {
    fn file(detail: impl Into<String>) -> Self {
        Self {
            location: None,
            detail: detail.into(),
        }
    }

    fn at(location: ItemLocation, detail: impl AsRef<str>) -> Self {
        Self {
            location: Some(location),
            detail: crate::body::bounded_text(detail.as_ref(), 320).to_owned(),
        }
    }
}

impl fmt::Display for BatchIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(location) = self.location {
            write!(f, "{location}: ")?;
        }
        f.write_str(&self.detail)
    }
}

/// Only Ready owns a sendable batch. Rows preceding an error are for inspection.
#[derive(Debug)]
pub enum BatchPreflight {
    Ready(ImportedBatch),
    Blocked {
        preceding: Vec<ImportedMessage>,
        issue: BatchIssue,
    },
}

impl BatchPreflight {
    #[must_use]
    pub fn inspect(file_name: &str, bytes: &[u8]) -> Self {
        if file_name
            .rsplit_once('.')
            .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("csv"))
        {
            return Self::unreadable(BATCH_FILE_FORMATS);
        }
        Self::parse(bytes)
    }

    #[must_use]
    pub fn unreadable(detail: impl Into<String>) -> Self {
        Self::Blocked {
            preceding: Vec::new(),
            issue: BatchIssue::file(detail),
        }
    }

    fn parse(bytes: &[u8]) -> Self {
        let mut rows = Vec::new();
        match parse_rows(bytes, &mut rows) {
            Ok(()) if rows.is_empty() => Self::unreadable("The batch file contains no messages."),
            Ok(()) => Self::Ready(ImportedBatch(rows)),
            Err(issue) => Self::Blocked {
                preceding: rows,
                issue,
            },
        }
    }
}

fn parse_rows(bytes: &[u8], rows: &mut Vec<ImportedMessage>) -> Result<(), BatchIssue> {
    if bytes.len() > MAX_BATCH_FILE_BYTES {
        return Err(BatchIssue::file("Batch file exceeds 4 MiB."));
    }
    let text = std::str::from_utf8(bytes).map_err(|error| {
        let line = bytes[..error.valid_up_to()]
            .split(|&byte| byte == b'\n')
            .count();
        BatchIssue::at(ItemLocation::Line(line), "Batch file must be UTF-8 JSON.")
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim_start().starts_with('[') {
        let mut json = serde_json::Deserializer::from_str(text);
        let mut issue = None;
        json.deserialize_seq(ArrayItems {
            rows,
            issue: &mut issue,
        })
        .map_err(|error| issue.unwrap_or_else(|| BatchIssue::file(error.to_string())))?;
        return json
            .end()
            .map_err(|error| BatchIssue::file(error.to_string()));
    }
    for (index, line) in text.lines().enumerate() {
        if !line.trim().is_empty() {
            rows.push(parse_item(line, ItemLocation::Line(index + 1), rows.len())?);
        }
    }
    Ok(())
}

struct ArrayItems<'a> {
    rows: &'a mut Vec<ImportedMessage>,
    issue: &'a mut Option<BatchIssue>,
}

impl<'de> Visitor<'de> for ArrayItems<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an array of Sift message templates")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        loop {
            let location = ItemLocation::ArrayItem(self.rows.len() + 1);
            let raw = seq.next_element::<&RawValue>().inspect_err(|error| {
                *self.issue = Some(BatchIssue::at(location, error.to_string()));
            })?;
            let Some(raw) = raw else {
                return Ok(());
            };
            match parse_item(raw.get(), location, self.rows.len()) {
                Ok(item) => self.rows.push(item),
                Err(issue) => {
                    let error = A::Error::custom(&issue);
                    *self.issue = Some(issue);
                    return Err(error);
                }
            }
        }
    }
}

fn parse_item(
    text: &str,
    location: ItemLocation,
    preceding: usize,
) -> Result<ImportedMessage, BatchIssue> {
    let error = |detail: &str| BatchIssue::at(location, detail);
    if preceding >= MAX_BATCH_ROWS {
        return Err(error("A batch can contain at most 500 messages."));
    }
    if text.len() > MAX_BATCH_ITEM_BYTES {
        return Err(error("A message record exceeds 1 MiB."));
    }
    let file = MessageFile::from_json_with_fields(text).map_err(|detail| error(&detail))?;
    let message = file.to_outbound().map_err(|err| error(&err.to_string()))?;
    message
        .validate_properties_for_send()
        .map_err(|err| error(&err))?;
    if message.message_id.as_ref().is_some_and(String::is_empty) {
        return Err(error(
            "Message ID cannot be empty; omit it to assign an ID automatically.",
        ));
    }
    for (name, value) in [
        ("Message id", &message.message_id),
        ("Session id", &message.session_id),
    ] {
        if value.as_ref().is_some_and(|value| value.len() > 128) {
            return Err(error(&format!("{name} must be at most 128 bytes.")));
        }
    }
    if message.time_to_live.is_some_and(|ttl| {
        ttl.is_zero()
            || ttl > Duration::from_millis(u64::from(u32::MAX))
            || !ttl.subsec_nanos().is_multiple_of(1_000_000)
    }) {
        return Err(error(
            "TTL must be positive and fit in AMQP's millisecond field without rounding.",
        ));
    }
    Ok(ImportedMessage { location, message })
}

/// Broker metadata stays in the export and is never applied as send properties.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CaptureContext {
    source: String,
    sequence_number: i64,
    state: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    enqueued_time: Option<OffsetDateTime>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    expires_at: Option<OffsetDateTime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    enqueued_sequence_number: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delivery_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dead_letter_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dead_letter_error_description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dead_letter_source: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) body_is_preview: bool,
}

#[derive(Debug)]
struct ExportRow {
    message: OutboundMessage,
    context: CaptureContext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    JsonLines,
    Csv,
}

impl ExportFormat {
    pub const fn extension(self) -> &'static str {
        match self {
            Self::JsonLines => "jsonl",
            Self::Csv => "csv",
        }
    }

    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::JsonLines => "application/x-ndjson;charset=utf-8",
            Self::Csv => "text/csv;charset=utf-8",
        }
    }
}

/// An owned snapshot of the explicitly chosen rows, without locks or display-only
/// decompression caches. Check the budget before copying anything from a row.
#[derive(Debug, Clone)]
pub struct ExportRows(Arc<[ExportRow]>);

impl ExportRows {
    pub fn capture<'a>(
        source: &str,
        messages: impl IntoIterator<Item = &'a SiftMessage>,
    ) -> Result<Self, String> {
        let mut rows = Vec::new();
        let mut remaining = MAX_BATCH_FILE_BYTES;
        for row in messages {
            if rows.len() == MAX_BATCH_ROWS {
                return Err(
                    "Export is limited to 500 messages. Narrow the filter or selection.".into(),
                );
            }
            let body = &row.body;
            let bytes = if body.bytes.is_empty() {
                body.text.as_deref().unwrap_or_default().as_bytes()
            } else {
                &body.bytes
            };
            let mut item_budget = remaining.min(MAX_BATCH_ITEM_BYTES);
            let mut charge = |bytes| {
                item_budget = item_budget.checked_sub(bytes).ok_or_else(|| {
                    format!("Message #{} exceeds the item or remaining export byte limit. Narrow the selection.", row.sequence_number)
                })?;
                Ok::<(), String>(())
            };
            charge(256 + source.len())?;
            charge(bytes.len())?;
            for text in [
                &row.message_id,
                &row.subject,
                &row.content_type,
                &row.correlation_id,
                &row.session_id,
                &row.partition_key,
                &row.reply_to_session_id,
                &row.to,
                &row.reply_to,
                &row.dead_letter_reason,
                &row.dead_letter_error_description,
                &row.dead_letter_source,
            ]
            .into_iter()
            .flatten()
            {
                charge(text.len())?;
            }
            for (name, value) in &row.application_properties {
                charge(48 + name.len() + value.stored_len())?;
            }
            remaining -= remaining.min(MAX_BATCH_ITEM_BYTES) - item_budget;
            let (text, raw) = match std::str::from_utf8(bytes) {
                Ok(text)
                    if !body.gzipped
                        && body.format != BodyFormat::Binary
                        && !text.chars().any(is_display_control) =>
                {
                    (text.to_owned(), None)
                }
                _ => (String::new(), Some(bytes.to_vec())),
            };
            let mut message = row.outbound_fields(text, raw);
            message.message_id.clone_from(&row.message_id);
            rows.push(ExportRow {
                message,
                context: CaptureContext {
                    source: source.into(),
                    sequence_number: row.sequence_number,
                    state: row.state.label().into(),
                    enqueued_time: row.enqueued_time,
                    expires_at: row.expires_at,
                    enqueued_sequence_number: row.enqueued_sequence_number,
                    delivery_count: row.delivery_count,
                    dead_letter_reason: row.dead_letter_reason.clone(),
                    dead_letter_error_description: row.dead_letter_error_description.clone(),
                    dead_letter_source: row.dead_letter_source.clone(),
                    body_is_preview: body.format == BodyFormat::AmqpValue,
                },
            });
        }
        if rows.is_empty() {
            return Err("No message rows to export.".into());
        }
        Ok(Self(rows.into()))
    }

    pub fn encode(&self, format: ExportFormat) -> Result<Vec<u8>, String> {
        let mut output = Vec::new();
        if format == ExportFormat::Csv {
            // Excel and other spreadsheet apps recognize UTF-8 via the BOM.
            output.extend_from_slice(b"\xef\xbb\xbf");
            csv_record(
                &mut output,
                &[
                    "Source",
                    "Sequence",
                    "State",
                    "Message ID",
                    "Subject",
                    "Content type",
                    "Correlation ID",
                    "Session ID",
                    "Dead-letter reason",
                    "Dead-letter description",
                    "Dead-letter source",
                    "Body encoding",
                    "Body",
                    "Application properties (JSON)",
                ],
            )
            .map_err(|error| error.to_string())?;
        }
        for row in &*self.0 {
            let sequence = row.context.sequence_number;
            let limit = (MAX_BATCH_FILE_BYTES - output.len()).min(MAX_BATCH_ITEM_BYTES);
            let mut writer = LimitedWriter {
                output: &mut output,
                remaining: limit,
            };
            let mut file = MessageFile::from_outbound(&row.message);
            let result = match format {
                ExportFormat::JsonLines => {
                    file.captured = Some(row.context.clone());
                    serde_json::to_writer(&mut writer, &file)
                        .map_err(io::Error::other)
                        .and_then(|()| writer.write_all(b"\n"))
                }
                ExportFormat::Csv => row.write_csv(&file, &mut writer),
            };
            result.map_err(|error| format!("Message #{sequence}: {error}"))?;
        }
        Ok(output)
    }
}

impl ExportRow {
    fn write_csv(&self, file: &MessageFile, writer: &mut impl Write) -> io::Result<()> {
        let (encoding, body, properties) =
            file.csv_body_and_properties().map_err(io::Error::other)?;
        let context = &self.context;
        let message = &self.message;
        csv_record(
            writer,
            &[
                &context.source,
                &context.sequence_number.to_string(),
                &context.state,
                message.message_id.as_deref().unwrap_or_default(),
                message.subject.as_deref().unwrap_or_default(),
                message.content_type.as_deref().unwrap_or_default(),
                message.correlation_id.as_deref().unwrap_or_default(),
                message.session_id.as_deref().unwrap_or_default(),
                context.dead_letter_reason.as_deref().unwrap_or_default(),
                context
                    .dead_letter_error_description
                    .as_deref()
                    .unwrap_or_default(),
                context.dead_letter_source.as_deref().unwrap_or_default(),
                if context.body_is_preview {
                    "AMQP preview"
                } else {
                    encoding
                },
                body,
                &properties,
            ],
        )
    }
}

fn csv_record(writer: &mut impl Write, cells: &[&str]) -> io::Result<()> {
    for (index, cell) in cells.iter().enumerate() {
        if index != 0 {
            writer.write_all(b",")?;
        }
        writer.write_all(b"\"")?;
        // Quoting keeps delimiters inside a cell, but does not stop formulas.
        let active = cell
            .trim_start_matches(|c: char| c.is_whitespace() || c.is_control() || c == '\u{feff}');
        if cell.starts_with(|c: char| matches!(c, '\t' | '\r' | '\n' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}'))
            || active.starts_with(['=', '+', '-', '@', '＝', '＋', '－', '＠'])
        {
            writer.write_all(b"'")?;
        }
        let mut start = 0;
        for (index, ch) in cell
            .char_indices()
            .filter(|&(_, ch)| ch == '"' || is_display_control(ch))
        {
            writer.write_all(&cell.as_bytes()[start..index])?;
            if ch == '"' {
                writer.write_all(b"\"\"")?;
            } else {
                write!(writer, "\\u{{{:x}}}", u32::from(ch))?;
            }
            start = index + ch.len_utf8();
        }
        writer.write_all(&cell.as_bytes()[start..])?;
        writer.write_all(b"\"")?;
    }
    writer.write_all(b"\r\n")
}

fn is_display_control(ch: char) -> bool {
    ch.is_control() && !matches!(ch, '\t' | '\n' | '\r')
}

#[cfg(test)]
mod tests;

struct LimitedWriter<'a> {
    output: &'a mut Vec<u8>,
    remaining: usize,
}

impl Write for LimitedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.remaining = self.remaining.checked_sub(bytes.len()).ok_or_else(|| {
            io::Error::other("Serialized row or file exceeds the export byte limit.")
        })?;
        self.output.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
