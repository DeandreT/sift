//! Apply the saved desktop message table model to one bounded CLI peek page.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, ValueEnum};
use serde_json::{Map, Value, json};
use sift_backend::{InspectedBody, InspectedMessage, MessageSource};
use sift_core::body::DecodedBody;
use sift_core::config::{
    MessageColumn, MessageTableSettings, NamespaceProfile, TriageViewSettings,
};
use sift_core::message::SiftMessage;
use sift_core::message_batch::{ExportFormat, ExportRows};
use sift_core::triage::{self, LoadedQuery};

use crate::args::MAX_PEEK;
use crate::driver::{self, Deadline};
use crate::output::{ErrorKind, Failure};
use crate::{
    records,
    views::{TableOptions, find_view},
};

#[derive(Debug, Args)]
pub struct Options {
    /// Apply this saved view by name or UUID.
    #[arg(long)]
    pub view: Option<String>,
    #[command(flatten)]
    pub table: TableOptions,
    /// Explicit checked sequences within this loaded page (repeatable).
    #[arg(long, allow_negative_numbers = true)]
    pub select: Vec<i64>,
}

impl Options {
    pub fn is_active(&self) -> bool {
        self.view.is_some() || self.table.is_active() || !self.select.is_empty()
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Scope {
    Loaded,
    Filtered,
    Selected,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Format {
    Jsonl,
    Csv,
}

#[derive(Debug, Args)]
pub struct ExportOptions {
    #[arg(long, value_enum)]
    scope: Scope,
    #[arg(long, value_enum)]
    format: Format,
    /// Destination file. Existing files are never replaced.
    #[arg(long)]
    out: PathBuf,
}

#[derive(Debug)]
pub struct Request {
    pub profile: String,
    pub source: MessageSource,
    pub from_sequence: Option<i64>,
    pub limit: Option<u32>,
    pub include_payload: bool,
    pub triage: Options,
    pub export: Option<ExportOptions>,
}

fn settings(
    profile: &NamespaceProfile,
    view: Option<&str>,
    limit: Option<u32>,
    options: &TableOptions,
) -> Result<TriageViewSettings, Failure> {
    let mut settings = match view {
        Some(view) => find_view(profile, view)?.settings.clone(),
        None => TriageViewSettings {
            table: MessageTableSettings::default(),
            peek_count: 0,
        },
    };
    if let Some(limit) = limit {
        settings.peek_count = limit;
    }
    if !(1..=MAX_PEEK).contains(&settings.peek_count) {
        return Err(Failure::new(
            ErrorKind::InvalidInput,
            "Provide a supported --limit (1–250) or choose a saved view with a bounded peek count.",
        ));
    }
    options.apply(&mut settings.table)?;
    Ok(settings)
}

pub fn run(request: Request, timeout: Duration) -> Result<Vec<Value>, Failure> {
    let deadline = Deadline::new(timeout)?;
    let (profile, secret, retry) = driver::credentials(&request.profile, &deadline)?;
    driver::check_scope(&profile, &secret, Some(&request.source.entity))?;
    let settings = settings(
        &profile,
        request.triage.view.as_deref(),
        request.limit,
        &request.triage.table,
    )?;
    let connection = driver::Connection::open(profile, secret, retry, &deadline)?;
    let query = LoadedQuery::parse(&settings.table.query);
    let search_body = query.needs_body(settings.table.search_body);
    let result = connection.inspect_page(
        &request.source,
        request.from_sequence,
        settings.peek_count,
        search_body || request.include_payload || request.export.is_some(),
        &deadline,
    );
    let rows = driver::finish_read(connection, &deadline, result)?;
    let page = LoadedPage::new(rows, &query, &settings.table, search_body, &deadline)?;
    let selected = page.checked_rows(&request.triage.select)?;
    if let Some(export) = request.export {
        page.export(&export, &request.source, &selected, &deadline)
    } else {
        page.display(
            &settings.table,
            &request.source,
            request.include_payload,
            &selected,
            &deadline,
        )
    }
}

struct LoadedPage {
    wire_rows: Vec<InspectedMessage>,
    messages: Vec<SiftMessage>,
    shown: Vec<usize>,
    fields: Vec<MessageColumn>,
}

impl LoadedPage {
    fn new(
        wire_rows: Vec<InspectedMessage>,
        query: &LoadedQuery,
        table: &MessageTableSettings,
        search_body: bool,
        deadline: &Deadline,
    ) -> Result<Self, Failure> {
        let mut messages = Vec::with_capacity(wire_rows.len());
        for row in &wire_rows {
            deadline.check()?;
            let mut message = row.metadata.clone();
            if search_body
                && let InspectedBody::Data {
                    payload: Some(bytes),
                    ..
                } = &row.body
            {
                message.body = sift_core::body::decode_search_prefix(bytes);
            }
            messages.push(message);
        }
        let fields =
            triage::available_fields(messages.iter().any(|row| row.dead_letter_reason.is_some()));
        let shown = triage::visible_indices(
            &messages,
            &fields,
            table,
            query,
            time::OffsetDateTime::now_utc(),
            |index| wire_size(&wire_rows[index]),
        );
        Ok(Self {
            wire_rows,
            messages,
            shown,
            fields,
        })
    }

    fn checked_rows(&self, requested: &[i64]) -> Result<Vec<usize>, Failure> {
        let requested_set: HashSet<i64> = requested.iter().copied().collect();
        if requested.len() != requested_set.len() {
            return Err(Failure::new(
                ErrorKind::InvalidInput,
                "Each selected sequence must be supplied once.",
            ));
        }
        let mut found = HashSet::with_capacity(requested.len());
        let mut checked = Vec::with_capacity(requested.len());
        for (index, message) in self.messages.iter().enumerate() {
            let seq = message.sequence_number;
            if requested_set.contains(&seq) {
                if !found.insert(seq) {
                    return Err(Failure::new(
                        ErrorKind::Failed,
                        "A selected sequence was ambiguous in the loaded page.",
                    ));
                }
                checked.push(index);
            }
        }
        if found.len() != requested.len() {
            return Err(Failure::new(
                ErrorKind::InvalidInput,
                "A selected sequence was not in the loaded page.",
            ));
        }
        Ok(checked)
    }

    fn display(
        &self,
        settings: &MessageTableSettings,
        source: &MessageSource,
        include_payload: bool,
        checked: &[usize],
        deadline: &Deadline,
    ) -> Result<Vec<Value>, Failure> {
        let visible_fields: Vec<_> = self
            .fields
            .iter()
            .copied()
            .filter(|field| settings.is_column_visible(*field))
            .collect();
        self.shown
            .iter()
            .map(|&index| {
                deadline.check()?;
                let wire_row = &self.wire_rows[index];
                let message = &self.messages[index];
                let mut record = records::message_record(wire_row, source, include_payload);
                let columns: Map<_, _> = visible_fields
                    .iter()
                    .filter_map(|&field| {
                        let name = serde_json::to_value(field).ok()?.as_str()?.to_owned();
                        Some((
                            name,
                            json!(triage::column_value(field, message, wire_size(wire_row))),
                        ))
                    })
                    .collect();
                record["columns"] = Value::Object(columns);
                if !checked.is_empty() {
                    record["selected"] = json!(checked.binary_search(&index).is_ok());
                }
                Ok(record)
            })
            .collect()
    }

    fn export(
        self,
        export: &ExportOptions,
        source: &MessageSource,
        checked: &[usize],
        deadline: &Deadline,
    ) -> Result<Vec<Value>, Failure> {
        let indices = match export.scope {
            Scope::Loaded => (0..self.wire_rows.len()).collect(),
            Scope::Filtered => self.shown,
            Scope::Selected if checked.is_empty() => {
                return Err(Failure::new(
                    ErrorKind::InvalidInput,
                    "Selected export requires at least one explicit sequence.",
                ));
            }
            Scope::Selected => checked.to_vec(),
        };
        let mut rows: Vec<_> = self.wire_rows.into_iter().map(Some).collect();
        let selected: Vec<SiftMessage> = indices
            .into_iter()
            .map(|index| {
                deadline.check()?;
                let row = rows[index].take().ok_or_else(|| {
                    Failure::new(ErrorKind::Failed, "The chosen row is no longer available.")
                })?;
                export_message(row, export.format)
            })
            .collect::<Result<_, _>>()?;
        let format = match export.format {
            Format::Jsonl => ExportFormat::JsonLines,
            Format::Csv => ExportFormat::Csv,
        };
        let data = ExportRows::capture(&source.to_string(), &selected)
            .and_then(|rows| rows.encode(format))
            .map_err(|_| {
                Failure::new(
                    ErrorKind::InvalidInput,
                    "Export requires nonempty rows within the message-template file limits.",
                )
            })?;
        deadline.check()?;
        write_export(&export.out, &data)?;
        Ok(vec![json!({
            "exported": selected.len(),
            "sequences": selected.iter().map(|row| row.sequence_number.to_string()).collect::<Vec<_>>(),
        })])
    }
}

fn wire_size(row: &InspectedMessage) -> usize {
    match &row.body {
        InspectedBody::Data { size_bytes, .. } => *size_bytes,
        _ => 0,
    }
}

fn export_message(row: InspectedMessage, format: Format) -> Result<SiftMessage, Failure> {
    let mut message = row.metadata;
    message.body = match row.body {
        InspectedBody::Empty => DecodedBody::empty(),
        InspectedBody::Data {
            payload: Some(bytes),
            gzip_header,
            ..
        } => {
            if gzip_header {
                DecodedBody::opaque_gzip(bytes)
            } else {
                sift_core::body::decode(bytes)
            }
        }
        InspectedBody::Value | InspectedBody::Sequence if matches!(format, Format::Csv) => {
            DecodedBody::amqp_value("AMQP body unavailable in the CLI capture".into())
        }
        InspectedBody::Value | InspectedBody::Sequence => {
            return Err(Failure::new(
                ErrorKind::Unsupported,
                "A chosen AMQP value or sequence body cannot be replayed from a message template.",
            ));
        }
        InspectedBody::Data { payload: None, .. } => {
            return Err(Failure::new(
                ErrorKind::Failed,
                "The original body of a chosen row was not loaded.",
            ));
        }
    };
    let non_string_id = |id: Option<&sift_core::message::PropertyValue>| {
        matches!(
            id,
            Some(kind) if !matches!(kind, sift_core::message::PropertyValue::String(_))
        )
    };
    if matches!(format, Format::Jsonl)
        && (non_string_id(row.typed_message_id.as_ref())
            || non_string_id(row.typed_correlation_id.as_ref()))
    {
        return Err(Failure::new(
            ErrorKind::Unsupported,
            "A chosen row has a non-string AMQP identifier that the replay template cannot preserve.",
        ));
    }
    Ok(message)
}

fn write_export(path: &Path, data: &[u8]) -> Result<(), Failure> {
    let err = |_| {
        Failure::new(
            ErrorKind::Failed,
            "Could not create a complete export at the destination.",
        )
    };
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut staging = tempfile::NamedTempFile::new_in(dir).map_err(err)?;
    staging.write_all(data).map_err(err)?;
    staging.persist_noclobber(path).map_err(|_| {
        Failure::new(
            ErrorKind::Failed,
            "Could not publish the export; the destination may already exist.",
        )
    })?;
    Ok(())
}
