use std::collections::HashMap;

use sift_backend::{ReplayPatch, ReplaySelection, correction};
use sift_core::message::SiftMessage;

use super::{MessagesView, ReplayPreview, replay_lock};

const STALE: &str = "The selection, body or lock changed. Reopen replay and review again.";

#[derive(Default)]
pub(super) struct Drafts(HashMap<String, (String, String)>);

impl std::fmt::Debug for Drafts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Drafts").field(&self.0.len()).finish()
    }
}

fn find<'a>(entry: &ReplaySelection, view: &'a MessagesView) -> Option<&'a SiftMessage> {
    let now = time::OffsetDateTime::now_utc();
    view.rows.iter().find(|row| {
        row.sequence_number == entry.sequence_number
            && row.locked_until.is_some()
            && replay_lock(row, now) == Some(&entry.lock_token)
    })
}

impl Drafts {
    pub(super) fn edit(&mut self, ui: &mut egui::Ui, preview: &ReplayPreview, view: &MessagesView) {
        ui.collapsing("Correct individual bodies", |ui| {
            ui.weak("Private original UTF-8 only (64 KiB, 16 rows). All checked rows will replay.");
            egui::ScrollArea::vertical()
                .max_height(150.0)
                .show(ui, |ui| {
                    for entry in &preview.selected {
                        let number = entry.sequence_number;
                        let token = &entry.lock_token;
                        let Some(row) = find(entry, view) else {
                            ui.label(format!("#{number} · lock unavailable"));
                            continue;
                        };
                        if let Err(reason) = correction::require_data(row) {
                            ui.label(format!("#{number} · {reason}"));
                            continue;
                        }
                        let Some(text) = correction::editable(row) else {
                            ui.label(format!("#{number} · not editable"));
                            continue;
                        };
                        let mut edit = self.0.contains_key(token);
                        if ui.checkbox(&mut edit, format!("Edit #{number}")).changed() {
                            if edit {
                                self.0.insert(token.clone(), (text.into(), text.into()));
                            } else {
                                self.0.remove(token);
                            }
                        }
                        if let Some((_, draft)) = self.0.get_mut(token) {
                            ui.add(
                                egui::TextEdit::multiline(draft)
                                    .hint_text("Replacement UTF-8")
                                    .desired_rows(2)
                                    .desired_width(f32::INFINITY),
                            );
                        }
                    }
                });
        });
    }

    pub(super) fn review(
        &self,
        preview: &ReplayPreview,
        view: Option<&MessagesView>,
        patch: &mut ReplayPatch,
    ) -> Result<Vec<serde_json::Value>, String> {
        if self.0.is_empty() {
            return Ok(Vec::new());
        }
        let view = view.ok_or(STALE)?;
        let now = time::OffsetDateTime::now_utc();
        if ReplayPreview::from_view(view, now).selected != preview.selected {
            return Err(STALE.into());
        }
        let mut rows = Vec::new();
        for entry in &preview.selected {
            let row = find(entry, view).ok_or(STALE)?;
            let replacement = match self.0.get(&entry.lock_token) {
                Some((original, draft)) if original.as_bytes() == row.body.bytes => {
                    Some(draft.as_str())
                }
                Some(_) => return Err(STALE.into()),
                None => None,
            };
            rows.push(patch.review_body(entry, row, replacement)?);
        }
        Ok(rows)
    }
}

pub(super) fn show(ui: &mut egui::Ui, bodies: &[serde_json::Value]) {
    for row in bodies {
        let number = row["sequence_number"].as_str().unwrap_or_default();
        let effect = if row["body_changed"] == true {
            "body changed"
        } else {
            "original bytes kept"
        };
        ui.collapsing(format!("#{number} · {effect} · before / outgoing"), |ui| {
            ui.monospace(format!("{row:#}"));
        });
    }
}
