//! A pinned snapshot has a bounded footprint and survives message-list refresh.

use std::{borrow::Cow, collections::BTreeMap, ops::Range};

use sift_core::body::{
    BodyFormat, DecodedBody, JsonPreviewError, MAX_INLINE_TEXT_BYTES, bounded_json,
};
use sift_core::message::SiftMessage;
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

use super::{
    payload_find::{Find, Hit},
    syntax::{self, SyntaxLanguage, SyntaxPalette, TokenKind},
    theme,
};

const MAX_DIFF_LINES: usize = 512;
const MAX_DIFF_BODY_BYTES: usize = 64 * 1024 * 1024;
const DIFF_BODY_LIMIT: &str = "body exceeds the 64 MiB per-message comparison limit";
const DIFF_CONTEXT_BYTES: usize = 96;
const MAX_CUSTOM_PROPERTIES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Change {
    Context,
    Removed,
    Added,
}

impl Change {
    fn color(self, ui: &egui::Ui) -> egui::Color32 {
        let palette = SyntaxPalette::new(theme::current(ui.ctx()).palette());
        match self {
            Self::Context => ui.visuals().weak_text_color(),
            Self::Removed => palette.diff_removed,
            Self::Added => palette.diff_added,
        }
    }

    const fn prefix_kind(self) -> TokenKind {
        match self {
            Self::Context => TokenKind::Comment,
            Self::Removed => TokenKind::DiffRemoved,
            Self::Added => TokenKind::DiffAdded,
        }
    }

    const fn background(self, palette: SyntaxPalette) -> Option<egui::Color32> {
        match self {
            Self::Context => None,
            Self::Removed => Some(palette.diff_removed_bg),
            Self::Added => Some(palette.diff_added_bg),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Line {
    change: Change,
    prefix_bytes: usize,
    text: String,
}

impl Line {
    fn new(change: Change, text: &str) -> Self {
        let prefix = match change {
            Change::Context => "  ",
            Change::Removed => "− ",
            Change::Added => "+ ",
        };
        Self {
            change,
            prefix_bytes: prefix.len(),
            text: format!("{prefix}{text}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Field {
    System(&'static str),
    Custom(String),
}

type Metadata = BTreeMap<Field, String>;

#[derive(Debug)]
pub(super) struct Snapshot {
    body: Result<String, &'static str>,
    format: BodyFormat,
    declares_json: bool,
    language: SyntaxLanguage,
    metadata: Option<Metadata>,
}

impl Snapshot {
    pub fn new(message: &SiftMessage) -> Self {
        let body = diff_source(&message.body);
        let language = body.as_deref().map_or(SyntaxLanguage::Plain, |text| {
            syntax::detect_language(
                Some(message.body.format),
                message.content_type.as_deref(),
                text,
            )
        });
        Self {
            body: body.map(Cow::into_owned),
            format: message.body.format,
            declares_json: declares_json(message.content_type.as_deref()),
            language,
            metadata: metadata(message),
        }
    }
}

fn diff_source(body: &DecodedBody) -> Result<Cow<'_, str>, &'static str> {
    if !body.gzipped && body.size() > MAX_DIFF_BODY_BYTES {
        return Err(DIFF_BODY_LIMIT);
    }
    match body.complete_source_text() {
        Ok(Some(text)) if text.len() <= MAX_DIFF_BODY_BYTES => Ok(text),
        Ok(Some(_)) | Err(JsonPreviewError::TooLarge) => Err(DIFF_BODY_LIMIT),
        Ok(None) if body.format == BodyFormat::Empty => Ok(Cow::Borrowed("")),
        Ok(None) => Err("body is binary"),
        Err(_) => Err("body could not be fully decoded"),
    }
}

fn inline_text(
    text: &str,
    format: BodyFormat,
    declares_json: bool,
) -> Result<Option<Cow<'_, str>>, &'static str> {
    let formatted = if format == BodyFormat::Json || declares_json {
        match bounded_json(text) {
            Ok(value) => Cow::Owned(format!("{value:#}")),
            Err(JsonPreviewError::TooComplex | JsonPreviewError::TooLarge) => return Ok(None),
            Err(error) => return Err(error.label()),
        }
    } else if format == BodyFormat::Xml {
        sift_core::body::pretty_xml(text).map_or(Cow::Borrowed(text), Cow::Owned)
    } else {
        Cow::Borrowed(text)
    };
    Ok((formatted.len() <= MAX_INLINE_TEXT_BYTES
        && formatted.split('\n').take(MAX_DIFF_LINES + 1).count() <= MAX_DIFF_LINES)
        .then_some(formatted))
}

fn declares_json(content_type: Option<&str>) -> bool {
    media_type(content_type).is_some_and(|media| {
        media.eq_ignore_ascii_case("application/json")
            || media.to_ascii_lowercase().ends_with("+json")
    })
}

fn media_type(content_type: Option<&str>) -> Option<&str> {
    content_type
        .and_then(|kind| kind.split(';').next())
        .map(str::trim)
}

pub(super) fn expects_json(text: &str, content_type: Option<&str>) -> bool {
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

pub(super) fn timestamp(value: OffsetDateTime) -> String {
    let value = value.to_offset(UtcOffset::UTC);
    value.format(&Rfc3339).unwrap_or_else(|_| value.to_string())
}

fn metadata(m: &SiftMessage) -> Option<Metadata> {
    if m.application_properties.len() > MAX_CUSTOM_PROPERTIES {
        return None;
    }
    let text_fields = [
        ("Message id", m.message_id.as_deref()),
        ("Subject", m.subject.as_deref()),
        ("Content type", m.content_type.as_deref()),
        ("Correlation id", m.correlation_id.as_deref()),
        ("Session id", m.session_id.as_deref()),
        ("Partition key", m.partition_key.as_deref()),
        ("To", m.to.as_deref()),
        ("Reply to", m.reply_to.as_deref()),
        ("Reply-to session", m.reply_to_session_id.as_deref()),
        ("DLQ source", m.dead_letter_source.as_deref()),
        ("DLQ reason", m.dead_letter_reason.as_deref()),
        (
            "DLQ description",
            m.dead_letter_error_description.as_deref(),
        ),
    ];
    let mut bytes = text_fields
        .iter()
        .filter_map(|(_, value)| *value)
        .map(str::len)
        .sum::<usize>();
    if bytes > MAX_INLINE_TEXT_BYTES {
        return None;
    }
    let mut fields = Metadata::new();
    for (label, value) in text_fields {
        if let Some(value) = value {
            fields.insert(Field::System(label), value.to_owned());
        }
    }
    for (label, value) in [
        ("Sequence number", Some(m.sequence_number.to_string())),
        ("State", Some(m.state.label().to_owned())),
        ("Enqueued", m.enqueued_time.map(timestamp)),
        ("Scheduled", m.scheduled_enqueue_time.map(timestamp)),
        (
            "Enqueued sequence number",
            m.enqueued_sequence_number.map(|value| value.to_string()),
        ),
        ("Expires", m.expires_at.map(timestamp)),
        ("Time to live", m.time_to_live.map(|ttl| format!("{ttl:?}"))),
        (
            "Delivery count",
            m.delivery_count.map(|count| count.to_string()),
        ),
    ] {
        if let Some(value) = value {
            fields.insert(Field::System(label), value);
        }
    }
    for (key, value) in &m.application_properties {
        if bytes + key.len() + value.stored_len() > MAX_INLINE_TEXT_BYTES {
            return None;
        }
        let typed = format!("{}: {}", value.kind().label(), value.text());
        bytes += key.len() + typed.len();
        if bytes > MAX_INLINE_TEXT_BYTES {
            return None;
        }
        fields.insert(Field::Custom(key.clone()), typed);
    }
    Some(fields)
}

#[derive(Debug, PartialEq, Eq)]
struct FieldDiff {
    field: Field,
    before: Option<String>,
    after: Option<String>,
}

fn metadata_changes(before: &Metadata, after: &Metadata) -> Vec<FieldDiff> {
    let mut changes: Vec<_> = before
        .keys()
        .chain(after.keys().filter(|key| !before.contains_key(*key)))
        .filter_map(|key| {
            let old = before.get(key);
            let new = after.get(key);
            (old != new).then(|| FieldDiff {
                field: key.clone(),
                before: old.cloned(),
                after: new.cloned(),
            })
        })
        .collect();
    changes.sort_by(|a, b| a.field.cmp(&b.field));
    changes
}

fn line_diff(before: &str, after: &str) -> Vec<Line> {
    if before == after {
        return Vec::new();
    }
    let old: Vec<_> = before.split('\n').collect();
    let new: Vec<_> = after.split('\n').collect();
    let stride = new.len() + 1;
    // A bounded longest-common-subsequence table keeps insertions and removals
    // aligned even when earlier lines shift. Both inputs have <= 512 lines.
    let mut lcs = vec![0_u16; (old.len() + 1) * stride];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            lcs[i * stride + j] = if old[i] == new[j] {
                1 + lcs[(i + 1) * stride + j + 1]
            } else {
                lcs[(i + 1) * stride + j].max(lcs[i * stride + j + 1])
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
    // Keep two context lines on either side of a change.
    let mut compact = Vec::new();
    let mut omitted = false;
    for (index, &(change, text)) in lines.iter().enumerate() {
        let neighbors = index.saturating_sub(2)..(index + 3).min(lines.len());
        if lines[neighbors]
            .iter()
            .all(|&(change, _)| change == Change::Context)
        {
            if !omitted {
                compact.push(Line::new(Change::Context, "…"));
            }
            omitted = true;
        } else {
            compact.push(Line::new(change, text));
            omitted = false;
        }
    }
    compact
}

// Equal chunks use slice equality, so unchanged large prefixes do not incur
// a byte-by-byte search. Only the first mismatching chunk needs that search.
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

#[derive(Debug, Default)]
struct BodyDiff {
    lines: Vec<Line>,
    groups: Vec<Range<usize>>,
    preview_offset: Option<usize>,
}

impl BodyDiff {
    fn inline(before: &str, after: &str) -> Self {
        let lines = line_diff(before, after);
        let mut groups = Vec::new();
        let mut start = 0;
        for chunk in lines.chunk_by(|left, right| {
            (left.change == Change::Context) == (right.change == Change::Context)
        }) {
            let end = start + chunk.len();
            if chunk[0].change != Change::Context {
                groups.push(start..end);
            }
            start = end;
        }
        Self {
            lines,
            groups,
            preview_offset: None,
        }
    }

    fn compare(
        baseline: &Snapshot,
        before: &str,
        selected: &SiftMessage,
        after: &str,
    ) -> Result<Self, String> {
        if before.len() <= MAX_INLINE_TEXT_BYTES && after.len() <= MAX_INLINE_TEXT_BYTES {
            let old = inline_text(before, baseline.format, baseline.declares_json)
                .map_err(|reason| format!("Pinned message: {reason}"))?;
            let new = inline_text(
                after,
                selected.body.format,
                declares_json(selected.content_type.as_deref()),
            )
            .map_err(|reason| format!("Selected message: {reason}"))?;
            if let (Some(old), Some(new)) = (old, new) {
                return Ok(Self::inline(&old, &new));
            }
        }

        let Some(offset) = first_different_byte(before.as_bytes(), after.as_bytes()) else {
            return Ok(Self::default());
        };
        Ok(Self {
            lines: vec![
                Line::new(Change::Removed, &context_at(before, offset)),
                Line::new(Change::Added, &context_at(after, offset)),
            ],
            groups: Vec::new(),
            preview_offset: Some(offset),
        })
    }
}

#[derive(Debug)]
pub(super) enum ChangeTarget<'a> {
    Body(&'a Range<usize>),
    Property(usize),
}

#[derive(Debug)]
pub(super) struct Diff {
    body: Result<BodyDiff, String>,
    language: SyntaxLanguage,
    metadata: Option<Vec<FieldDiff>>,
}

impl Diff {
    pub(super) fn appearance_sample() -> Self {
        Self {
            body: Ok(BodyDiff::inline(
                r#"{"queue": "orders"}"#,
                r#"{"queue": "orders-dlq"}"#,
            )),
            language: SyntaxLanguage::Json,
            metadata: None,
        }
    }

    pub fn new(baseline: &Snapshot, selected: &SiftMessage) -> Self {
        // The pinned snapshot owns its input; the selected body is borrowed
        // while comparing. Only the bounded results are cached by the inspector.
        let selected_body = diff_source(&selected.body);
        let selected_language = selected_body
            .as_deref()
            .map_or(SyntaxLanguage::Plain, |text| {
                syntax::detect_language(
                    Some(selected.body.format),
                    selected.content_type.as_deref(),
                    text,
                )
            });
        let language = if selected_language == SyntaxLanguage::Plain {
            baseline.language
        } else {
            selected_language
        };
        let body = match (&baseline.body, &selected_body) {
            (Ok(before), Ok(after)) => BodyDiff::compare(baseline, before, selected, after),
            (Err(before), Err(after)) if before == after => Err(format!("Both messages: {before}")),
            (Err(reason), _) => Err(format!("Pinned message: {reason}")),
            (_, Err(reason)) => Err(format!("Selected message: {reason}")),
        };
        let metadata = baseline
            .metadata
            .as_ref()
            .and_then(|before| metadata(selected).map(|after| metadata_changes(before, &after)));
        Self {
            body,
            language,
            metadata,
        }
    }

    pub fn scan(&self, find: &mut Find) {
        let lines = self
            .body
            .as_ref()
            .map_or(&[][..], |body| body.lines.as_slice());
        find.scan_regions(lines.len(), |i| Cow::Borrowed(&lines[i].text));
    }

    fn body_groups(&self) -> &[Range<usize>] {
        self.body
            .as_ref()
            .map_or(&[], |body| body.groups.as_slice())
    }

    pub(super) fn change_count(&self) -> usize {
        self.body_groups().len() + self.metadata.as_ref().map_or(0, Vec::len)
    }

    pub(super) fn change_target(&self, index: usize) -> Option<ChangeTarget<'_>> {
        let groups = self.body_groups();
        if let Some(group) = groups.get(index) {
            Some(ChangeTarget::Body(group))
        } else if index < self.change_count() {
            Some(ChangeTarget::Property(index - groups.len()))
        } else {
            None
        }
    }

    pub(super) fn change_controls(&self, ui: &mut egui::Ui, index: &mut usize) -> bool {
        let count = self.change_count();
        if count == 0 {
            return false;
        }
        let complete = self
            .body
            .as_ref()
            .is_ok_and(|body| body.preview_offset.is_none())
            && self.metadata.is_some();
        let before = *index;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(*index > 0, egui::Button::new("Prev change"))
                .clicked()
            {
                *index -= 1;
            }
            let kind = match self.change_target(*index) {
                Some(ChangeTarget::Body(_)) => "Body",
                Some(ChangeTarget::Property(_)) => "Property",
                None => return,
            };
            let number = *index + 1;
            if complete {
                ui.label(format!("Change {number} of {count} · {kind}"));
            } else {
                ui.label(format!("{kind} change {number} of {count}"));
            }
            if ui
                .add_enabled(*index + 1 < count, egui::Button::new("Next change"))
                .clicked()
            {
                *index += 1;
            }
        });
        before != *index
    }

    pub fn show_body(
        &self,
        ui: &mut egui::Ui,
        find: &Find,
        jump: Option<&Hit>,
        reset_scroll: bool,
        focus: Option<(&Range<usize>, bool)>,
    ) {
        ui.horizontal_wrapped(|ui| {
            ui.weak("Original bodies").on_hover_text(
                "Compare uses the original payloads, independent of the Base64 view. Large text \
                 is compared without formatting; gzip offsets refer to the decompressed text.",
            );
            if self.body.as_ref().is_ok_and(|body| !body.lines.is_empty()) {
                ui.separator();
                ui.colored_label(Change::Removed.color(ui), "− Pinned");
                ui.colored_label(Change::Added.color(ui), "+ Selected");
            }
        });
        match &self.body {
            Ok(body) if body.lines.is_empty() => {
                ui.label("No payload changes.")
                    .on_hover_text("No differences in the compared representation.");
            }
            Ok(body) => {
                if let Some(offset) = body.preview_offset {
                    ui.label(format!(
                        "Payloads differ at byte {}. Partial preview: first difference only. \
                         Find searches this preview; use Text or Hex to inspect the full body.",
                        offset + 1
                    ));
                }
                let palette = SyntaxPalette::new(theme::current(ui.ctx()).palette());
                let mut scroll = egui::ScrollArea::vertical().id_salt("payload-diff-scroll");
                if reset_scroll {
                    scroll = scroll.vertical_scroll_offset(0.0);
                }
                scroll.show(ui, |ui| {
                    let width = ui.available_width();
                    for (i, line) in body.lines.iter().enumerate() {
                        let job = syntax::highlight_diff_line(
                            ui,
                            &line.text,
                            line.prefix_bytes,
                            line.change.prefix_kind(),
                            line.change.background(palette),
                            self.language,
                            find,
                            i,
                            width,
                        );
                        let response = if let Some(hit) = jump.filter(|hit| hit.region == i) {
                            let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
                            let cursor = egui::text::CCursor::new(
                                line.text[..hit.bytes.start].chars().count(),
                            );
                            let rect = galley.pos_from_cursor(cursor);
                            let response = ui.add(egui::Label::new(galley).selectable(true));
                            ui.scroll_to_rect_animation(
                                rect.translate(response.rect.min.to_vec2()),
                                Some(egui::Align::Center),
                                egui::style::ScrollAnimation::none(),
                            );
                            response
                        } else {
                            ui.add(egui::Label::new(job).selectable(true).wrap())
                        };
                        if let Some((group, scroll)) = focus.filter(|(group, _)| group.contains(&i))
                        {
                            mark_change(ui, response.rect);
                            if scroll && i == group.start {
                                response.scroll_to_me_animation(
                                    Some(egui::Align::TOP),
                                    egui::style::ScrollAnimation::none(),
                                );
                            }
                        }
                    }
                });
            }
            Err(reason) => {
                ui.label(format!(
                    "Payload diff unavailable — {reason}. Use Text or Hex to inspect it."
                ));
            }
        }
    }

    pub fn show_metadata(&self, ui: &mut egui::Ui, focus: Option<(usize, bool)>) {
        ui.strong("Metadata changes");
        let Some(changes) = &self.metadata else {
            ui.label("Metadata exceeds the comparison limit.");
            return;
        };
        if changes.is_empty() {
            ui.label("No metadata changes.");
        }
        for (index, difference) in changes.iter().enumerate() {
            ui.separator();
            let row = ui.scope(|ui| {
                match &difference.field {
                    Field::System(label) => ui.strong(*label),
                    Field::Custom(key) => ui.strong(format!("Custom · {key}")),
                };
                for (prefix, change, value) in [
                    ("−", Change::Removed, &difference.before),
                    ("+", Change::Added, &difference.after),
                ] {
                    let label = match value.as_deref() {
                        None => "(absent)",
                        Some("") => "(empty)",
                        Some(v) => v,
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("{prefix} {label}"))
                                .monospace()
                                .color(change.color(ui)),
                        )
                        .wrap(),
                    );
                }
            });
            if let Some((_, scroll)) = focus.filter(|(selected, _)| *selected == index) {
                mark_change(ui, row.response.rect);
                if scroll {
                    row.response.scroll_to_me_animation(
                        Some(egui::Align::TOP),
                        egui::style::ScrollAnimation::none(),
                    );
                }
            }
        }
    }
}

fn mark_change(ui: &egui::Ui, rect: egui::Rect) {
    ui.painter().vline(
        rect.left(),
        rect.y_range(),
        egui::Stroke::new(2.0, ui.visuals().selection.stroke.color),
    );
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
        let body = sift_core::body::decode(encoder.finish().expect("gzip trailer"));
        assert!(body.size() > MAX_DIFF_BODY_BYTES);
        assert_eq!(
            diff_source(&body).expect("complete gzip text fits").len(),
            MAX_DIFF_BODY_BYTES
        );
    }

    #[test]
    fn diff_preserves_alignment_and_direction() {
        assert_eq!(
            line_diff("head\nsame\nold\nend", "head\ninserted\nsame\nnew\nend"),
            [
                Line::new(Change::Context, "head"),
                Line::new(Change::Added, "inserted"),
                Line::new(Change::Context, "same"),
                Line::new(Change::Removed, "old"),
                Line::new(Change::Added, "new"),
                Line::new(Change::Context, "end"),
            ],
        );
        assert_eq!(line_diff("unchanged", "unchanged"), Vec::<Line>::new());
    }

    #[test]
    fn json_diff_preserves_large_numeric_ids_and_plain_log_prefixes() {
        let source = |text: &str, content_type| {
            let body = sift_core::body::decode(text.as_bytes().to_vec());
            let text = diff_source(&body)?;
            inline_text(&text, body.format, declares_json(content_type))
                .map(|value| value.expect("fits inline diff").into_owned())
        };
        let pinned = source(r#"{"id":184467440737095516160}"#, None).expect("JSON diff source");
        let selected = source(r#"{"id":184467440737095516161}"#, None).expect("JSON diff source");
        assert!(line_diff(&pinned, &selected).iter().any(|line| {
            line.change == Change::Added && line.text.contains("184467440737095516161")
        }));

        let log = "[INFO] order accepted";
        assert_eq!(source(log, None), Ok(log.to_owned()));
        assert_eq!(
            source(log, Some("text/plain; charset=utf-8")),
            Ok(log.to_owned())
        );
        assert_eq!(
            source(log, Some("application/json")),
            Err("body is not valid JSON")
        );
        let timestamped = "[2026-12-09 18:00:00] order accepted";
        assert_eq!(source(timestamped, None), Ok(timestamped.to_owned()));
    }

    #[test]
    fn preview_limits_keep_utf8_context_and_detect_append_after_a_matching_chunk() {
        let rows = "row\n".repeat(MAX_DIFF_LINES);
        assert!(
            inline_text(&rows, BodyFormat::Text, false)
                .expect("plain text")
                .is_none()
        );

        let prefix = "é".repeat(4 * 1024);
        let extended = format!("{prefix}🚀");
        let offset =
            first_different_byte(prefix.as_bytes(), extended.as_bytes()).expect("appended bytes");
        assert_eq!(offset, prefix.len());
        assert!(context_at(&prefix, offset).ends_with("(end of body)"));
        assert!(context_at(&extended, offset).contains('🚀'));

        let suffix = format!("{prefix}ê");
        let extended = format!("{prefix}é");
        let offset =
            first_different_byte(suffix.as_bytes(), extended.as_bytes()).expect("changed bytes");
        assert_eq!(offset, prefix.len() + 1);
        assert!(context_at(&suffix, offset).contains('ê'));
        assert!(context_at(&extended, offset).contains('é'));
    }

    #[test]
    fn timestamp_diff_values_keep_subsecond_precision() {
        let start = time::macros::datetime!(2026-12-09 18:00:00.001 UTC);
        assert_eq!(timestamp(start), "2026-12-09T18:00:00.001Z");
        assert_ne!(
            timestamp(start),
            timestamp(start + time::Duration::milliseconds(1))
        );
    }

    #[test]
    fn metadata_distinguishes_different_empty_and_missing_values() {
        let region = Field::Custom("region".into());
        let subject = Field::System("Subject");
        let before = Metadata::from([
            (region.clone(), "west".into()),
            (subject.clone(), "s".into()),
        ]);
        let after = Metadata::from([(region.clone(), String::new())]);
        assert_eq!(
            metadata_changes(&before, &after),
            [
                FieldDiff {
                    field: subject,
                    before: Some("s".into()),
                    after: None
                },
                FieldDiff {
                    field: region,
                    before: Some("west".into()),
                    after: Some(String::new())
                },
            ]
        );
    }
}
