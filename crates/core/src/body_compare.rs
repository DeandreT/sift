//! Bounded body comparison shared by the desktop inspector and console.

use std::borrow::Cow;

use crate::body::{BodyFormat, DecodedBody, JsonPreviewError, MAX_INLINE_TEXT_BYTES, bounded_json};

/// Maximum size of the readable source of each comparison input.
pub const MAX_DIFF_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_DIFF_LINES: usize = 512;
const DIFF_CONTEXT_BYTES: usize = 96;
const DIFF_BODY_LIMIT: &str = "body exceeds the 64 MiB per-message comparison limit";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Context,
    Removed,
    Added,
}

impl Change {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Context => "context",
            Self::Removed => "removed",
            Self::Added => "added",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub change: Change,
    pub text: String,
}

impl DiffLine {
    fn new(change: Change, text: &str) -> Self {
        Self {
            change,
            text: text.to_owned(),
        }
    }
}

#[derive(Debug)]
pub struct Source<'a> {
    pub text: Cow<'a, str>,
    format: BodyFormat,
    declares_json: bool,
}

impl<'a> Source<'a> {
    pub fn new(body: &'a DecodedBody, content_type: Option<&str>) -> Result<Self, &'static str> {
        if !body.gzipped && body.size() > MAX_DIFF_BODY_BYTES {
            return Err(DIFF_BODY_LIMIT);
        }
        let text = match body.complete_source_text() {
            Ok(Some(text)) if text.len() <= MAX_DIFF_BODY_BYTES => text,
            Ok(Some(_)) | Err(JsonPreviewError::TooLarge) => return Err(DIFF_BODY_LIMIT),
            Ok(None) if body.format == BodyFormat::Empty => Cow::Borrowed(""),
            Ok(None) => return Err("body is binary"),
            Err(_) => return Err("body could not be fully decoded"),
        };
        Ok(Self {
            text,
            format: body.format,
            declares_json: declares_json(content_type),
        })
    }

    #[must_use]
    pub fn into_owned(self) -> Source<'static> {
        Source {
            text: Cow::Owned(self.text.into_owned()),
            format: self.format,
            declares_json: self.declares_json,
        }
    }

    fn inline_text(&self) -> Result<Option<Cow<'_, str>>, &'static str> {
        let text = self.text.as_ref();
        let formatted = if self.format == BodyFormat::Json || self.declares_json {
            match bounded_json(text) {
                Ok(value) => Cow::Owned(format!("{value:#}")),
                Err(JsonPreviewError::TooComplex | JsonPreviewError::TooLarge) => return Ok(None),
                Err(error) => return Err(error.label()),
            }
        } else if self.format == BodyFormat::Xml {
            crate::body::pretty_xml(text).map_or(Cow::Borrowed(text), Cow::Owned)
        } else {
            Cow::Borrowed(text)
        };
        Ok((formatted.len() <= MAX_INLINE_TEXT_BYTES
            && formatted.split('\n').take(MAX_DIFF_LINES + 1).count() <= MAX_DIFF_LINES)
            .then_some(formatted))
    }
}

fn media_type(content_type: Option<&str>) -> Option<&str> {
    content_type
        .and_then(|kind| kind.split(';').next())
        .map(str::trim)
}

fn declares_json(content_type: Option<&str>) -> bool {
    media_type(content_type).is_some_and(|media| {
        media.eq_ignore_ascii_case("application/json")
            || media.to_ascii_lowercase().ends_with("+json")
    })
}

#[must_use]
pub fn expects_json(text: &str, content_type: Option<&str>) -> bool {
    if declares_json(content_type) {
        return true;
    }
    if media_type(content_type).is_some_and(|media| media.eq_ignore_ascii_case("text/plain")) {
        return false;
    }
    let text = text.trim_start_matches('\u{feff}').trim_start();
    if let Some(array) = text.strip_prefix('[') {
        // Plain log lines often start with a bracketed level such as [INFO].
        let array = array.trim_start();
        return array.is_empty()
            || array.starts_with(|c: char| {
                c.is_ascii_digit() || matches!(c, '{' | '[' | ']' | '"' | '-')
            })
            || ["true", "false", "null"]
                .iter()
                .any(|prefix| array.starts_with(prefix));
    }
    text.starts_with('{')
}

#[derive(Debug, Default)]
pub struct BodyDiff {
    pub lines: Vec<DiffLine>,
    /// Zero-based offset in the decoded source when only first-difference context is shown.
    pub preview_offset: Option<usize>,
}

impl BodyDiff {
    /// Compare complete, bounded sources. UI and console use the same results
    /// even when one side uses a formatted preview and the other has no view.
    pub fn compare(
        before: Result<&Source<'_>, &'static str>,
        after: Result<&Source<'_>, &'static str>,
    ) -> Result<Self, String> {
        let (before, after) = match (before, after) {
            (Ok(before), Ok(after)) => (before, after),
            (Err(before), Err(after)) if before == after => {
                return Err(format!("Both messages: {before}"));
            }
            (Err(reason), _) => return Err(format!("Pinned message: {reason}")),
            (_, Err(reason)) => return Err(format!("Selected message: {reason}")),
        };
        if before.text.len() <= MAX_INLINE_TEXT_BYTES && after.text.len() <= MAX_INLINE_TEXT_BYTES {
            let old = before
                .inline_text()
                .map_err(|reason| format!("Pinned message: {reason}"))?;
            let new = after
                .inline_text()
                .map_err(|reason| format!("Selected message: {reason}"))?;
            if let (Some(old), Some(new)) = (old, new) {
                return Ok(Self {
                    lines: line_diff(&old, &new),
                    preview_offset: None,
                });
            }
        }

        let Some(offset) = first_different_byte(before.text.as_bytes(), after.text.as_bytes())
        else {
            return Ok(Self::default());
        };
        Ok(Self {
            lines: vec![
                DiffLine::new(Change::Removed, &context_at(&before.text, offset)),
                DiffLine::new(Change::Added, &context_at(&after.text, offset)),
            ],
            preview_offset: Some(offset),
        })
    }
}

fn line_diff(before: &str, after: &str) -> Vec<DiffLine> {
    if before == after {
        return Vec::new();
    }
    let old: Vec<_> = before.split('\n').collect();
    let new: Vec<_> = after.split('\n').collect();
    let stride = new.len() + 1;
    // Both inputs have <=512 lines. LCS keeps insertions and removals aligned.
    let mut lcs = vec![0_u16; (old.len() + 1) * stride];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            lcs[i * stride + j] = if old[i] == new[j] {
                1 + lcs[(i + 1) * stride + j + 1]
            } else {
                lcs[i * stride + j].max(lcs[i * stride + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut lines = Vec::new();
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            lines.push((Change::Context, old[i]));
            i += 1;
            j += 1;
        } else if i < old.len()
            && (j == new.len() || lcs[(i + 1) * stride + j] >= lcs[i * stride + j + 1])
        {
            lines.push((Change::Removed, old[i]));
            i += 1;
        } else {
            lines.push((Change::Added, new[j]));
            j += 1;
        }
    }
    let mut compact = Vec::new();
    let mut omitted = false;
    for (index, &(change, text)) in lines.iter().enumerate() {
        let neighbors = index.saturating_sub(2)..(index + 3).min(lines.len());
        if lines[neighbors]
            .iter()
            .all(|&(change, _)| change == Change::Context)
        {
            if !omitted {
                compact.push(DiffLine::new(Change::Context, "…"));
            }
            omitted = true;
        } else {
            compact.push(DiffLine::new(change, text));
            omitted = false;
        }
    }
    compact
}

// Compare equal chunks without a byte-by-byte search. Locate the precise byte
// only within the first mismatching chunk.
fn first_different_byte(before: &[u8], after: &[u8]) -> Option<usize> {
    const CHUNK_BYTES: usize = 8 * 1024;
    for (index, (old, new)) in before
        .chunks(CHUNK_BYTES)
        .zip(after.chunks(CHUNK_BYTES))
        .enumerate()
    {
        if old != new {
            let within = old
                .iter()
                .zip(new)
                .position(|(a, b)| a != b)
                .unwrap_or_else(|| old.len().min(new.len()));
            return Some(index * CHUNK_BYTES + within);
        }
    }
    (before.len() != after.len()).then_some(before.len().min(after.len()))
}

fn context_at(text: &str, offset: usize) -> String {
    let start = text.floor_char_boundary(offset.saturating_sub(DIFF_CONTEXT_BYTES));
    let end = text.ceil_char_boundary((offset + DIFF_CONTEXT_BYTES).min(text.len()));
    let prefix = if start == 0 { "" } else { "…" };
    let suffix = if offset == text.len() {
        " (end of body)"
    } else if end == text.len() {
        ""
    } else {
        "…"
    };
    format!("{prefix}{:?}{suffix}", &text[start..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_decoded_limit_accepts_gzip_container_overhead() {
        use std::io::Read as _;

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::none());
        std::io::copy(
            &mut std::io::repeat(b'a').take(MAX_DIFF_BODY_BYTES as u64),
            &mut encoder,
        )
        .expect("write synthetic gzip text");
        let body = crate::body::decode(encoder.finish().expect("gzip trailer"));
        assert!(body.size() > MAX_DIFF_BODY_BYTES);
        assert_eq!(
            Source::new(&body, None)
                .expect("complete gzip text fits")
                .text
                .len(),
            MAX_DIFF_BODY_BYTES
        );
    }

    #[test]
    fn diff_preserves_alignment_and_direction() {
        assert_eq!(
            line_diff("head\nsame\nold\nend", "head\ninserted\nsame\nnew\nend"),
            [
                DiffLine::new(Change::Context, "head"),
                DiffLine::new(Change::Added, "inserted"),
                DiffLine::new(Change::Context, "same"),
                DiffLine::new(Change::Removed, "old"),
                DiffLine::new(Change::Added, "new"),
                DiffLine::new(Change::Context, "end"),
            ],
        );
        assert_eq!(line_diff("unchanged", "unchanged"), Vec::<DiffLine>::new());
    }

    #[test]
    fn json_diff_preserves_large_numeric_ids_and_plain_log_prefixes() {
        let body = |text: &str| crate::body::decode(text.as_bytes().to_vec());
        let before = body(r#"{"id":184467440737095516160}"#);
        let after = body(r#"{"id":184467440737095516161}"#);
        let before = Source::new(&before, None).expect("JSON source");
        let after = Source::new(&after, None).expect("JSON source");
        let lines = BodyDiff::compare(Ok(&before), Ok(&after))
            .expect("comparison")
            .lines;
        assert!(lines.iter().any(|line| {
            line.change == Change::Added && line.text.contains("184467440737095516161")
        }));
        for text in [
            "[INFO] order accepted",
            "[2026-12-09 18:00:00] order accepted",
        ] {
            let log = body(text);
            for content_type in [None, Some("text/plain; charset=utf-8")] {
                let source = Source::new(&log, content_type).expect("plain text");
                assert_eq!(source.inline_text(), Ok(Some(Cow::Borrowed(text))));
            }
            let source = Source::new(&log, Some("application/json")).expect("text source");
            assert_eq!(source.inline_text(), Err("body is not valid JSON"));
        }
    }

    #[test]
    fn preview_limits_keep_utf8_context_and_detect_append_after_a_matching_chunk() {
        let rows = crate::body::decode("row\n".repeat(MAX_DIFF_LINES).into_bytes());
        assert!(
            Source::new(&rows, None)
                .expect("text")
                .inline_text()
                .expect("line bound")
                .is_none()
        );
        let prefix = "é".repeat(4 * 1024);
        let appended = format!("{prefix}🚀");
        let offset = first_different_byte(prefix.as_bytes(), appended.as_bytes()).expect("append");
        assert_eq!(offset, prefix.len());
        assert!(context_at(&prefix, offset).ends_with("(end of body)"));
        assert!(context_at(&appended, offset).contains('🚀'));
        let before = format!("{prefix}ê");
        let after = format!("{prefix}é");
        let offset =
            first_different_byte(before.as_bytes(), after.as_bytes()).expect("UTF-8 change");
        assert_eq!(offset, prefix.len() + 1);
        assert!(context_at(&before, offset).contains('ê'));
        assert!(context_at(&after, offset).contains('é'));
    }
}
