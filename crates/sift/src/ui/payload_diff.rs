//! A pinned snapshot has a bounded footprint and survives message-list refresh.

use std::{borrow::Cow, collections::BTreeMap};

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
    language: SyntaxLanguage,
    metadata: Option<Metadata>,
}

impl Snapshot {
    pub fn new(message: &SiftMessage) -> Self {
        let body = diff_text(&message.body, message.content_type.as_deref());
        let language = body.as_deref().map_or(SyntaxLanguage::Plain, |text| {
            syntax::detect_language(
                Some(message.body.format),
                message.content_type.as_deref(),
                text,
            )
        });
        Self {
            body,
            language,
            metadata: metadata(message),
        }
    }
}

fn diff_text(body: &DecodedBody, content_type: Option<&str>) -> Result<String, &'static str> {
    let text = body
        .bounded_source_text()
        .map_err(JsonPreviewError::label)?;
    let text = match text {
        Some(text) => text,
        None if body.format == BodyFormat::Empty => Cow::Borrowed(""),
        None => return Err("body is binary"),
    };
    let formatted = if body.format == BodyFormat::Json || declares_json(content_type) {
        let value = bounded_json(&text).map_err(JsonPreviewError::label)?;
        format!("{value:#}")
    } else if body.format == BodyFormat::Xml {
        sift_core::body::pretty_xml(&text).unwrap_or_else(|_| text.into_owned())
    } else {
        text.into_owned()
    };
    if formatted.len() > MAX_INLINE_TEXT_BYTES || formatted.split('\n').count() > MAX_DIFF_LINES {
        return Err("body exceeds the diff display limit");
    }
    Ok(formatted)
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

#[derive(Debug)]
pub(super) struct Diff {
    body: Result<Vec<Line>, String>,
    language: SyntaxLanguage,
    metadata: Option<Vec<FieldDiff>>,
}

impl Diff {
    pub(super) fn appearance_sample() -> Self {
        Self {
            body: Ok(line_diff(
                r#"{"queue": "orders"}"#,
                r#"{"queue": "orders-dlq"}"#,
            )),
            language: SyntaxLanguage::Json,
            metadata: None,
        }
    }

    pub fn new(baseline: &Snapshot, selected: &SiftMessage) -> Self {
        let selected = Snapshot::new(selected);
        let language = if selected.language == SyntaxLanguage::Plain {
            baseline.language
        } else {
            selected.language
        };
        let body = match (&baseline.body, &selected.body) {
            (Ok(before), Ok(after)) => Ok(line_diff(before, after)),
            (Err(before), Err(after)) if before == after => Err(format!("Both messages: {before}")),
            (Err(reason), _) => Err(format!("Pinned message: {reason}")),
            (_, Err(reason)) => Err(format!("Selected message: {reason}")),
        };
        let metadata = baseline
            .metadata
            .as_ref()
            .zip(selected.metadata.as_ref())
            .map(|(before, after)| metadata_changes(before, after));
        Self {
            body,
            language,
            metadata,
        }
    }

    pub fn scan(&self, find: &mut Find) {
        let lines = self.body.as_deref().unwrap_or_default();
        find.scan_regions(lines.len(), |i| Cow::Borrowed(&lines[i].text));
    }

    pub fn show_body(
        &self,
        ui: &mut egui::Ui,
        find: &Find,
        jump: Option<&Hit>,
        reset_scroll: bool,
    ) {
        ui.horizontal_wrapped(|ui| {
            ui.weak("Original bodies").on_hover_text(
                "Compare uses the original payloads, independent of the Base64 view.",
            );
            if self.body.as_ref().is_ok_and(|lines| !lines.is_empty()) {
                ui.separator();
                ui.colored_label(Change::Removed.color(ui), "− Pinned");
                ui.colored_label(Change::Added.color(ui), "+ Selected");
            }
        });
        match &self.body {
            Ok(lines) if lines.is_empty() => {
                ui.label("No payload changes.");
            }
            Ok(lines) => {
                let palette = SyntaxPalette::new(theme::current(ui.ctx()).palette());
                let mut scroll = egui::ScrollArea::vertical().id_salt("payload-diff-scroll");
                if reset_scroll {
                    scroll = scroll.vertical_scroll_offset(0.0);
                }
                scroll.show(ui, |ui| {
                    let width = ui.available_width();
                    for (i, line) in lines.iter().enumerate() {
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
                        if let Some(hit) = jump.filter(|hit| hit.region == i) {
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
                        } else {
                            ui.add(egui::Label::new(job).selectable(true).wrap());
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

    pub fn show_metadata(&self, ui: &mut egui::Ui) {
        ui.strong("Metadata changes");
        let Some(changes) = &self.metadata else {
            ui.label("Metadata exceeds the comparison limit.");
            return;
        };
        if changes.is_empty() {
            ui.label("No metadata changes.");
        }
        for difference in changes {
            ui.separator();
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            diff_text(&body, content_type)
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
