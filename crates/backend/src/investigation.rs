//! A serial sweep of explicitly selected dead-letter sources. Only a bounded
//! metadata page crosses the reader boundary; reports never contain bodies.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use serde::Serialize;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;

use crate::archive::reader::{self, Bounds, Page, Rows, Stop};
use crate::{
    BackendHandle, EntityPath, InspectedBody, InspectedMessage, MessageSource, NamespaceId,
    RouteConnection,
};

pub mod saved;
pub mod search;
#[cfg(test)]
mod tests;

pub const MAX_SOURCES: usize = 64;
pub const MAX_ROWS: u32 = 5000;
pub const MIB: u64 = 1024 * 1024;

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub profile: NamespaceId,
    pub host: String,
    pub source: MessageSource,
    pub broker_count: Option<u64>,
}

fn canonical(entity: &EntityPath) -> Option<EntityPath> {
    match entity {
        EntityPath::Queue(name) => Some(EntityPath::Queue(name.to_ascii_lowercase())),
        EntityPath::Subscription { topic, name } => Some(EntityPath::Subscription {
            topic: topic.to_ascii_lowercase(),
            name: name.to_ascii_lowercase(),
        }),
        _ => None,
    }
}

impl Target {
    pub fn matches_entity(&self, actual: &EntityPath) -> bool {
        canonical(actual).is_some_and(|path| Some(path) == canonical(&self.source.entity))
    }

    pub fn label(&self) -> String {
        format!(
            "{} · {} · {} {}",
            self.host,
            self.profile,
            self.source.entity.kind(),
            self.source
        )
    }
}

#[derive(Clone, Debug, Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub per_source: u32,
    pub total: u32,
    pub source_bytes: u64,
    pub total_bytes: u64,
    pub source_ms: u64,
    pub total_ms: u64,
    pub property: Option<String>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            per_source: 100,
            total: 500,
            source_bytes: 8 * MIB,
            total_bytes: 32 * MIB,
            source_ms: 10_000,
            total_ms: 60_000,
            property: None,
        }
    }
}

impl Limits {
    pub fn validate(&self, targets: &[Target]) -> Result<(), Stop> {
        self.validate_sources(targets, false)
    }

    fn validate_sources(&self, targets: &[Target], allow_main: bool) -> Result<(), Stop> {
        let mut seen = HashSet::new();
        if !(1..=MAX_SOURCES).contains(&targets.len())
            || !(1..=MAX_ROWS).contains(&self.total)
            || !(1..=MAX_ROWS).contains(&self.per_source)
            || !(1..=512 * MIB).contains(&self.total_bytes)
            || !(1..=512 * MIB).contains(&self.source_bytes)
            || !(1..=120_000).contains(&self.source_ms)
            || !(1..=600_000).contains(&self.total_ms)
            || self.property.as_ref().is_some_and(|key| {
                key.trim().is_empty() || key.len() > 128 || key.chars().any(char::is_control)
            })
        {
            return Err(Stop::InvalidLimits);
        }
        for target in targets {
            let entity = canonical(&target.source.entity).ok_or(Stop::SourceError)?;
            let main = allow_main && target.source.sub_queue == crate::MessageSubQueue::Main;
            if !(main || target.source.is_dead_letter())
                || crate::archive::namespace_host(&target.host).as_ref() != Some(&target.host)
                || !seen.insert((target.profile, entity, target.source.sub_queue))
            {
                return Err(Stop::SourceError);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    NotStarted,
    Unavailable,
    Incomplete,
    Empty,
    Complete,
}

#[derive(Debug, Serialize)]
pub struct Detail {
    pub sequence: String,
    pub enqueued: Option<String>,
    pub description: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct Group {
    pub reason: Option<String>,
    pub property_value: Option<String>,
    pub oldest_enqueued: Option<String>,
    pub newest_enqueued: Option<String>,
    pub messages: Vec<Detail>,
    #[serde(skip)]
    oldest: Option<OffsetDateTime>,
    #[serde(skip)]
    newest: Option<OffsetDateTime>,
}

#[derive(Debug, Serialize)]
pub struct Finding {
    pub target: Target,
    pub coverage: Coverage,
    pub stop: Stop,
    pub inspected: u32,
    pub body_bytes: u64,
    pub groups: Vec<Group>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    /// Delivery can fail even after the last source reached its end.
    pub progress_stop: Option<Stop>,
    pub limits: Limits,
    pub inspected: u32,
    pub body_bytes: u64,
    pub sources: Vec<Finding>,
}

impl Report {
    /// Publish a complete local JSON document without replacing an existing file.
    pub fn export(&self, path: &Path) -> Result<(), Stop> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| Stop::OutputError)?;
        serde_json::to_writer(&mut file, self).map_err(|_| Stop::OutputError)?;
        file.flush().map_err(|_| Stop::OutputError)?;
        file.as_file().sync_all().map_err(|_| Stop::OutputError)?;
        file.persist_noclobber(path)
            .map_err(|_| Stop::OutputError)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Update {
    pub index: usize,
    pub inspected: u32,
    pub body_bytes: u64,
    pub broker_count: Option<u64>,
    pub finished: Option<(Coverage, Stop)>,
}

fn bounded_text(value: &str) -> String {
    let mut text: String = value
        .chars()
        .take(200)
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    if value.chars().nth(200).is_some() {
        text.push('…');
    }
    text
}

fn timestamp(value: OffsetDateTime) -> String {
    value
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| value.to_string())
}

impl Finding {
    fn add(
        &mut self,
        row: &InspectedMessage,
        key: Option<&str>,
        index: &mut HashMap<[u8; 32], usize>,
    ) -> Result<(), Stop> {
        let m = &row.metadata;
        let reason = m
            .dead_letter_reason
            .as_deref()
            .filter(|s| !s.trim().is_empty());
        let property = key.and_then(|name| {
            m.application_properties
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, value)| value)
        });
        // Group on the complete typed values, not a potentially shared prefix.
        let encoded = serde_json::to_vec(&(reason, property)).map_err(|_| Stop::InvalidPage)?;
        let id: [u8; 32] = Sha256::digest(encoded).into();
        let position = index.entry(id).or_insert_with(|| {
            self.groups.push(Group {
                reason: reason.map(bounded_text),
                property_value: property
                    .and_then(|v| serde_json::to_string(v).ok())
                    .map(|value| bounded_text(&value)),
                ..Group::default()
            });
            self.groups.len() - 1
        });
        let group = &mut self.groups[*position];
        if let Some(time) = m.enqueued_time {
            if group.oldest.is_none_or(|old| time < old) {
                group.oldest = Some(time);
                group.oldest_enqueued = Some(timestamp(time));
            }
            if group.newest.is_none_or(|new| time > new) {
                group.newest = Some(time);
                group.newest_enqueued = Some(timestamp(time));
            }
        }
        group.messages.push(Detail {
            sequence: m.sequence_number.to_string(),
            enqueued: m.enqueued_time.map(timestamp),
            description: m.dead_letter_error_description.as_deref().map(bounded_text),
        });
        self.inspected += 1;
        Ok(())
    }
}

pub struct Probe<'a> {
    finding: &'a mut Finding,
    search: Option<&'a mut search::Collector>,
    bounds: Bounds,
    index: usize,
    property: Option<&'a str>,
    emit: &'a mut dyn FnMut(Update) -> Result<(), Stop>,
}

impl std::fmt::Debug for Probe<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Probe")
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}

impl Probe<'_> {
    pub fn index(&self) -> usize {
        self.index
    }

    pub fn target(&self) -> &Target {
        &self.finding.target
    }

    pub fn until(&self) -> Instant {
        self.bounds.until
    }

    pub fn broker_count(&mut self, count: Option<u64>) {
        self.finding.target.broker_count = count;
    }

    pub fn peek(&mut self, handle: &BackendHandle, route: RouteConnection) -> Result<Stop, Stop> {
        if let Some(search) = &mut self.search {
            search.routes[self.index] = Some(route);
        }
        let target = self.target();
        if route.ns != target.profile {
            return Err(Stop::SourceError);
        }
        let bounds = self.bounds.clone();
        let read = reader::page_reader(handle, route, &target.source, &target.host, &bounds, true);
        self.scan(read)
    }

    fn notify(&mut self, finished: bool) -> Result<(), Stop> {
        let f = &self.finding;
        (self.emit)(Update {
            index: self.index,
            inspected: f.inspected,
            body_bytes: f.body_bytes,
            broker_count: f.target.broker_count,
            finished: finished.then_some((f.coverage, f.stop)),
        })
    }

    fn scan(&mut self, read: impl FnMut(Page) -> Rows) -> Result<Stop, Stop> {
        let mut index = HashMap::new();
        let bounds = self.bounds.clone();
        reader::scan_sized(
            &bounds,
            Some(0),
            read,
            |rows, bytes| {
                for row in rows {
                    if let Some(search) = &mut self.search {
                        search.observe(self.index, row);
                        self.finding.inspected += 1;
                    } else {
                        self.finding.add(row, self.property, &mut index)?;
                    }
                }
                self.finding.body_bytes += bytes;
                self.notify(false)
            },
            |row| match row.body {
                InspectedBody::Empty => Ok(0),
                InspectedBody::Data { size_bytes, .. } => Ok(size_bytes),
                _ => Err(Stop::UnsupportedBody),
            },
        )
    }
}

/// One isolated reader at a time. Account only for inspected rows, not a
/// management count or a page fetched past the remaining body budget.
pub fn investigate(
    targets: Vec<Target>,
    limits: Limits,
    cancel: &Receiver<()>,
    inspect: impl FnMut(&mut Probe<'_>) -> Result<Stop, Stop>,
    emit: impl FnMut(Update) -> Result<(), Stop>,
) -> Result<Report, Stop> {
    limits.validate(&targets)?;
    sweep(targets, limits, cancel, inspect, emit, None)
}

fn sweep(
    targets: Vec<Target>,
    limits: Limits,
    cancel: &Receiver<()>,
    mut inspect: impl FnMut(&mut Probe<'_>) -> Result<Stop, Stop>,
    mut emit: impl FnMut(Update) -> Result<(), Stop>,
    mut search: Option<&mut search::Collector>,
) -> Result<Report, Stop> {
    limits.validate_sources(&targets, search.is_some())?;
    let until = Instant::now() + Duration::from_millis(limits.total_ms);
    let mut report = Report {
        progress_stop: None,
        limits,
        inspected: 0,
        body_bytes: 0,
        sources: Vec::new(),
    };
    let limits = &report.limits;
    let mut terminal = None;
    let mut deliver = |update| {
        if let Some(stop) = report.progress_stop {
            return Err(stop);
        }
        emit(update).inspect_err(|&stop| report.progress_stop = Some(stop))
    };
    for (index, target) in targets.into_iter().enumerate() {
        let mut finding = Finding {
            target,
            inspected: 0,
            body_bytes: 0,
            groups: Vec::new(),
            stop: Stop::SourceError,
            coverage: Coverage::NotStarted,
        };
        let now = Instant::now();
        let bounds = Bounds {
            count: limits.per_source.min(limits.total - report.inspected),
            bytes: limits
                .source_bytes
                .min(limits.total_bytes - report.body_bytes),
            until: until.min(now + Duration::from_millis(limits.source_ms)),
            cancel: cancel.clone(),
        };
        if !cancel.is_empty() {
            terminal = Some(Stop::Cancelled);
        } else if now >= until {
            terminal.get_or_insert(Stop::TimeLimit);
        } else if bounds.count == 0 {
            terminal.get_or_insert(Stop::CountLimit);
        } else if bounds.bytes == 0 {
            terminal.get_or_insert(Stop::ByteLimit);
        }
        if let Some(stop) = terminal {
            finding.stop = stop;
        } else {
            let mut probe = Probe {
                finding: &mut finding,
                search: search.as_deref_mut(),
                index,
                bounds,
                property: limits.property.as_deref(),
                emit: &mut deliver,
            };
            let result = probe.notify(false).and_then(|()| inspect(&mut probe));
            let stop = result.unwrap_or_else(std::convert::identity);
            probe.finding.stop = stop;
            probe.finding.coverage = match (stop, probe.finding.inspected) {
                (Stop::EmptyPage, 0) => Coverage::Empty,
                (Stop::EmptyPage | Stop::SequenceEnd, _) => Coverage::Complete,
                (Stop::SourceError, 0) => Coverage::Unavailable,
                _ => Coverage::Incomplete,
            };
            if matches!(stop, Stop::Cancelled | Stop::OutputError)
                || (stop == Stop::TimeLimit && Instant::now() >= until)
            {
                terminal = Some(stop);
            } else if let Err(error) = probe.notify(true) {
                terminal = Some(error);
            }
        }
        report.inspected += finding.inspected;
        report.body_bytes += finding.body_bytes;
        report.sources.push(finding);
    }
    Ok(report)
}
