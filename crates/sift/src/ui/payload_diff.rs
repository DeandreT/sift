//! A pinned snapshot has a bounded footprint and survives message-list refresh.

use std::{borrow::Cow, collections::BTreeMap};

use sift_core::body::{BodyFormat, MAX_INLINE_TEXT_BYTES, bounded_json};
use sift_core::message::SiftMessage;

use super::{
    messages_view::format_time,
    payload_find::{Find, Hit},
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
        match self {
            Self::Context => ui.visuals().weak_text_color(),
            Self::Removed => ui.visuals().error_fg_color,
            Self::Added if ui.visuals().dark_mode => egui::Color32::from_rgb(117, 216, 155),
            Self::Added => egui::Color32::from_rgb(15, 114, 68),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Line {
    change: Change,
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
    metadata: Option<Metadata>,
}

impl Snapshot {
    pub fn new(message: &SiftMessage) -> Self {
        Self {
            body: diff_text(message),
            metadata: metadata(message),
        }
    }
}

fn diff_text(message: &SiftMessage) -> Result<String, &'static str> {
    let body = &message.body;
    if body.size() > MAX_INLINE_TEXT_BYTES {
        return Err("body exceeds 32 KiB");
    }
    let text = body.raw_text().unwrap_or_default();
    if text.len() > MAX_INLINE_TEXT_BYTES {
        return Err("body exceeds 32 KiB");
    }
    if body.text.is_none() && body.format != BodyFormat::Empty {
        return Err("body is binary");
    }
    let json_content_type = message.content_type.as_deref().is_some_and(|content_type| {
        let media = content_type.split(';').next().unwrap_or_default().trim();
        media.eq_ignore_ascii_case("application/json")
            || media.to_ascii_lowercase().ends_with("+json")
    });
    let formatted = if body.format == BodyFormat::Json
        || text.trim_start().starts_with(['{', '['])
        || json_content_type
    {
        let value = bounded_json(text).map_err(sift_core::body::JsonPreviewError::label)?;
        format!("{value:#}")
    } else {
        text.to_owned()
    };
    if formatted.len() > MAX_INLINE_TEXT_BYTES || formatted.split('\n').count() > MAX_DIFF_LINES {
        return Err("body exceeds the diff display limit");
    }
    Ok(formatted)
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
        ("To", m.to.as_deref()),
        ("Reply to", m.reply_to.as_deref()),
        ("DLQ source", m.dead_letter_source.as_deref()),
        ("DLQ reason", m.dead_letter_reason.as_deref()),
        (
            "DLQ description",
            m.dead_letter_error_description.as_deref(),
        ),
    ];
    let bytes = text_fields
        .iter()
        .filter_map(|(_, value)| *value)
        .map(str::len)
        .chain(
            m.application_properties
                .iter()
                .map(|(key, value)| key.len() + value.len()),
        )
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
        ("Enqueued", m.enqueued_time.map(format_time)),
        ("Expires", m.expires_at.map(format_time)),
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
        fields.insert(Field::Custom(key.clone()), value.clone());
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
    metadata: Option<Vec<FieldDiff>>,
}

impl Diff {
    pub fn new(baseline: &Snapshot, selected: &SiftMessage) -> Self {
        let selected = Snapshot::new(selected);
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
        Self { body, metadata }
    }

    pub fn scan(&self, find: &mut Find) {
        let lines = self.body.as_deref().unwrap_or_default();
        find.scan_regions(lines.len(), |i| Cow::Borrowed(&lines[i].text));
    }

    pub fn show_body(&self, ui: &mut egui::Ui, find: &Find, jump: Option<Hit>, reset_scroll: bool) {
        match &self.body {
            Ok(lines) if lines.is_empty() => {
                ui.label("No payload changes.");
            }
            Ok(lines) => {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(Change::Removed.color(ui), "− Pinned");
                    ui.colored_label(Change::Added.color(ui), "+ Selected");
                });
                let mut scroll = egui::ScrollArea::vertical().id_salt("payload-diff-scroll");
                if reset_scroll {
                    scroll = scroll.vertical_scroll_offset(0.0);
                }
                scroll.show(ui, |ui| {
                    for (i, line) in lines.iter().enumerate() {
                        let job = find.layout(ui, &line.text, i, 0, line.change.color(ui));
                        let response = ui.add(egui::Label::new(job).selectable(true).wrap());
                        if jump.as_ref().is_some_and(|hit| hit.region == i) {
                            response.scroll_to_me(Some(egui::Align::Center));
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
        assert!(line_diff("unchanged", "unchanged").is_empty());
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
