//! Edit opaque state without interpreting or rewriting the bytes sent to Service Bus.

use base64::{Engine, engine::general_purpose::STANDARD};
use sift_backend::{SessionState, SessionStateChange, SessionStateTarget};

use crate::state::AppAction;
use crate::ui::syntax::{self, MAX_SYNTAX_BYTES_INSPECTOR, SyntaxLanguage};

const PREVIEW_BYTES: usize = 192;

#[derive(Debug, Default)]
pub(crate) struct StateEditor {
    draft: Option<Draft>,
    preview: Option<Preview>,
    error: Option<&'static str>,
}

#[derive(Debug)]
struct Draft {
    session_id: String,
    parked: bool,
    text: String,
    encoding: Encoding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Utf8,
    Base64,
}

#[derive(Debug)]
struct Preview {
    target: SessionStateTarget,
    current: SessionState,
    change: SessionStateChange,
}

impl StateEditor {
    pub fn reset_preview(&mut self) {
        self.preview = None;
    }

    pub fn discard(&mut self) {
        *self = Self::default();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn park_draft(&mut self) {
        self.reset_preview();
        if let Some(draft) = &mut self.draft {
            draft.parked = true;
        }
    }

    pub fn reviewed(
        &self,
        target: &SessionStateTarget,
        current: &SessionState,
        change: &SessionStateChange,
    ) -> bool {
        *current != SessionState::Unavailable
            && self.preview.as_ref().is_some_and(|preview| {
                preview.target == *target
                    && preview.current == *current
                    && preview.change == *change
            })
    }

    fn start(&mut self, target: &SessionStateTarget, current: &SessionState) {
        let (text, encoding) = match current {
            SessionState::Present(bytes) => std::str::from_utf8(bytes).map_or_else(
                |_| (STANDARD.encode(bytes), Encoding::Base64),
                |text| (text.to_owned(), Encoding::Utf8),
            ),
            _ => (String::new(), Encoding::Utf8),
        };
        self.draft = Some(Draft {
            session_id: target.session_id.clone(),
            parked: false,
            text,
            encoding,
        });
    }

    pub fn retained_draft(&mut self, ui: &mut egui::Ui) {
        if let Some(draft) = &self.draft {
            if draft.parked {
                ui.weak(format!(
                    "Draft for session '{}' from the previous endpoint. Copy it before discarding.",
                    draft.session_id
                ));
            } else {
                ui.weak(format!(
                    "Draft for session '{}'. Accept that session again to review it.",
                    draft.session_id
                ));
            }
            if ui.button("Copy state draft").clicked() {
                ui.ctx().copy_text(draft.text.clone());
            }
            if ui.button("Discard state draft").clicked() {
                self.discard();
            }
        }
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        target: &SessionStateTarget,
        current: &SessionState,
        active: bool,
        actions: &mut Vec<AppAction>,
    ) {
        egui::CollapsingHeader::new("Session state")
            .id_salt("held-session-state")
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.strong(state_label(current));
                    if ui
                        .add_enabled(active, egui::Button::new("Read state"))
                        .clicked()
                    {
                        actions.push(AppAction::ReadSessionState(target.clone()));
                    }
                    if let SessionState::Present(bytes) = current
                        && ui.button("Copy state as Base64").clicked()
                    {
                        ui.ctx().copy_text(STANDARD.encode(bytes));
                    }
                });
                let writable = active && *current != SessionState::Unavailable;
                if self
                    .draft
                    .as_ref()
                    .is_some_and(|draft| draft.parked || draft.session_id != target.session_id)
                {
                    self.retained_draft(ui);
                    return;
                }
                if let SessionState::Present(bytes) = current {
                    byte_preview(ui, "Current bytes", bytes);
                }
                ui.horizontal_wrapped(|ui| {
                    if self.draft.is_none()
                        && ui
                            .add_enabled(writable, egui::Button::new("Edit state"))
                            .clicked()
                    {
                        self.start(target, current);
                    }
                    if ui
                        .add_enabled(writable, egui::Button::new("Review clear"))
                        .clicked()
                    {
                        self.review(target, current, SessionStateChange::Clear);
                    }
                });
                ui.add_enabled_ui(active, |ui| self.show_draft(ui, target, current, writable));
                self.show_preview(ui, writable, actions);
            });
    }

    fn review(
        &mut self,
        target: &SessionStateTarget,
        current: &SessionState,
        change: SessionStateChange,
    ) {
        self.error = None;
        self.preview = Some(Preview {
            target: target.clone(),
            current: current.clone(),
            change,
        });
    }

    fn show_draft(
        &mut self,
        ui: &mut egui::Ui,
        target: &SessionStateTarget,
        current: &SessionState,
        writable: bool,
    ) {
        let Some(draft) = &mut self.draft else { return };
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.label("Input:");
            changed |= ui
                .selectable_value(&mut draft.encoding, Encoding::Utf8, "UTF-8")
                .changed();
            changed |= ui
                .selectable_value(&mut draft.encoding, Encoding::Base64, "Base64")
                .changed();
        });
        changed |= egui::ScrollArea::vertical()
            .id_salt("session-state-draft-scroll")
            .max_height(120.0)
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut draft.text)
                        .id_salt("session-state-draft")
                        .hint_text("Session state draft")
                        .desired_rows(3)
                        .desired_width(f32::INFINITY)
                        .code_editor(),
                )
                .changed()
            })
            .inner;
        if changed {
            self.preview = None;
            self.error = None;
        }
        let (review, discard) = ui
            .horizontal_wrapped(|ui| {
                (
                    ui.add_enabled(writable, egui::Button::new("Review set"))
                        .clicked(),
                    ui.button("Discard state draft").clicked(),
                )
            })
            .inner;
        if review {
            let bytes = match draft.encoding {
                Encoding::Utf8 => Ok(draft.text.as_bytes().to_vec()),
                Encoding::Base64 => STANDARD.decode(draft.text.trim()),
            };
            match bytes {
                Ok(bytes) => self.review(target, current, SessionStateChange::Set(bytes.into())),
                Err(_) => self.error = Some("Enter valid standard Base64, including padding."),
            }
        }
        if discard {
            self.discard();
        }
        if let Some(error) = self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
    }

    fn show_preview(&mut self, ui: &mut egui::Ui, writable: bool, actions: &mut Vec<AppAction>) {
        let Some(preview) = &self.preview else { return };
        let title = match &preview.change {
            SessionStateChange::Set(bytes) => format!("Set state to {} bytes", bytes.len()),
            SessionStateChange::Clear => "Clear state (unset)".into(),
        };
        ui.separator();
        ui.strong(format!("{title} · {}", preview.target.session_id));
        ui.label(format!("Before: {}", state_label(&preview.current)));
        if let SessionStateChange::Set(bytes) = &preview.change {
            byte_preview(ui, "Proposed bytes", bytes);
        }
        let cancel = ui
            .horizontal(|ui| {
                if ui
                    .add_enabled(writable, egui::Button::new("Apply state change"))
                    .clicked()
                {
                    actions.push(AppAction::ChangeSessionState {
                        target: preview.target.clone(),
                        change: preview.change.clone(),
                    });
                }
                ui.button("Cancel review").clicked()
            })
            .inner;
        if cancel {
            self.preview = None;
        }
    }
}

fn state_label(state: &SessionState) -> String {
    match state {
        SessionState::Missing => "No session state set".into(),
        SessionState::Present(bytes) if bytes.is_empty() => "Empty binary state (0 bytes)".into(),
        SessionState::Present(bytes) => format!("Session state: {} bytes", bytes.len()),
        SessionState::Unavailable => {
            "Session state unavailable; read again before changing it.".into()
        }
    }
}

fn byte_preview(ui: &mut egui::Ui, label: &str, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let prefix = &bytes[..bytes.len().min(PREVIEW_BYTES)];
    egui::CollapsingHeader::new(format!("{label} · first {} bytes", prefix.len())).show(ui, |ui| {
        egui::ScrollArea::vertical()
            .id_salt(label)
            .max_height(68.0)
            .show(ui, |ui| {
                if let Some(text) = readable_prefix(prefix, prefix.len() < bytes.len()) {
                    let language = syntax::detect_language(None, None, text);
                    preview_text(ui, text, language);
                }
                let hex = sift_core::body::hex_dump(prefix, PREVIEW_BYTES);
                preview_text(ui, &hex, SyntaxLanguage::HexDump);
            });
    });
}

fn readable_prefix(bytes: &[u8], truncated: bool) -> Option<&str> {
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if truncated && error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).ok()?
        }
        Err(_) => return None,
    };
    text.chars()
        .all(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
        .then_some(text)
}

fn preview_text(ui: &mut egui::Ui, text: &str, language: SyntaxLanguage) {
    let galley = syntax::layout_galley(
        ui,
        text,
        language,
        MAX_SYNTAX_BYTES_INSPECTOR,
        ui.available_width(),
        None,
        None,
    );
    ui.add(egui::Label::new(galley).selectable(true));
}

#[cfg(test)]
mod tests {
    use super::readable_prefix;

    #[test]
    fn text_preview_keeps_plain_text_and_does_not_split_unicode_or_decode_binary() {
        assert_eq!(
            readable_prefix(b"packing started", false),
            Some("packing started")
        );
        assert_eq!(
            readable_prefix(&"status: café".as_bytes()[..12], true),
            Some("status: caf")
        );
        assert_eq!(readable_prefix(b"binary\0", false), None);
        assert_eq!(readable_prefix(b"binary\xff", true), None);
    }
}
