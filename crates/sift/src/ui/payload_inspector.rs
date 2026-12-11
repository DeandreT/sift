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
    payload_diff::{Diff, Snapshot, expects_json},
    payload_find::Find,
    payload_text,
    syntax::{self, LanguageChoice, SyntaxLanguage},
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

impl Mode {
    fn text(self, body: &DecodedBody) -> Option<&str> {
        if self == Self::Raw {
            body.raw_text()
        } else {
            body.text.as_deref()
        }
    }
}

struct ModeAvailability {
    readable: bool,
    raw: bool,
    raw_tooltip: &'static str,
    tree_error: Option<JsonPreviewError>,
}

impl ModeAvailability {
    fn resolve(&self, preferred: Mode, pinned: bool) -> Mode {
        let fallback = if self.readable { Mode::Text } else { Mode::Hex };
        match preferred {
            Mode::Tree if self.tree_error.is_some() => fallback,
            Mode::Raw if !self.raw => fallback,
            Mode::Compare if !pinned => fallback,
            Mode::Text => fallback,
            other => other,
        }
    }

    fn toolbar(
        &self,
        ui: &mut egui::Ui,
        preferred: &mut Mode,
        pinned: bool,
        language_choice: &mut LanguageChoice,
        detected_language: SyntaxLanguage,
    ) -> bool {
        let active = self.resolve(*preferred, pinned);
        ui.horizontal_wrapped(|ui| {
            mode_button(ui, preferred, active, Mode::Text, "Text", self.readable);
            if self.raw {
                mode_button(ui, preferred, active, Mode::Raw, "Raw", true)
                    .on_hover_text(self.raw_tooltip);
            }
            let tree = mode_button(
                ui,
                preferred,
                active,
                Mode::Tree,
                "Tree",
                self.tree_error.is_none(),
            );
            if let Some(error) = self.tree_error {
                tree.on_disabled_hover_text(error.label());
            }
            mode_button(ui, preferred, active, Mode::Hex, "Hex", true);
            let pin_clicked = if pinned {
                mode_button(ui, preferred, active, Mode::Compare, "Compare", true);
                ui.separator();
                ui.button("Unpin").clicked()
            } else {
                ui.button("Pin for compare").clicked()
            };
            if matches!(active, Mode::Text | Mode::Raw) {
                ui.separator();
                LanguageChoice::picker(
                    ui,
                    "inspector-syntax-lang",
                    language_choice,
                    detected_language,
                );
            }
            pin_clicked
        })
        .inner
    }
}

fn raw_available(body: &DecodedBody) -> bool {
    matches!(body.format, BodyFormat::Json | BodyFormat::Xml)
        && !body.gzipped
        && (1..=MAX_INLINE_TEXT_BYTES).contains(&body.size())
}

fn text_representation(
    body: &DecodedBody,
    base64: bool,
    base64_input_partial: bool,
) -> &'static str {
    if base64_input_partial || body.gzip_source_incomplete() {
        return match (base64, body.gzipped) {
            (true, true) => "Base64 and gzip decoded preview",
            (true, false) => "Base64-decoded preview",
            (false, _) => "decoded gzip preview",
        };
    }
    let formatted = body.text_is_formatted();
    if body.gzipped {
        return match (base64, formatted) {
            (true, true) => "formatted Base64 and gzip decoded text",
            (false, true) => "formatted gzip-decoded text",
            (true, false) => "Base64 and gzip decoded text",
            (false, false) => "decoded gzip text",
        };
    }
    if body.format == BodyFormat::AmqpValue {
        return "rendered AMQP value";
    }
    match (base64, formatted) {
        (true, true) => "formatted Base64-decoded text",
        (true, false) => "Base64-decoded text",
        (false, true) => "formatted text",
        (false, false) => "text",
    }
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
    language_choice: LanguageChoice,
    detected_language: SyntaxLanguage,
    text_source: &'static str,
    base64_input_partial: bool,
    tree: Option<Result<JsonTree, JsonPreviewError>>,
    diff: Option<(Uuid, Diff)>,
    find: Find,
    page: usize,
    reset_scroll: bool,
}

impl PayloadInspector {
    pub fn prepare(
        &mut self,
        key: BodyKey,
        body: &DecodedBody,
        content_type: Option<&str>,
        base64_input_partial: bool,
    ) {
        if self.key != Some(key) {
            self.key = Some(key);
            self.base64_input_partial = base64_input_partial;
            self.text_source = text_representation(body, key.4, base64_input_partial);
            self.language_choice = LanguageChoice::Auto;
            self.detected_language = syntax::detect_language(
                Some(body.format),
                content_type,
                body.text.as_deref().unwrap_or_default(),
            );
            self.tree = Some(
                body.bounded_source_text()
                    .and_then(|text| bounded_json(&text.ok_or(JsonPreviewError::Invalid)?))
                    .map(JsonTree::new),
            );
            self.diff = None;
            self.reset_view();
        }
    }

    fn reset_view(&mut self) {
        self.page = 0;
        self.find.reset();
        self.reset_scroll = true;
    }

    pub(super) fn copy_body<'a>(&self, body: &'a DecodedBody) -> (String, Option<&'a str>) {
        let mode = if self.preferred == Mode::Raw && raw_available(body) {
            Mode::Raw
        } else {
            Mode::Text
        };
        let text = mode.text(body);
        let label = match text {
            None if body.bytes.is_empty() => "Copy empty body".into(),
            None if self.base64_input_partial => "Copy Base64-decoded hex preview".into(),
            None if self.base64_active() => "Copy full Base64-decoded hex dump".into(),
            None => "Copy full hex dump".into(),
            Some(_)
                if self.base64_input_partial
                    || body.gzip_source_incomplete()
                    || body.format == BodyFormat::AmqpValue =>
            {
                format!("Copy {}", self.source(mode))
            }
            Some(_) => format!("Copy full {}", self.source(mode)),
        };
        (label, text)
    }

    fn base64_active(&self) -> bool {
        self.key.is_some_and(|key| key.4)
    }

    fn source(&self, mode: Mode) -> &'static str {
        match mode {
            Mode::Text => self.text_source,
            Mode::Raw if self.base64_input_partial => "Base64-decoded raw preview",
            Mode::Raw if self.base64_active() => "Base64-decoded raw text",
            Mode::Raw => "raw text",
            Mode::Hex if self.base64_input_partial => "hex of Base64-decoded preview bytes",
            Mode::Hex if self.base64_active() => "hex of Base64-decoded bytes",
            Mode::Hex => "hex of original body bytes",
            Mode::Tree if self.base64_input_partial => {
                "JSON tree labels and values from the Base64 preview"
            }
            Mode::Tree => "JSON tree labels and values",
            Mode::Compare => "displayed difference lines",
        }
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
        let modes = ModeAvailability {
            readable: body.text.is_some(),
            raw: raw_available(body),
            raw_tooltip: if body.format == BodyFormat::Xml {
                "Original XML text"
            } else {
                "Original JSON text"
            },
            tree_error,
        };
        if modes.toolbar(
            ui,
            &mut self.preferred,
            pin.is_some(),
            &mut self.language_choice,
            self.detected_language,
        ) {
            if pin.is_some() {
                pin = None;
                ui.data_mut(|data| data.remove::<Arc<Baseline>>(pin_id));
                self.preferred = Mode::Text;
            } else {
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
        }

        let next = modes.resolve(self.preferred, pin.is_some());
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
            ui.ctx().request_repaint();
        }
        if let Some(pin) = &pin {
            let dlq = match pin.source.sub_queue {
                sift_backend::MessageSubQueue::Main => "",
                sift_backend::MessageSubQueue::DeadLetter => " / DLQ",
                sift_backend::MessageSubQueue::TransferDeadLetter => " / Transfer DLQ",
            };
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
                || expects_json(
                    sift_core::body::bounded_text(
                        body.text.as_deref().unwrap_or_default(),
                        MAX_INLINE_TEXT_BYTES,
                    ),
                    message.content_type.as_deref(),
                ))
        {
            ui.weak(format!("Tree unavailable — {}.", error.label()));
        }
        if self.active != Mode::Compare || self.diff.is_some() {
            self.find_controls(ui, body);
        }
    }

    fn find_controls(&mut self, ui: &mut egui::Ui, body: &DecodedBody) {
        let mode = self.active;
        let tree = &self.tree;
        let diff = &self.diff;
        self.find.controls(ui, |find| match mode {
            Mode::Text | Mode::Raw => find.scan_text(mode.text(body).unwrap_or_default()),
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

    pub(super) fn comparison(&self) -> Option<&Diff> {
        if self.active == Mode::Compare {
            self.diff.as_ref().map(|(_, diff)| diff)
        } else {
            None
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, body: &DecodedBody) {
        let jump = self.find.take_jump();
        let reset_scroll = std::mem::take(&mut self.reset_scroll);
        let source = self.source(self.active);
        match self.active {
            Mode::Tree => {
                self.show_find_scope(ui, source);
                if let Some(Ok(tree)) = &mut self.tree {
                    tree.show(ui, &self.find, jump.as_ref(), reset_scroll);
                }
            }
            Mode::Compare => {
                if let Some(diff) = self.comparison() {
                    self.show_find_scope(ui, source);
                    diff.show_body(ui, &self.find, jump.as_ref(), reset_scroll);
                } else {
                    ui.label("Select another message to compare with the pin.");
                }
            }
            Mode::Hex => payload_text::show_hex(
                ui,
                (&body.bytes, source),
                &mut self.page,
                &self.find,
                jump,
                reset_scroll,
            ),
            Mode::Text | Mode::Raw => {
                let language = self.language_choice.resolve(self.detected_language);
                payload_text::show_text(
                    ui,
                    (self.active.text(body).unwrap_or_default(), source),
                    language,
                    &mut self.page,
                    &self.find,
                    jump,
                    reset_scroll,
                );
            }
        }
    }

    fn show_find_scope(&self, ui: &mut egui::Ui, source: &str) {
        ui.horizontal_wrapped(|ui| {
            ui.weak(format!("Find: {source}"));
            self.find.show_status(ui);
        });
    }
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
