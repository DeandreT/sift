//! Bounded, read-only sequence traversal. No file, settlement or display state.

use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, at, bounded, select_biased};
use serde::Serialize;

use crate::{
    BackendHandle, Command, InspectedBody, InspectedMessage, InspectionError, MessageSource,
    RouteConnection,
};

pub const MAX_COUNT: u32 = 100_000;
pub const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub const PAGE_SIZE: u32 = 16;
pub const PAGE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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

#[derive(Debug)]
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

/// A private reply channel keeps inspection out of the interactive Peek view.
pub fn peek(
    handle: &BackendHandle,
    route: RouteConnection,
    source: &MessageSource,
    mut page: Page,
    bounds: &Bounds,
) -> Rows {
    bounds.validate()?;
    if !(1..=PAGE_SIZE).contains(&page.count) || page.from < 0 {
        return Err(Stop::InvalidLimits);
    }
    loop {
        bounds.check()?;
        let req = handle.next_request();
        let (reply, rx) = bounded(1);
        if !handle.try_send(Command::InspectMessages {
            req,
            ns: route.ns,
            generation: route.generation,
            source: source.clone(),
            from_seq: Some(page.from),
            count: page.count,
            payload_budget: Some(PAGE_BYTES),
            reply,
        }) {
            return Err(Stop::SourceError);
        }
        let result = bounds.wait(&rx)?;
        if result.req != req
            || result.ns != route.ns
            || &result.source != source
            || result.from_seq != Some(page.from)
        {
            return Err(Stop::InvalidPage);
        }
        match result.result {
            Ok(rows) => return Ok(rows),
            Err(InspectionError::Broker(_)) => return Err(Stop::SourceError),
            Err(InspectionError::PageSizeExceeded) => return Err(Stop::InvalidPage),
            Err(InspectionError::PayloadBudgetExceeded) if page.count > 1 => page.count /= 2,
            Err(InspectionError::PayloadBudgetExceeded) => return Err(Stop::UnsupportedBody),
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
    mut read: impl FnMut(Page) -> Rows,
    mut visit: impl FnMut(&[InspectedMessage], u64) -> Result<(), Stop>,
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
        let before = budget;
        for (index, row) in rows.iter().enumerate() {
            let seq = row.metadata.sequence_number;
            if next.is_none_or(|cursor| seq < cursor) {
                return Err(Stop::InvalidPage);
            }
            let size = original(row)?.len() as u64;
            if size > budget || budget == 0 {
                if index > 0 {
                    visit(&rows[..index], before - budget)?;
                }
                return Ok(Stop::ByteLimit);
            }
            budget -= size;
            remaining -= 1;
            next = seq.checked_add(1);
        }
        visit(&rows, before - budget)?;
    }
    Ok(Stop::SequenceEnd)
}
