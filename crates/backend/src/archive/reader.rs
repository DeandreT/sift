//! Bounded, read-only sequence traversal. No file, settlement or display state.

use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, at, bounded, select_biased};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    BackendHandle, Command, InspectedBody, InspectedMessage, MessageSource, RouteConnection,
};

pub const MAX_COUNT: u32 = 100_000;
pub const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub const PAGE_SIZE: u32 = 16;
pub const PAGE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stop {
    EmptyPage,
    SequenceEnd,
    CountLimit,
    ByteLimit,
    TimeLimit,
    Cancelled,
    SourceError,
    InvalidPage,
    UnsupportedBody,
    OutputError,
    InvalidCheckpoint,
    InvalidLimits,
}

impl Stop {
    pub fn label(self) -> &'static str {
        match self {
            Self::EmptyPage => "End of available rows (empty page)",
            Self::SequenceEnd => "End of sequence range",
            Self::CountLimit => "Partial: message limit reached",
            Self::ByteLimit => "Partial: original body byte limit reached",
            Self::TimeLimit => "Partial: deadline reached",
            Self::Cancelled => "Partial: cancelled",
            Self::SourceError => "Source unavailable or changed; check access and connection",
            Self::InvalidPage => "Invalid page: unordered, duplicate or unexpected rows",
            Self::UnsupportedBody => "Original data unavailable or message exceeds 32 MiB",
            Self::OutputError => "Cannot write archive; check folder, free space and permissions",
            Self::InvalidCheckpoint => "Archive busy, damaged or different source, scope or format",
            Self::InvalidLimits => "Invalid archive limits or starting sequence",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Bounds {
    pub count: u32,
    pub bytes: u64,
    pub until: Instant,
    pub cancel: Receiver<()>,
}

impl Bounds {
    pub(super) fn validate(&self) -> Result<(), Stop> {
        if !(1..=MAX_COUNT).contains(&self.count)
            || !(1..=MAX_BYTES).contains(&self.bytes)
            || self.until.saturating_duration_since(Instant::now()) > Duration::from_hours(1)
        {
            return Err(Stop::InvalidLimits);
        }
        self.check()
    }

    pub fn check(&self) -> Result<(), Stop> {
        if !self.cancel.is_empty() {
            Err(Stop::Cancelled)
        } else if Instant::now() >= self.until {
            Err(Stop::TimeLimit)
        } else {
            Ok(())
        }
    }

    pub fn wait<T>(&self, rx: &Receiver<T>) -> Result<T, Stop> {
        select_biased! {
            recv(self.cancel) -> _ => Err(Stop::Cancelled),
            recv(at(self.until)) -> _ => Err(Stop::TimeLimit),
            recv(rx) -> page => page.map_err(|_| Stop::SourceError),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Page {
    pub from: i64,
    pub count: u32,
}

pub type Rows = Result<Vec<InspectedMessage>, Stop>;

/// One private command channel per capture, never shared with interactive Peek.
#[derive(Debug)]
pub struct ReadSession {
    pub(crate) route: RouteConnection,
    pub(crate) source: MessageSource,
    pub(crate) namespace_host: String,
    pub(crate) metadata_only: bool,
    pub(crate) until: Instant,
    pub(crate) cancelled: CancellationToken,
    pub(crate) requests: mpsc::Receiver<(Page, crossbeam_channel::Sender<Rows>)>,
}

/// Lazily open after checkpoint verification. Dropping the reader also stops
/// the async worker during connection setup, link attach or a stalled page.
pub fn peeker<'a>(
    handle: &'a BackendHandle,
    route: RouteConnection,
    source: &'a super::Source,
    bounds: &'a Bounds,
) -> impl FnMut(Page) -> Rows + 'a {
    page_reader(
        handle,
        route,
        &source.source,
        &source.namespace_host,
        bounds,
        false,
    )
}

pub(crate) fn page_reader<'a>(
    handle: &'a BackendHandle,
    route: RouteConnection,
    source: &MessageSource,
    host: &str,
    bounds: &'a Bounds,
    metadata_only: bool,
) -> impl FnMut(Page) -> Rows + use<'a> {
    let (send, requests) = mpsc::channel(1);
    let cancelled = CancellationToken::new();
    let guard = cancelled.clone().drop_guard();
    let mut session = Some(ReadSession {
        route,
        source: source.clone(),
        namespace_host: host.to_owned(),
        metadata_only,
        until: bounds.until,
        cancelled: cancelled.clone(),
        requests,
    });
    move |page| {
        let _keep_alive = &guard;
        bounds.validate()?;
        if !(1..=PAGE_SIZE).contains(&page.count) || page.from < 0 {
            return Err(Stop::InvalidLimits);
        }
        let (reply, rx) = bounded(1);
        send.try_send((page, reply))
            .map_err(|_| Stop::SourceError)?;
        if let Some(session) = session.take()
            && !handle.try_send(Command::OpenArchive(session))
        {
            return Err(Stop::SourceError);
        }
        match bounds.wait(&rx) {
            Ok(rows) => rows,
            Err(stop) => {
                cancelled.cancel();
                Err(stop)
            }
        }
    }
}

pub(super) fn original(row: &InspectedMessage) -> Result<&[u8], Stop> {
    match &row.body {
        InspectedBody::Empty => Ok(&[]),
        InspectedBody::Data {
            payload: Some(bytes),
            size_bytes,
            ..
        } if bytes.len() == *size_bytes && bytes.len() <= PAGE_BYTES => Ok(bytes),
        _ => Err(Stop::UnsupportedBody),
    }
}

/// Commit a validated prefix at a time. Short nonempty pages always advance.
pub fn scan(
    bounds: &Bounds,
    start: Option<i64>,
    read: impl FnMut(Page) -> Rows,
    visit: impl FnMut(&[InspectedMessage], u64) -> Result<(), Stop>,
) -> Result<Stop, Stop> {
    scan_sized(bounds, start, read, visit, |row| Ok(original(row)?.len()))
}

pub(crate) fn scan_sized(
    bounds: &Bounds,
    start: Option<i64>,
    mut read: impl FnMut(Page) -> Rows,
    mut visit: impl FnMut(&[InspectedMessage], u64) -> Result<(), Stop>,
    size_of: impl Fn(&InspectedMessage) -> Result<usize, Stop>,
) -> Result<Stop, Stop> {
    bounds.validate()?;
    if start.is_some_and(|cursor| cursor < 0) {
        return Err(Stop::InvalidLimits);
    }
    let mut next = start;
    let mut remaining = bounds.count;
    let mut budget = bounds.bytes;
    while let Some(from) = next {
        bounds.check()?;
        if remaining == 0 {
            return Ok(Stop::CountLimit);
        }
        if budget == 0 {
            return Ok(Stop::ByteLimit);
        }
        let count = remaining.min(PAGE_SIZE);
        let rows = read(Page { from, count })?;
        bounds.check()?;
        if rows.is_empty() {
            return Ok(Stop::EmptyPage);
        }
        if rows.len() > count as usize {
            return Err(Stop::InvalidPage);
        }
        // Validate the entire page before committing even a partial prefix.
        for row in &rows {
            let seq = row.metadata.sequence_number;
            if next.is_none_or(|cursor| seq < cursor) {
                return Err(Stop::InvalidPage);
            }
            next = seq.checked_add(1);
        }
        let before = budget;
        for (index, row) in rows.iter().enumerate() {
            let result = if budget == 0 {
                Ok(Stop::ByteLimit)
            } else {
                match size_of(row) {
                    Ok(size) if size as u64 <= budget => {
                        budget -= size as u64;
                        remaining -= 1;
                        continue;
                    }
                    Ok(_) => Ok(Stop::ByteLimit),
                    Err(stop) => Err(stop),
                }
            };
            if index > 0 {
                visit(&rows[..index], before - budget)?;
            }
            return result;
        }
        visit(&rows, before - budget)?;
    }
    Ok(Stop::SequenceEnd)
}
