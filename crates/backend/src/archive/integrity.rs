//! Record proofs bind the exact bytes written to their archive, segment,
//! sequence and framing. Verification streams the original files, including
//! JSONL newlines, without parsing or inflating payloads on resume.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::reader::{Bounds, PAGE_BYTES, Stop};
use super::{Checkpoint, Format, Header, output};

const INVALID: Stop = Stop::InvalidCheckpoint;
const MAX_RECORD: u64 = 128 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Proof {
    body_bytes: u64,
    record_bytes: u64,
    sha256: String,
}

impl Proof {
    fn prefix(&self, header: &Header, segment: Uuid, sequence: i64) -> Result<Sha256, Stop> {
        let mut hash = Sha256::new();
        hash.update(serde_json::to_vec(header).map_err(output)?);
        hash.update(segment.as_bytes());
        hash.update(sequence.to_be_bytes());
        hash.update(self.body_bytes.to_be_bytes());
        hash.update(self.record_bytes.to_be_bytes());
        Ok(hash)
    }

    pub(super) fn new(
        header: &Header,
        segment: Uuid,
        sequence: i64,
        record: &[u8],
        body: &[u8],
    ) -> Result<Self, Stop> {
        let mut proof = Self {
            body_bytes: body.len() as u64,
            record_bytes: record.len() as u64,
            sha256: String::new(),
        };
        if proof.record_bytes > MAX_RECORD {
            return Err(Stop::UnsupportedBody);
        }
        let mut hash = proof.prefix(header, segment, sequence)?;
        hash.update(record);
        if header.source.format == Format::Pairs {
            hash.update(body);
        }
        proof.sha256 = format!("{:x}", hash.finalize());
        Ok(proof)
    }
}

fn regular(path: &Path) -> Result<File, Stop> {
    if !path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        return Err(INVALID);
    }
    File::open(path).map_err(|_| INVALID)
}

fn feed(file: &mut File, mut bytes: u64, hash: &mut Sha256, bounds: &Bounds) -> Result<(), Stop> {
    let mut buffer = [0_u8; 8192];
    while bytes != 0 {
        bounds.check()?;
        let n = usize::try_from(bytes.min(buffer.len() as u64)).map_err(|_| INVALID)?;
        file.read_exact(&mut buffer[..n]).map_err(|_| INVALID)?;
        hash.update(&buffer[..n]);
        bytes -= n as u64;
    }
    Ok(())
}

fn end(file: &mut File) -> Result<(), Stop> {
    if file.read(&mut [0]).map_err(|_| INVALID)? != 0 {
        return Err(INVALID);
    }
    Ok(())
}

pub(super) fn verify(
    folder: &Path,
    header: &Header,
    page: &Checkpoint,
    bounds: &Bounds,
) -> Result<(), Stop> {
    if page.proofs.len() != page.sequences.len() {
        return Err(INVALID);
    }
    let mut lines = match header.source.format {
        Format::Pairs => None,
        Format::Jsonl => Some(regular(&folder.join("messages.jsonl"))?),
    };
    let mut next = page.before.next;
    let mut bytes = 0_u64;
    for (&seq, proof) in page.sequences.iter().zip(&page.proofs) {
        bounds.check()?;
        let valid_size = (1..=MAX_RECORD).contains(&proof.record_bytes);
        if next.is_none_or(|cursor| seq < cursor) || !valid_size {
            return Err(INVALID);
        }
        next = seq.checked_add(1);
        bytes = bytes.checked_add(proof.body_bytes).ok_or(INVALID)?;
        if bytes > PAGE_BYTES as u64 {
            return Err(INVALID);
        }
        let mut hash = proof.prefix(header, page.segment, seq)?;
        if let Some(file) = &mut lines {
            feed(file, proof.record_bytes, &mut hash, bounds)?;
        } else {
            let mut record = regular(&folder.join(format!("{seq}.json")))?;
            let mut body = regular(&folder.join(format!("{seq}.bin")))?;
            feed(&mut record, proof.record_bytes, &mut hash, bounds)?;
            end(&mut record)?;
            feed(&mut body, proof.body_bytes, &mut hash, bounds)?;
            end(&mut body)?;
        }
        if format!("{:x}", hash.finalize()) != proof.sha256 {
            return Err(INVALID);
        }
    }
    if let Some(mut file) = lines {
        end(&mut file)?;
    }
    let total = page.after.body_bytes.checked_sub(page.before.body_bytes);
    if next != page.after.next || total != Some(bytes) {
        return Err(INVALID);
    }
    Ok(())
}
