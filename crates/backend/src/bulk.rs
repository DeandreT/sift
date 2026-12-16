//! Offline advanced publishing. Only validated, frozen frames cross into the worker.
mod files;
mod journal;
#[cfg(test)]
pub(crate) mod tests;

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, Write};
use std::path::Path;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sift_core::config::NamespaceProfile;
use sift_core::message::{OutboundMessage, PropertyValue};
use sift_core::message_file::MessageFile;
use sift_core::send_preset::{Destination, Generated, Named, Preset, payload_draft};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::EntityPath;
pub use journal::{Job, Monitor, Report, StopReason};

pub type Result<T> = std::result::Result<T, &'static str>;
const IO: &str = "Cannot read manifest or freeze reviewed messages.";
const CHANGED: &str = "Review expired or changed. Preview again.";
const MAX_FRAME: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Limits {
    pub records: usize,
    pub bytes: usize,
    pub in_flight: usize,
    pub workers: usize,
    pub timeout_ms: u64,
    pub independent: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            records: 10_000,
            bytes: 256 * 1024,
            in_flight: 1024 * 1024,
            workers: 1,
            timeout_ms: 15_000,
            independent: false,
        }
    }
}

impl Limits {
    fn validate(self) -> Result<()> {
        if !(1..=50_000).contains(&self.records)
            || !(1..=256 * 1024).contains(&self.bytes)
            || !(1..=16 * 1024 * 1024).contains(&self.in_flight)
            || !(1..=8).contains(&self.workers)
            || !(1..=120_000).contains(&self.timeout_ms)
        {
            return Err("Invalid advanced bulk limits.");
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    version: u8,
    presets: Vec<Named<Preset>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    id: String,
    alias: String,
    body: Body,
    sha256: Option<String>,
    message_id: Option<String>,
    correlation_id: Option<String>,
    session_id: Option<String>,
    subject: Option<String>,
    content_type: Option<String>,
    #[serde(default)]
    properties: Vec<(String, Named<PropertyValue>)>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Body {
    Utf8(String),
    Base64(String),
    File(String),
}

#[derive(Clone, Debug, Serialize)]
pub struct Row {
    pub line: usize,
    pub id: Option<String>,
    pub destination: Option<String>,
    pub message_id: Option<String>,
    pub correlation_id: Option<String>,
    pub error: Option<&'static str>,
    pub bytes: usize,
    #[serde(skip)]
    pub(crate) target: usize,
    #[serde(skip)]
    digest: [u8; 32],
}

#[derive(Debug, Serialize)]
pub struct Group {
    pub destination: String,
    pub count: usize,
    #[serde(skip)]
    pub(crate) path: EntityPath,
    #[serde(skip)]
    pub(crate) missing_session: bool,
}

pub struct Plan {
    profile: NamespaceProfile,
    pub(crate) limits: Limits,
    pub(crate) groups: Vec<Group>,
    pub(crate) rows: Vec<Row>,
    spool: File,
    token: String,
    issued: i64,
}

impl std::fmt::Debug for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Plan")
            .field("records", &self.rows.len())
            .field("groups", &self.groups.len())
            .finish_non_exhaustive()
    }
}

impl Plan {
    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    pub fn targets(&self) -> impl Iterator<Item = &EntityPath> {
        self.groups.iter().map(|g| &g.path)
    }

    pub fn ready(&self) -> bool {
        !self.groups.is_empty()
            && (self.limits.independent || self.rows.iter().all(|row| row.error.is_none()))
    }

    pub fn expires_at(&self) -> i64 {
        self.issued + 1800
    }

    pub fn current(&self) -> bool {
        (0..=1800).contains(&(OffsetDateTime::now_utc().unix_timestamp() - self.issued))
    }

    pub(crate) fn thaw(&mut self, index: usize) -> Result<OutboundMessage> {
        let row = &self.rows[index];
        let mut frame = vec![0; row.bytes];
        self.spool.read_exact(&mut frame).map_err(|_| IO)?;
        if <[u8; 32]>::from(Sha256::digest(&frame)) != row.digest {
            return Err(CHANGED);
        }
        serde_json::from_slice::<MessageFile>(&frame)
            .map_err(|_| IO)?
            .to_outbound()
            .map_err(|_| IO)
    }
}

struct Review<'a> {
    seed: Uuid,
    now: OffsetDateTime,
    presets: BTreeMap<String, Preset>,
    seen: HashSet<String>,
    root: Option<files::Root>,
    hash: Sha256,
    plan: &'a mut Plan,
}

/// Recreate dynamic defaults from a random job nonce, never from the payload alone.
fn defaults(seed: Uuid, now: OffsetDateTime, line: usize) -> Generated {
    let mut hash = Sha256::new();
    hash.update(seed.as_bytes());
    hash.update((line as u64).to_be_bytes());
    let bytes = hash.finalize();
    let mut id = [0; 16];
    let mut entropy = [0; 10];
    id.copy_from_slice(&bytes[..16]);
    entropy.copy_from_slice(&bytes[16..26]);
    Generated {
        now,
        uuid: uuid::Builder::from_random_bytes(id).into_uuid(),
        entropy,
    }
}

fn route(dest: &Destination) -> (String, EntityPath) {
    match dest {
        Destination::Queue(n) => (format!("queue:{n}"), EntityPath::Queue(n.clone())),
        Destination::Topic(n) => (format!("topic:{n}"), EntityPath::Topic(n.clone())),
    }
}

impl Review<'_> {
    fn resolve(&mut self, line: &[u8], row: &mut Row) -> Result<(EntityPath, OutboundMessage)> {
        let Named(record) = serde_json::from_slice::<Named<Record>>(line)
            .map_err(|_| "invalid_record")?;
        if record.id.is_empty()
            || record.id.len() > 96
            || !record
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err("invalid_id");
        }
        row.id = Some(record.id.clone());
        let unique = self.seen.insert(record.id);
        let preset = self.presets.get(&record.alias).ok_or("unknown_alias")?;
        let (name, path) = route(preset.destination());
        row.destination = Some(name);
        if !unique {
            return Err("duplicate_id");
        }
        let profile = &self.plan.profile;
        let scope = preset.destination().scope();
        if [&profile.data_scope, &profile.sas_credential_scope]
            .into_iter()
            .flatten()
            .any(|s| s != &scope)
        {
            return Err("outside_scope");
        }
        let limit = self.plan.limits.bytes;
        let (bytes, filename) = match record.body {
            Body::Utf8(text) => (text.into_bytes(), None),
            Body::Base64(s) => (STANDARD.decode(s).map_err(|_| "invalid_base64")?, None),
            Body::File(name) => {
                let root = self.root.as_ref().ok_or("root_required")?;
                (root.read(&name, limit).ok_or("invalid_file")?, Some(name))
            }
        };
        if bytes.len() > limit {
            return Err("body_limit");
        }
        let digest = Sha256::digest(&bytes);
        self.hash.update(digest);
        if record
            .sha256
            .is_some_and(|s| !s.eq_ignore_ascii_case(&format!("{digest:x}")))
        {
            return Err("hash_mismatch");
        }
        let mut draft = payload_draft(bytes);
        draft.message_id = record.message_id;
        draft.correlation_id = record.correlation_id;
        draft.session_id = record.session_id;
        draft.subject = record.subject;
        draft.content_type = record.content_type.or(draft.content_type);
        draft.application_properties = record
            .properties
            .into_iter()
            .map(|(name, Named(value))| (name, value))
            .collect();
        let generated = defaults(self.seed, self.now, row.line);
        let fallback = generated.uuid;
        let mut message = preset
            .resolve_at(
                profile.id,
                profile.environment,
                filename.as_deref(),
                draft,
                generated,
            )
            .map_err(|_| "preset_conflict")?
            .message;
        message
            .message_id
            .get_or_insert_with(|| fallback.to_string());
        crate::validate_publish_message(&message).map_err(|_| "invalid_message")?;
        row.message_id.clone_from(&message.message_id);
        row.correlation_id.clone_from(&message.correlation_id);
        Ok((path, message))
    }

    fn freeze(&mut self, row: &mut Row, line: &[u8]) -> Result<()> {
        let (path, message) = self.resolve(line, row)?;
        let frame = serde_json::to_vec(&MessageFile::from_outbound(&message)).map_err(|_| IO)?;
        if frame.len() > MAX_FRAME || frame.len() > self.plan.limits.in_flight {
            return Err("frame_limit");
        }
        let groups = &mut self.plan.groups;
        let index = groups
            .iter()
            .position(|g| g.path == path)
            .unwrap_or_else(|| {
                groups.push(Group {
                    destination: row.destination.clone().unwrap_or_default(),
                    count: 0,
                    path,
                    missing_session: false,
                });
                groups.len() - 1
            });
        groups[index].count += 1;
        groups[index].missing_session |= message.session_id.is_none();
        row.target = index;
        row.bytes = frame.len();
        row.digest = Sha256::digest(&frame).into();
        self.plan.spool.write_all(&frame).map_err(|_| IO)
    }

    fn consume(&mut self, reader: &mut impl BufRead, stop: &impl Fn() -> bool) -> Result<()> {
        let mut line = Vec::new();
        loop {
            if stop() {
                return Err("Review cancelled.");
            }
            line.clear();
            let read = reader
                .by_ref()
                .take(MAX_FRAME as u64 + 1)
                .read_until(b'\n', &mut line)
                .map_err(|_| IO)?;
            if read == 0 {
                return Ok(());
            }
            if self.plan.rows.len() == self.plan.limits.records {
                return Err("Record limit exceeded. No partial job created.");
            }
            let mut row = Row {
                line: self.plan.rows.len() + 2,
                id: None,
                destination: None,
                message_id: None,
                correlation_id: None,
                error: None,
                bytes: 0,
                target: 0,
                digest: [0; 32],
            };
            self.hash.update(Sha256::digest(&line));
            if read > MAX_FRAME {
                while !line.ends_with(b"\n") {
                    line.clear();
                    if stop() {
                        return Err("Review cancelled.");
                    }
                    if reader
                        .by_ref()
                        .take(65536)
                        .read_until(b'\n', &mut line)
                        .map_err(|_| IO)?
                        == 0
                    {
                        break;
                    }
                    self.hash.update(Sha256::digest(&line));
                }
                row.error = Some("line_limit");
            } else if let Err(error) = self.freeze(&mut row, &line) {
                if error == IO {
                    return Err(IO);
                }
                row.error = Some(error);
            }
            self.hash.update(row.digest);
            self.hash.update(row.error.unwrap_or("ok"));
            self.plan.rows.push(row);
        }
    }
}

/// Hash the exact input, selected profile, policy, external bytes and frozen output.
pub fn review(
    profile: &NamespaceProfile,
    manifest: &Path,
    root: Option<&Path>,
    limits: Limits,
    expected: Option<&str>,
    stop: impl Fn() -> bool,
) -> Result<Plan> {
    limits.validate()?;
    let (seed, issued) = if let Some(token) = expected {
        let mut parts = token.split(':');
        let seed = parts.next().ok_or(CHANGED)?.parse().map_err(|_| CHANGED)?;
        let issued = parts.next().ok_or(CHANGED)?.parse().map_err(|_| CHANGED)?;
        (seed, issued)
    } else {
        (Uuid::new_v4(), OffsetDateTime::now_utc().unix_timestamp())
    };
    let now = OffsetDateTime::from_unix_timestamp(issued).map_err(|_| CHANGED)?;
    let mut plan = Plan {
        profile: profile.clone(),
        limits,
        groups: Vec::new(),
        rows: Vec::new(),
        spool: tempfile::tempfile().map_err(|_| IO)?,
        token: String::new(),
        issued,
    };
    if !plan.current() {
        return Err(CHANGED);
    }
    let mut reader = BufReader::new(File::open(manifest).map_err(|_| IO)?);
    let mut header = Vec::new();
    reader
        .by_ref()
        .take(65537)
        .read_until(b'\n', &mut header)
        .map_err(|_| IO)?;
    let invalid = "Expected a v1 header with 1–32 distinct presets for this profile.";
    if header.len() > 65536 {
        return Err(invalid);
    }
    let Named(parsed) = serde_json::from_slice::<Named<Header>>(&header).map_err(|_| invalid)?;
    if parsed.version != 1 || !(1..=32).contains(&parsed.presets.len()) {
        return Err(invalid);
    }
    let mut presets = BTreeMap::new();
    for Named(preset) in parsed.presets {
        preset.validate().map_err(|_| invalid)?;
        preset
            .check_profile(profile.id, profile.environment)
            .map_err(|_| invalid)?;
        if presets.insert(preset.alias().to_owned(), preset).is_some() {
            return Err(invalid);
        }
    }
    let mut hash = Sha256::new();
    hash.update(serde_json::to_vec(&(profile, limits, seed, issued)).map_err(|_| IO)?);
    hash.update(Sha256::digest(header));
    let mut review = Review {
        seed,
        now,
        presets,
        seen: HashSet::new(),
        root: root.map(files::Root::open).transpose().map_err(|_| IO)?,
        hash,
        plan: &mut plan,
    };
    review.consume(&mut reader, &stop)?;
    let digest = review.hash.finalize();
    plan.token = format!("{seed}:{issued}:{digest:x}");
    if expected.is_some_and(|token| token != plan.token) {
        return Err(CHANGED);
    }
    plan.spool.rewind().map_err(|_| IO)?;
    Ok(plan)
}
