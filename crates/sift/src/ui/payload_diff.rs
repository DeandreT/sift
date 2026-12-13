//! A pinned snapshot has a bounded footprint and survives message-list refresh.

use std::{borrow::Cow, collections::BTreeMap, ops::Range};

use sift_core::body::MAX_INLINE_TEXT_BYTES;
use sift_core::body_compare::{self, Source};
use sift_core::message::SiftMessage;
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

use super::{
    payload_find::{Find, Hit},
    syntax::{self, SyntaxLanguage, SyntaxPalette, TokenKind},
    theme,
};

pub(super) use sift_core::body_compare::expects_json;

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
    body: Result<Source<'static>, &'static str>,
    language: SyntaxLanguage,
    metadata: Option<Metadata>,
}

impl Snapshot {
    pub fn new(message: &SiftMessage) -> Self {
        let body = Source::new(&message.body, message.content_type.as_deref());
        let language = body.as_ref().map_or(SyntaxLanguage::Plain, |source| {
            syntax::detect_language(
                Some(message.body.format),
                message.content_type.as_deref(),
                &source.text,
            )
        });
        Self {
            body: body.map(Source::into_owned),
            language,
            metadata: metadata(message),
        }
    }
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

#[derive(Debug, Default)]
struct BodyDiff {
    lines: Vec<Line>,
    groups: Vec<Range<usize>>,
    preview_offset: Option<usize>,
}

impl From<body_compare::BodyDiff> for BodyDiff {
    fn from(body: body_compare::BodyDiff) -> Self {
        let lines: Vec<_> = body
            .lines
            .into_iter()
            .map(|line| {
                let change = match line.change {
                    body_compare::Change::Context => Change::Context,
                    body_compare::Change::Removed => Change::Removed,
                    body_compare::Change::Added => Change::Added,
                };
                Line::new(change, &line.text)
            })
            .collect();
        let mut groups = Vec::new();
        // The two context excerpts of a partial preview aren't a line diff.
        if body.preview_offset.is_none() {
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
        }
        Self {
            lines,
            groups,
            preview_offset: body.preview_offset,
        }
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
            body: Ok(BodyDiff {
                lines: vec![
                    Line::new(Change::Removed, r#"{"queue": "orders"}"#),
                    Line::new(Change::Added, r#"{"queue": "orders-dlq"}"#),
                ],
                ..BodyDiff::default()
            }),
            language: SyntaxLanguage::Json,
            metadata: None,
        }
    }

    pub fn new(baseline: &Snapshot, selected: &SiftMessage) -> Self {
        // The pinned snapshot owns its input; the selected body is borrowed
        // while comparing. Only the bounded results are cached by the inspector.
        let selected_body = Source::new(&selected.body, selected.content_type.as_deref());
        let selected_language = selected_body
            .as_ref()
            .map_or(SyntaxLanguage::Plain, |source| {
                syntax::detect_language(
                    Some(selected.body.format),
                    selected.content_type.as_deref(),
                    &source.text,
                )
            });
        let language = if selected_language == SyntaxLanguage::Plain {
            baseline.language
        } else {
            selected_language
        };
        let body = body_compare::BodyDiff::compare(
            baseline.body.as_ref().map_err(|reason| *reason),
            selected_body.as_ref().map_err(|reason| *reason),
        )
        .map(BodyDiff::from);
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
