//! Exact typed search and chronological observations share the investigation sweep.
use std::collections::HashMap;
use std::fmt;

use crossbeam_channel::Receiver;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sift_core::connection::DataScope;
use sift_core::message::PropertyValue;
use time::OffsetDateTime;

use super::{Limits, Probe, Report, Target, Update, sweep, timestamp};
use crate::archive::reader::{self, Bounds, Page, Rows, Stop};
use crate::{BackendHandle, EntityPath, InspectedBody, InspectedMessage, RouteConnection};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Message,
    Correlation,
    Trace,
}

/// Private local definition. Never include this object in progress or result output.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub version: u8,
    pub targets: Vec<Target>,
    pub limits: Limits,
    pub mode: Mode,
    pub id: PropertyValue,
}

impl fmt::Debug for Query {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Query")
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

pub fn valid_id(id: &PropertyValue) -> bool {
    match id {
        PropertyValue::String(s) => !s.trim().is_empty() && s.len() <= 4096,
        PropertyValue::Binary(bytes) => (1..=4096).contains(&bytes.len()),
        PropertyValue::Ulong(_) | PropertyValue::Uuid(_) => true,
        _ => false,
    }
}

impl Query {
    pub fn validate(&self) -> Result<(), Stop> {
        if self.version != 1 || !valid_id(&self.id) || self.limits.property.is_some() {
            return Err(Stop::InvalidLimits);
        }
        self.limits.validate_sources(&self.targets, true)?;
        for target in &self.targets {
            let scope = match target.source.entity.clone() {
                EntityPath::Queue(name) => DataScope::Queue { name },
                EntityPath::Subscription { topic, name } => DataScope::Subscription { topic, name },
                _ => return Err(Stop::SourceError),
            };
            scope.validate().map_err(|_| Stop::SourceError)?;
            if target.broker_count.is_some() || target.profile.is_nil() {
                return Err(Stop::SourceError);
            }
        }
        Ok(())
    }

    pub fn run(
        self,
        cancel: &Receiver<()>,
        inspect: impl FnMut(&mut Probe<'_>) -> Result<Stop, Stop>,
        emit: impl FnMut(Update) -> Result<(), Stop>,
    ) -> Result<Results, Stop> {
        self.validate()?;
        let mut collector = Collector {
            mode: self.mode,
            id: self.id,
            hits: Vec::new(),
            routes: vec![None; self.targets.len()],
        };
        let report = sweep(
            self.targets,
            self.limits,
            cancel,
            inspect,
            emit,
            Some(&mut collector),
        )?;
        Ok(collector.finish(report))
    }
}

pub const NOTICE: &str = "Observed Peek rows only, not routing or delivery history. Gaps are possible even at the current end. Times are enqueue times, not dead-letter times. Unknown times sort last in traces.";

#[derive(Debug, Serialize)]
pub struct Results {
    pub mode: Mode,
    pub report: Report,
    pub hits: Vec<Hit>,
    pub notice: &'static str,
    #[serde(skip)]
    routes: Vec<Option<RouteConnection>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Hit {
    /// Zero-based position in the ordered source plan.
    pub source: usize,
    pub sequence: String,
    pub enqueued: Option<String>,
    pub duplicate_message_id: bool,
    pub source_change: bool,
    pub elapsed_ms: Option<i64>,
    #[serde(skip)]
    time: Option<OffsetDateTime>,
    #[serde(skip)]
    number: i64,
    #[serde(skip)]
    message: Option<[u8; 32]>,
    #[serde(skip)]
    identity: [u8; 32],
}

fn digest(value: &impl Serialize) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(value).expect("serializable broker fields")).into()
}

fn identity(row: &InspectedMessage) -> [u8; 32] {
    let m = &row.metadata;
    digest(&(
        &row.typed_message_id,
        &row.typed_correlation_id,
        m.sequence_number,
        m.enqueued_time,
        m.state.label(),
        &m.subject,
        &m.content_type,
        &m.session_id,
        &m.dead_letter_reason,
        &m.application_properties,
        row.data_digest,
    ))
}

pub(super) struct Collector {
    mode: Mode,
    id: PropertyValue,
    hits: Vec<Hit>,
    pub(super) routes: Vec<Option<RouteConnection>>,
}

impl Collector {
    pub(super) fn observe(&mut self, source: usize, row: &InspectedMessage) {
        let field = match self.mode {
            Mode::Message => &row.typed_message_id,
            Mode::Correlation | Mode::Trace => &row.typed_correlation_id,
        };
        if field.as_ref() != Some(&self.id) {
            return;
        }
        let time = row.metadata.enqueued_time;
        let number = row.metadata.sequence_number;
        self.hits.push(Hit {
            source,
            number,
            sequence: number.to_string(),
            time,
            enqueued: time.map(timestamp),
            message: row.typed_message_id.as_ref().map(digest),
            identity: identity(row),
            duplicate_message_id: false,
            source_change: false,
            elapsed_ms: None,
        });
    }

    fn finish(mut self, report: Report) -> Results {
        let mut counts = HashMap::new();
        for id in self.hits.iter().filter_map(|hit| hit.message) {
            *counts.entry(id).or_insert(0_u32) += 1;
        }
        if self.mode == Mode::Trace {
            self.hits
                .sort_by_key(|hit| (hit.time.is_none(), hit.time, hit.source, hit.number));
        }
        let mut previous = None;
        for hit in &mut self.hits {
            hit.duplicate_message_id = hit.message.is_some_and(|id| counts[&id] > 1);
            if self.mode == Mode::Trace {
                if let Some((source, time)) = previous {
                    hit.source_change = source != hit.source;
                    hit.elapsed_ms = hit.time.zip(time).and_then(
                        |(at, before): (OffsetDateTime, OffsetDateTime)| {
                            i64::try_from((at - before).whole_milliseconds()).ok()
                        },
                    );
                }
                previous = Some((hit.source, hit.time));
            }
        }
        Results {
            mode: self.mode,
            report,
            hits: self.hits,
            notice: NOTICE,
            routes: self.routes,
        }
    }
}

/// Explicit metadata inspection, separate from scan results. No body is retained.
#[derive(Serialize)]
pub struct Detail {
    pub sequence: String,
    pub message: Option<PropertyValue>,
    pub correlation: Option<PropertyValue>,
    pub subject: Option<String>,
    pub content_type: Option<String>,
    pub size_bytes: usize,
    pub state: &'static str,
    pub reason: Option<String>,
}

impl fmt::Debug for Detail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Detail").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectError {
    Gone,
    Changed,
    Read(Stop),
}

impl InspectError {
    pub fn label(self) -> &'static str {
        match self {
            Self::Gone => "Sequence no longer present.",
            Self::Changed => "Message changed. Search again.",
            Self::Read(reason) => reason.label(),
        }
    }
}

impl Results {
    pub fn inspect(
        &self,
        index: usize,
        handle: &BackendHandle,
        route: RouteConnection,
        bounds: &Bounds,
    ) -> Result<Detail, InspectError> {
        let hit = self.hits.get(index).ok_or(InspectError::Gone)?;
        let target = &self.report.sources[hit.source].target;
        if route.ns != target.profile || self.routes[hit.source] != Some(route) {
            return Err(InspectError::Read(Stop::SourceError));
        }
        let read = reader::page_reader(handle, route, &target.source, &target.host, bounds, true);
        hit.verify(read, bounds)
    }
}

impl Hit {
    fn verify(
        &self,
        mut read: impl FnMut(Page) -> Rows,
        bounds: &Bounds,
    ) -> Result<Detail, InspectError> {
        bounds.check().map_err(InspectError::Read)?;
        let mut rows = read(Page {
            from: self.number,
            count: 1,
        })
        .map_err(InspectError::Read)?;
        bounds.check().map_err(InspectError::Read)?;
        let row = rows.pop().ok_or(InspectError::Gone)?;
        if !rows.is_empty() || row.metadata.sequence_number != self.number {
            return Err(InspectError::Gone);
        }
        let size_bytes = match row.body {
            InspectedBody::Empty => 0,
            InspectedBody::Data { size_bytes, .. } => size_bytes,
            _ => return Err(InspectError::Changed),
        };
        if size_bytes as u64 > bounds.bytes {
            return Err(InspectError::Read(Stop::ByteLimit));
        }
        if identity(&row) != self.identity {
            return Err(InspectError::Changed);
        }
        Ok(Detail {
            sequence: self.sequence.clone(),
            message: row.typed_message_id,
            correlation: row.typed_correlation_id,
            subject: row.metadata.subject,
            content_type: row.metadata.content_type,
            size_bytes,
            state: row.metadata.state.label(),
            reason: row.metadata.dead_letter_reason,
        })
    }
}
