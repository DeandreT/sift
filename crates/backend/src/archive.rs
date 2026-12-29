//! Append-only archives. Each checkpoint publishes one fully synced segment.
//! The only broker operation used by the page reader is inspection.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use sift_core::body::{BodyFormat, DecodedBody};
use sift_core::message::SiftMessage;
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::{InspectedBody, InspectedMessage, MessageSource, NamespaceId};

mod integrity;
pub mod reader;
use integrity::Proof;
use reader::{Bounds, Page, Rows, Stop, original};

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Pairs,
    Jsonl,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Peek,
    Loaded(String),
    Filtered(String),
    Selected(String),
}

/// Bind a loaded-row checkpoint to the exact ordered set of sequences.
pub fn selection_id(sequences: impl Iterator<Item = i64>) -> String {
    let mut hash = Sha256::new();
    for seq in sequences {
        hash.update(seq.to_be_bytes());
    }
    format!("{:x}", hash.finalize())
}

/// Accept only a bare Service Bus host from the connected transport. Never
/// expand short display names or persist an endpoint URL or connection string.
pub fn namespace_host(host: &str) -> Option<String> {
    sift_core::connection::AzureCloud::from_host(host).map(|_| host.to_ascii_lowercase())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub profile: NamespaceId,
    pub namespace_host: String,
    pub source: MessageSource,
    pub scope: Scope,
    pub format: Format,
    pub start: i64,
}

/// Never treat a rendered AMQP value as an empty message or copy a delivery token.
pub fn loaded(mut row: SiftMessage) -> Result<InspectedMessage, Stop> {
    if row.body.format == BodyFormat::AmqpValue {
        return Err(Stop::UnsupportedBody);
    }
    let body = std::mem::replace(&mut row.body, DecodedBody::empty());
    row.lock_token = None;
    row.locked_until = None;
    let ids = row.broker_ids.take().unwrap_or_default();
    Ok(InspectedMessage {
        data_digest: None,
        metadata: row,
        typed_message_id: ids.message,
        typed_correlation_id: ids.correlation,
        body: InspectedBody::Data {
            size_bytes: body.bytes.len(),
            gzip_header: body.bytes.starts_with(&[0x1f, 0x8b]),
            payload: Some(body.bytes),
        },
    })
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Progress {
    pub pages: u64,
    pub messages: u64,
    pub body_bytes: u64,
    pub next: Option<i64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Report {
    pub progress: Progress,
    pub stop: Stop,
}

#[derive(Deserialize)]
struct ManifestSummary {
    archive: Uuid,
    source: Source,
    result: Report,
}

#[derive(Serialize, Deserialize)]
struct Header {
    version: u8,
    id: Uuid,
    source: Source,
}

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    archive: Uuid,
    segment: Uuid,
    before: Progress,
    after: Progress,
    sequences: Vec<i64>,
    proofs: Vec<Proof>,
}

fn output<T>(_: T) -> Stop {
    Stop::OutputError
}

fn publish(root: &Path, name: &str, value: &impl Serialize) -> Result<(), Stop> {
    let mut temp = NamedTempFile::new_in(root).map_err(output)?;
    serde_json::to_writer(&mut temp, value).map_err(output)?;
    temp.as_file().sync_all().map_err(output)?;
    temp.persist_noclobber(root.join(name)).map_err(output)?;
    Ok(())
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, Stop> {
    let meta = path
        .symlink_metadata()
        .map_err(|_| Stop::InvalidCheckpoint)?;
    if !meta.is_file() || meta.len() > 64 * 1024 {
        return Err(Stop::InvalidCheckpoint);
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(65_536).read_to_end(&mut bytes))
        .map_err(|_| Stop::InvalidCheckpoint)?;
    serde_json::from_slice(&bytes).map_err(|_| Stop::InvalidCheckpoint)
}

fn checkpoint_name(index: u64) -> String {
    format!("checkpoint-{index:08}.json")
}

struct Archive<'a> {
    root: &'a Path,
    header: Header,
    progress: Progress,
    _lock: File,
}

impl<'a> Archive<'a> {
    fn open(root: &'a Path, source: &Source, resume: bool, bounds: &Bounds) -> Result<Self, Stop> {
        bounds.validate()?;
        let host = &source.namespace_host;
        if namespace_host(host).as_ref() != Some(host) {
            return Err(Stop::SourceError);
        }
        if source.start < 0 {
            return Err(Stop::InvalidLimits);
        }
        if !resume {
            let mut directory = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                directory.mode(0o700);
            }
            directory.recursive(false).create(root).map_err(output)?;
            let header = Header {
                version: 1,
                id: Uuid::new_v4(),
                source: source.clone(),
            };
            publish(root, "source.json", &header)?;
        }
        let path = root.join("source.json");
        if !root.symlink_metadata().is_ok_and(|meta| meta.is_dir())
            || !path.symlink_metadata().is_ok_and(|meta| meta.is_file())
        {
            return Err(Stop::InvalidCheckpoint);
        }
        let lock = File::options()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|_| Stop::InvalidCheckpoint)?;
        // Read via this handle too: Windows file locks exclude other readers.
        lock.try_lock().map_err(|_| Stop::InvalidCheckpoint)?;
        if lock.metadata().map_err(output)?.len() > 65_536 {
            return Err(Stop::InvalidCheckpoint);
        }
        let header: Header =
            serde_json::from_reader((&lock).take(65_536)).map_err(|_| Stop::InvalidCheckpoint)?;
        if header.version != 1 || &header.source != source {
            return Err(Stop::InvalidCheckpoint);
        }
        let mut archive = Self {
            root,
            header,
            progress: Progress {
                next: Some(source.start),
                ..Progress::default()
            },
            _lock: lock,
        };
        if resume {
            archive.restore(bounds)?;
        }
        Ok(archive)
    }

    fn restore(&mut self, bounds: &Bounds) -> Result<(), Stop> {
        let mut pages = 0;
        let mut published = 0;
        let mut segments = std::collections::HashSet::new();
        for entry in self.root.read_dir().map_err(output)? {
            bounds.check()?;
            let entry = entry.map_err(output)?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("checkpoint-") {
                pages += 1;
            } else if name.to_string_lossy().starts_with("manifest-") {
                let manifest: ManifestSummary = read_json(&entry.path())?;
                if manifest.archive != self.header.id || manifest.source != self.header.source {
                    return Err(Stop::InvalidCheckpoint);
                }
                published = published.max(manifest.result.progress.pages);
            }
        }
        if pages < published {
            return Err(Stop::InvalidCheckpoint);
        }
        for index in 1..=pages {
            bounds.check()?;
            let page: Checkpoint = read_json(&self.root.join(checkpoint_name(index)))?;
            let folder = self.root.join(page.segment.to_string());
            if page.archive != self.header.id
                || page.before != self.progress
                || page.after.pages != index
                || page.sequences.is_empty()
                || page.sequences.len() > reader::PAGE_SIZE as usize
                || page.after.messages != page.before.messages + page.sequences.len() as u64
                || page.after.body_bytes < page.before.body_bytes
                || !folder.symlink_metadata().is_ok_and(|meta| meta.is_dir())
            {
                return Err(Stop::InvalidCheckpoint);
            }
            if !segments.insert(page.segment) {
                return Err(Stop::InvalidCheckpoint);
            }
            integrity::verify(&folder, &self.header, &page, bounds)?;
            self.progress = page.after;
        }
        Ok(())
    }

    fn commit(
        &mut self,
        rows: &[InspectedMessage],
        bytes: u64,
        bounds: &Bounds,
    ) -> Result<(), Stop> {
        bounds.check()?;
        let segment = Uuid::new_v4();
        let folder = self.root.join(segment.to_string());
        fs::create_dir(&folder).map_err(output)?;
        let mut lines = match self.header.source.format {
            Format::Pairs => None,
            Format::Jsonl => Some(File::create_new(folder.join("messages.jsonl")).map_err(output)?),
        };
        let mut proofs = Vec::with_capacity(rows.len());
        for row in rows {
            bounds.check()?;
            let writer = lines.as_mut().map(|file| file as &mut dyn Write);
            proofs.push(write_row(&folder, writer, &self.header, segment, row)?);
        }
        if let Some(file) = lines {
            file.sync_all().map_err(output)?;
        }
        bounds.check()?;
        let last = rows
            .last()
            .ok_or(Stop::InvalidPage)?
            .metadata
            .sequence_number;
        let after = Progress {
            pages: self.progress.pages + 1,
            messages: self.progress.messages + rows.len() as u64,
            body_bytes: self
                .progress
                .body_bytes
                .checked_add(bytes)
                .ok_or(Stop::InvalidCheckpoint)?,
            next: last.checked_add(1),
        };
        let checkpoint = Checkpoint {
            archive: self.header.id,
            segment,
            before: self.progress,
            after,
            sequences: rows
                .iter()
                .map(|row| row.metadata.sequence_number)
                .collect(),
            proofs,
        };
        publish(self.root, &checkpoint_name(after.pages), &checkpoint)?;
        self.progress = after;
        Ok(())
    }
}

fn write_row(
    folder: &Path,
    lines: Option<&mut dyn Write>,
    header: &Header,
    segment: Uuid,
    row: &InspectedMessage,
) -> Result<Proof, Stop> {
    let source = &header.source;
    let bytes = original(row)?;
    let m = &row.metadata;
    let seq = m.sequence_number;
    let timestamp = |t: time::OffsetDateTime| t.unix_timestamp_nanos().to_string();
    let mut record = json!({
        "version": 1, "source": source, "sequence": seq, "state": m.state.label(),
        "message_id": m.message_id, "correlation_id": m.correlation_id,
        "typed_message_id": row.typed_message_id, "typed_correlation_id": row.typed_correlation_id,
        "subject": m.subject, "content_type": m.content_type, "session_id": m.session_id,
        "partition_key": m.partition_key, "reply_to_session_id": m.reply_to_session_id,
        "to": m.to, "reply_to": m.reply_to, "delivery_count": m.delivery_count,
        "enqueued_sequence": m.enqueued_sequence_number,
        "enqueued_unix_ns": m.enqueued_time.map(timestamp),
        "scheduled_unix_ns": m.scheduled_enqueue_time.map(timestamp),
        "expires_unix_ns": m.expires_at.map(timestamp),
        "ttl_ns": m.time_to_live.map(|ttl| ttl.as_nanos().to_string()),
        "dead_letter": {"source": m.dead_letter_source, "reason": m.dead_letter_reason,
            "description": m.dead_letter_error_description},
        "application_properties": m.application_properties,
        "body_bytes": bytes.len(), "sha256": format!("{:x}", Sha256::digest(bytes)),
        "gzip_header": bytes.starts_with(&[0x1f, 0x8b]),
    });
    if let Some(file) = lines {
        record["body_base64"] = STANDARD.encode(bytes).into();
        let mut line = serde_json::to_vec(&record).map_err(output)?;
        line.push(b'\n');
        file.write_all(&line).map_err(output)?;
        return Proof::new(header, segment, seq, &line, bytes);
    }
    let name = format!("{seq}.bin");
    let mut file = File::create_new(folder.join(&name)).map_err(output)?;
    file.write_all(bytes).map_err(output)?;
    file.sync_all().map_err(output)?;
    record["body_file"] = name.into();
    publish(folder, &format!("{seq}.json"), &record)?;
    let metadata = serde_json::to_vec(&record).map_err(output)?;
    Proof::new(header, segment, seq, &metadata, bytes)
}

/// Limits apply to newly committed rows. Previous segments are never edited.
pub fn capture(
    root: &Path,
    source: Source,
    resume: bool,
    bounds: &Bounds,
    read: impl FnMut(Page) -> Rows,
    mut progress: impl FnMut(Progress) -> Result<(), Stop>,
) -> Result<Report, Stop> {
    let mut archive = Archive::open(root, &source, resume, bounds)?;
    let before = archive.progress;
    let result = progress(before).and_then(|()| {
        reader::scan(bounds, before.next, read, |rows, bytes| {
            archive.commit(rows, bytes, bounds)?;
            progress(archive.progress)
        })
    });
    let report = Report {
        progress: archive.progress,
        stop: result.unwrap_or_else(std::convert::identity),
    };
    let manifest = json!({
        "version": 1, "archive": archive.header.id, "source": serde_json::to_value(source).map_err(output)?,
        "before": before, "result": report,
        "finished_unix": time::OffsetDateTime::now_utc().unix_timestamp(),
        "message_limit": bounds.count, "body_byte_limit": bounds.bytes,
    });
    publish(
        root,
        &format!("manifest-{}.json", Uuid::new_v4()),
        &manifest,
    )?;
    Ok(report)
}
