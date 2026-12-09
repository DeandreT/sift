//! Saved desktop triage views for the current connection profile.

use sift_core::config::{TriageView, TriageViewEdit, TriageViewSettings};
use uuid::Uuid;

use crate::state::MessagesView;
use crate::ui::messages_view::{MAX_FETCH_COUNT, MIN_FETCH_COUNT};

#[derive(Clone)]
enum Editor {
    Name { id: Option<Uuid>, name: String },
    Delete(Uuid),
}

pub(super) fn show(
    ui: &mut egui::Ui,
    view: &mut MessagesView,
    saved: &[TriageView],
) -> Option<TriageViewEdit> {
    let editor_id = ui.id().with("triage-view-editor");
    let mut editor = ui.data_mut(|data| data.remove_temp::<Option<Editor>>(editor_id).flatten());
    let mut edit = None;
    let active = saved
        .iter()
        .find(|preset| Some(preset.id) == view.active_triage_view);
    view.active_triage_view = active.map(|preset| preset.id);

    ui.horizontal_wrapped(|ui| {
        ui.strong("Triage views");
        let selected = active.map_or_else(
            || "Custom view".to_owned(),
            |preset| {
                if matches_settings(view, &preset.settings) {
                    preset.name.clone()
                } else {
                    format!("{} (modified)", preset.name)
                }
            },
        );
        egui::ComboBox::from_id_salt("saved-triage-views")
            .selected_text(selected)
            .truncate()
            .width(160.0)
            .show_ui(ui, |ui| {
                if saved.is_empty() {
                    ui.weak("No saved views for this profile");
                }
                for preset in saved {
                    if ui
                        .selectable_label(Some(preset.id) == view.active_triage_view, &preset.name)
                        .clicked()
                    {
                        apply(view, preset);
                        editor = None;
                    }
                }
            })
            .response
            .on_hover_text("Apply a view without fetching messages");
        if ui.button("Save view…").clicked() {
            editor = Some(Editor::Name {
                id: None,
                name: String::new(),
            });
        }
        if let Some(preset) = active {
            ui.menu_button("Manage view", |ui| {
                if ui
                    .add_enabled(
                        !matches_settings(view, &preset.settings),
                        egui::Button::new("Update from current settings"),
                    )
                    .clicked()
                {
                    edit = Some(TriageViewEdit::Update {
                        id: preset.id,
                        settings: snapshot(view),
                    });
                    editor = None;
                    ui.close();
                }
                if ui.button("Rename…").clicked() {
                    editor = Some(Editor::Name {
                        id: Some(preset.id),
                        name: preset.name.clone(),
                    });
                    ui.close();
                }
                if ui.button("Delete…").clicked() {
                    editor = Some(Editor::Delete(preset.id));
                    ui.close();
                }
            });
        }
        egui::Frame::new()
            .fill(ui.visuals().widgets.inactive.bg_fill)
            .corner_radius(4)
            .inner_margin(egui::Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.label("Loaded messages")
                    .on_hover_text("Searches only the messages already loaded into this table");
            });
    });

    if let Some(mut panel) = editor {
        let (pending, close) = show_editor(ui, view, saved, &mut panel);
        if let Some(pending) = pending {
            edit = Some(pending);
        }
        if !close {
            ui.data_mut(|data| data.insert_temp(editor_id, Some(panel)));
        }
    }
    edit
}

fn show_editor(
    ui: &mut egui::Ui,
    view: &MessagesView,
    saved: &[TriageView],
    editor: &mut Editor,
) -> (Option<TriageViewEdit>, bool) {
    ui.horizontal_wrapped(|ui| {
        let edit = match editor {
            Editor::Name { id, name } => {
                let label = ui.label("View name");
                ui.add(
                    egui::TextEdit::singleline(name)
                        .hint_text("View name")
                        .desired_width(160.0),
                )
                .labelled_by(label.id);
                let valid = TriageView::validate_name(saved, *id, name);
                let submit = ui.add_enabled(
                    valid.is_ok(),
                    egui::Button::new(if id.is_some() {
                        "Rename view"
                    } else {
                        "Save new view"
                    }),
                );
                if let Err(error) = &valid {
                    submit.clone().on_disabled_hover_text(error.to_string());
                }
                if submit.clicked() {
                    Some(match id {
                        Some(id) => TriageViewEdit::Rename {
                            id: *id,
                            name: name.clone(),
                        },
                        None => TriageViewEdit::Save {
                            name: name.clone(),
                            settings: snapshot(view),
                        },
                    })
                } else {
                    None
                }
            }
            Editor::Delete(id) => {
                let Some(preset) = saved.iter().find(|preset| preset.id == *id) else {
                    return (None, true);
                };
                ui.label(format!("Delete saved view “{}”?", preset.name));
                ui.button("Delete view")
                    .clicked()
                    .then_some(TriageViewEdit::Delete(*id))
            }
        };
        let close = ui.button("Cancel").clicked() || edit.is_some();
        (edit, close)
    })
    .inner
}

fn snapshot(view: &MessagesView) -> TriageViewSettings {
    TriageViewSettings {
        table: view.table.clone(),
        peek_count: effective_count(view.fetch_count),
    }
}

pub(crate) fn apply(view: &mut MessagesView, preset: &TriageView) {
    view.table.clone_from(&preset.settings.table);
    view.fetch_count = effective_count(preset.settings.peek_count);
    view.active_triage_view = Some(preset.id);
}

fn matches_settings(view: &MessagesView, settings: &TriageViewSettings) -> bool {
    let same_hidden = view
        .table
        .hidden
        .iter()
        .all(|col| settings.table.hidden.contains(col))
        && settings
            .table
            .hidden
            .iter()
            .all(|col| view.table.hidden.contains(col));
    same_hidden
        && view.table.query == settings.table.query
        && view.table.scope == settings.table.scope
        && view.fetch_count == effective_count(settings.peek_count)
}

fn effective_count(count: u32) -> u32 {
    count.clamp(MIN_FETCH_COUNT, MAX_FETCH_COUNT)
}
