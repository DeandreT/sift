//! Coordinates inspector modes, search, and the application's pinned baseline.

use std::{borrow::Cow, sync::Arc};

use sift_backend::{MessageSource, NamespaceId};
use sift_core::{
    body::{BodyFormat, DecodedBody, JsonPreviewError, MAX_INLINE_TEXT_BYTES, bounded_json},
    message::SiftMessage,
};
use uuid::Uuid;

use super::{
    json_tree::JsonTree,
    payload_diff::{Diff, Snapshot},
    payload_find::Find,
    payload_text,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Text,
    Raw,
    Tree,
    Hex,
    Compare,
}

type BodyKey = (Uuid, i64, usize, usize, bool);

#[derive(Debug)]
struct Baseline {
    id: Uuid,
    ns: NamespaceId,
    source: MessageSource,
    sequence: i64,
    snapshot: Snapshot,
}

impl Baseline {
    fn same_message(&self, ns: NamespaceId, source: &MessageSource, sequence: i64) -> bool {
        self.ns == ns && self.source == *source && self.sequence == sequence
    }
}

#[derive(Debug, Default)]
pub(crate) struct PayloadInspector {
    key: Option<BodyKey>,
    preferred: Mode,
    active: Mode,
    tree: Option<Result<JsonTree, JsonPreviewError>>,
    diff: Option<(Uuid, Diff)>,
    find: Find,
    page: usize,
    reset_scroll: bool,
}

impl PayloadInspector {
    pub fn prepare(&mut self, key: BodyKey, body: &DecodedBody) {
        if self.key != Some(key) {
            self.key = Some(key);
            self.tree = Some(if body.size() > MAX_INLINE_TEXT_BYTES {
                Err(JsonPreviewError::TooLarge)
            } else {
                body.raw_text()
                    .ok_or(JsonPreviewError::Invalid)
                    .and_then(bounded_json)
                    .map(JsonTree::new)
            });
            self.diff = None;
            self.reset_view();
        }
    }

    fn reset_view(&mut self) {
        self.page = 0;
        self.find.reset();
        self.reset_scroll = true;
    }

    pub fn controls(
        &mut self,
        ui: &mut egui::Ui,
        ns: NamespaceId,
        source: &MessageSource,
        message: &SiftMessage,
        body: &DecodedBody,
    ) {
        // The pin is app-wide, including across queue/DLQ and namespace tabs.
        // Keep only one bounded snapshot per egui context, never per tab.
        let pin_id = egui::Id::new("payload-compare-baseline");
        let mut pin = ui.data(|data| data.get_temp::<Arc<Baseline>>(pin_id));
        let tree_error = self
            .tree
            .as_ref()
            .and_then(|tree| tree.as_ref().err())
            .copied();
        let raw_available = body.format == BodyFormat::Json
            && !body.gzipped
            && (1..=MAX_INLINE_TEXT_BYTES).contains(&body.size());
        let readable = body.text.is_some();
        let fallback = if readable { Mode::Text } else { Mode::Hex };
        let effective = |preferred: Mode, pinned: bool| match preferred {
            Mode::Tree if tree_error.is_some() => fallback,
            Mode::Raw if !raw_available => fallback,
            Mode::Compare if !pinned => fallback,
            Mode::Text => fallback,
            other => other,
        };
        ui.horizontal_wrapped(|ui| {
            let active = effective(self.preferred, pin.is_some());
            mode_button(
                ui,
                &mut self.preferred,
                active,
                Mode::Text,
                "Text",
                readable,
            );
            if raw_available {
                mode_button(ui, &mut self.preferred, active, Mode::Raw, "Raw", true)
                    .on_hover_text("Original JSON text");
            }
            let tree = mode_button(
                ui,
                &mut self.preferred,
                active,
                Mode::Tree,
                "Tree",
                tree_error.is_none(),
            );
            if let Some(error) = tree_error {
                tree.on_disabled_hover_text(error.label());
            }
            mode_button(ui, &mut self.preferred, active, Mode::Hex, "Hex", true);
            if pin.is_some() {
                mode_button(
                    ui,
                    &mut self.preferred,
                    active,
                    Mode::Compare,
                    "Compare",
                    true,
                );
                ui.separator();
                if ui.button("Unpin").clicked() {
                    pin = None;
                    ui.data_mut(|data| data.remove::<Arc<Baseline>>(pin_id));
                    self.preferred = Mode::Text;
                }
            } else if ui.button("Pin for compare").clicked() {
                let baseline = Arc::new(Baseline {
                    id: Uuid::new_v4(),
                    ns,
                    source: source.clone(),
                    sequence: message.sequence_number,
                    snapshot: Snapshot::new(message),
                });
                ui.data_mut(|data| data.insert_temp(pin_id, Arc::clone(&baseline)));
                pin = Some(baseline);
                self.preferred = Mode::Compare;
            }
        });

        let next = effective(self.preferred, pin.is_some());
        let pin_changed = match (&pin, &self.diff) {
            (Some(pin), Some((previous, _))) => *previous != pin.id,
            (None, Some(_)) => true,
            _ => false,
        };
        if pin_changed {
            self.diff = None;
        }
        if self.active != next || pin_changed {
            self.active = next;
            self.reset_view();
        }
        if let Some(pin) = &pin {
            let dlq = if pin.source.dead_letter { " / DLQ" } else { "" };
            ui.weak(format!(
                "Pinned: {}{} · #{}",
                pin.source.entity.name(),
                dlq,
                pin.sequence
            ));
            if self.active == Mode::Compare
                && !pin.same_message(ns, source, message.sequence_number)
                && self.diff.is_none()
            {
                self.diff = Some((pin.id, Diff::new(&pin.snapshot, message)));
            }
        }
        if self.active != Mode::Compare
            && let Some(error) = tree_error
            && (error != JsonPreviewError::Invalid
                || message
                    .content_type
                    .as_deref()
                    .is_some_and(|kind| kind.contains("json"))
                || body.text.as_deref().is_some_and(|text| {
                    sift_core::body::bounded_text(text, MAX_INLINE_TEXT_BYTES)
                        .trim_start()
                        .starts_with(['{', '['])
                }))
        {
            ui.weak(format!("Tree unavailable — {}.", error.label()));
        }
        if self.active == Mode::Compare && self.diff.is_none() {
            return;
        }
        let mode = self.active;
        let tree = &self.tree;
        let diff = &self.diff;
        self.find.controls(ui, |find| match mode {
            Mode::Text | Mode::Raw => find.scan_text(display_text(body, mode)),
            Mode::Hex => {
                find.scan_regions(payload_text::hex_page_count(&body.bytes), |i| {
                    Cow::Owned(payload_text::hex_page(&body.bytes, i))
                });
            }
            Mode::Tree => {
                if let Some(Ok(tree)) = tree {
                    tree.scan(find);
                }
            }
            Mode::Compare => {
                if let Some((_, diff)) = diff {
                    diff.scan(find);
                }
            }
        });
    }

    pub fn comparison(&self) -> Option<&Diff> {
        if self.active == Mode::Compare {
            self.diff.as_ref().map(|(_, diff)| diff)
        } else {
            None
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, body: &DecodedBody) {
        let jump = self.find.take_jump();
        let reset_scroll = std::mem::take(&mut self.reset_scroll);
        match self.active {
            Mode::Tree => {
                if let Some(Ok(tree)) = &mut self.tree {
                    tree.show(ui, &self.find, jump, reset_scroll);
                }
            }
            Mode::Compare => {
                if let Some(diff) = self.comparison() {
                    diff.show_body(ui, &self.find, jump, reset_scroll);
                } else {
                    ui.label("Select another message to compare with the pin.");
                }
            }
            Mode::Hex => payload_text::show_hex(
                ui,
                &body.bytes,
                &mut self.page,
                &self.find,
                jump,
                reset_scroll,
            ),
            Mode::Text | Mode::Raw => {
                let language = match body.format {
                    BodyFormat::Json => "json",
                    BodyFormat::Xml => "xml",
                    _ => "txt",
                };
                payload_text::show_text(
                    ui,
                    display_text(body, self.active),
                    language,
                    &mut self.page,
                    &self.find,
                    jump,
                    reset_scroll,
                );
            }
        }
    }
}

fn display_text(body: &DecodedBody, mode: Mode) -> &str {
    if mode == Mode::Raw {
        body.raw_text()
    } else {
        body.text.as_deref()
    }
    .unwrap_or_default()
}

fn mode_button(
    ui: &mut egui::Ui,
    preferred: &mut Mode,
    active: Mode,
    mode: Mode,
    label: &str,
    available: bool,
) -> egui::Response {
    let response = ui.add_enabled(available, egui::Button::selectable(active == mode, label));
    if response.clicked() {
        *preferred = mode;
    }
    response
}
