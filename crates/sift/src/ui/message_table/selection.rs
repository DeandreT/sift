//! Row selection lives in the source's view. Positions are only meaningful
//! in the current filtered/sorted grid; the anchor survives a re-sort by ID.
use egui::{Key, Modifiers, Popup, Pos2, Response, Ui};
use sift_core::message_batch::ExportFormat;
use time::OffsetDateTime;

use crate::state::{MessagesView, replay_lock};

#[derive(Debug, Clone, Copy)]
pub(super) struct RowMenu {
    target: usize,
    position: Pos2,
    sequence: i64,
    generation: uuid::Uuid,
    count: usize,
}

pub(super) fn select(view: &mut MessagesView, index: usize, modifiers: Modifiers) {
    let sequence = view.rows[index].sequence_number;
    let toggle = modifiers.command || modifiers.ctrl || modifiers.mac_cmd;
    let visible = &view.row_cache.visible;
    if modifiers.shift
        && let Some(anchor) = view.row_cache.anchor
        && let Some(start) = visible
            .iter()
            .position(|&i| view.rows[i].sequence_number == anchor)
        && let Some(end) = visible.iter().position(|&i| i == index)
    {
        if !toggle {
            view.row_selection.clear();
        }
        view.row_selection.extend(
            visible[start.min(end)..=start.max(end)]
                .iter()
                .map(|&i| view.rows[i].sequence_number),
        );
    } else {
        view.row_cache.anchor = Some(sequence);
        if !toggle {
            view.row_selection.clear();
        } else if view.row_selection.remove(&sequence) {
            if view.selected == Some(index) {
                view.selected = None;
            }
            return;
        }
        view.row_selection.insert(sequence);
    }
    view.selected = Some(index);
}

pub(super) fn navigate(
    ui: &Ui,
    focus: &Response,
    view: &mut MessagesView,
) -> (Option<usize>, Option<usize>) {
    if !focus.has_focus()
        || Popup::is_any_open(ui.ctx())
        || !ui.memory(|m| m.is_above_modal_layer(ui.layer_id()))
    {
        return (None, None);
    }
    ui.memory_mut(|m| {
        m.set_focus_lock_filter(
            focus.id,
            egui::EventFilter {
                vertical_arrows: true,
                escape: true,
                ..Default::default()
            },
        );
    });
    let mut scroll = None;
    let mut menu = None;
    ui.input_mut(|input| {
        input.events.retain(|event| {
            let egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = event
            else {
                return true;
            };
            if modifiers.alt {
                return true;
            }
            let command = modifiers.command || modifiers.ctrl || modifiers.mac_cmd;
            let visible = &view.row_cache.visible;
            let last = visible.len().saturating_sub(1);
            match key {
                Key::Escape if modifiers.is_none() => {
                    view.clear_row_selection();
                    view.selected = None;
                }
                Key::A if command && !modifiers.shift => {
                    view.row_selection.clear();
                    view.row_selection
                        .extend(visible.iter().map(|&i| view.rows[i].sequence_number));
                    view.row_cache.anchor = visible.first().map(|&i| view.rows[i].sequence_number);
                }
                Key::F10 if !command => {
                    menu = view
                        .selected
                        .filter(|&i| view.row_selection.contains(&view.rows[i].sequence_number))
                        .or_else(|| {
                            visible.iter().copied().find(|&i| {
                                view.row_selection.contains(&view.rows[i].sequence_number)
                            })
                        });
                    scroll = menu.and_then(|i| visible.iter().position(|&v| v == i));
                }
                Key::ArrowUp | Key::ArrowDown | Key::Home | Key::End
                    if !command && !visible.is_empty() =>
                {
                    let pos = view
                        .selected
                        .and_then(|i| visible.iter().position(|&v| v == i));
                    let next = match key {
                        Key::ArrowUp => pos.map_or(last, |p| p.saturating_sub(1)),
                        Key::ArrowDown => pos.map_or(0, |p| (p + 1).min(last)),
                        Key::Home => 0,
                        _ => last,
                    };
                    select(view, visible[next], *modifiers);
                    scroll = Some(next);
                }
                _ => return true,
            }
            false
        });
    });
    if scroll.is_some() {
        ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
    }
    (scroll, menu)
}

fn check_selected(
    ui: &mut Ui,
    view: &mut MessagesView,
    now: OffsetDateTime,
    mut item: impl FnMut(&mut Ui, &str) -> bool,
) {
    if view.loading || view.replay_pending || view.lock_operation_pending() {
        return;
    }
    let locks: Vec<_> = view
        .rows
        .iter()
        .filter(|row| view.row_selection.contains(&row.sequence_number))
        .filter_map(|row| replay_lock(row, now))
        .filter(|&token| !view.checked_locks.contains(token))
        .collect();
    if !locks.is_empty() {
        ui.separator();
        if item(ui, &format!("Check {} for action", locks.len())) {
            view.checked_locks
                .extend(locks.into_iter().map(str::to_owned));
        }
    }
}

fn active_menu(
    ui: &Ui,
    id: egui::Id,
    view: &mut MessagesView,
    open: Option<(usize, Pos2)>,
) -> Option<RowMenu> {
    if let Some((target, position)) = open {
        view.row_cache.menu = Some(RowMenu {
            target,
            position,
            sequence: view.rows[target].sequence_number,
            generation: view.body_generation,
            count: view.row_selection.len(),
        });
        Popup::open_id(ui.ctx(), id);
    }
    let menu = view.row_cache.menu?;
    // Appending live demo arrivals changes the row cache but leaves the
    // snapshot, target and selected deliveries intact.
    if !Popup::is_id_open(ui.ctx(), id)
        || !ui.is_enabled()
        || !ui.memory(|m| m.is_above_modal_layer(ui.layer_id()))
        || menu.generation != view.body_generation
        || view.rows.get(menu.target).map(|row| row.sequence_number) != Some(menu.sequence)
        || menu.count != view.row_selection.len()
        || !view.row_selection.contains(&menu.sequence)
    {
        view.row_cache.menu = None;
        Popup::close_id(ui.ctx(), id);
        return None;
    }
    Some(menu)
}

pub(super) fn menu(
    ui: &Ui,
    focus: &Response,
    view: &mut MessagesView,
    now: OffsetDateTime,
    open: Option<(usize, Pos2)>,
) -> Option<ExportFormat> {
    let id = focus.id.with("row-menu");
    let RowMenu {
        target,
        position,
        sequence,
        count,
        ..
    } = active_menu(ui, id, view, open)?;
    let mut export = None;
    let mut restore = ui.input(|i| i.key_pressed(Key::Escape));
    let popup = Popup::menu(focus)
        .id(id)
        .at_position(position)
        .open_memory(None)
        .width(216.0);
    popup.show(|ui| {
        let hidden =
            super::super::checked_rows::CheckedRows::from_visible(view, &view.row_cache.visible)
                .selection
                .hidden;
        if count == 1 {
            ui.strong(format!("Message #{sequence}"));
        } else {
            ui.strong(format!("{count} selected · {hidden} hidden"));
        }
        ui.separator();
        let mut focus_first = open.is_some();
        let mut item = |ui: &mut Ui, label: &str| {
            let button = ui.button(label);
            if focus_first {
                button.request_focus();
                focus_first = false;
            }
            if button.clicked() {
                restore = true;
                ui.close();
            }
            button.clicked()
        };
        if count > 1 && item(ui, &format!("Inspect #{sequence}")) {
            view.selected = Some(target);
        }
        if item(
            ui,
            if count == 1 {
                "Copy sequence number"
            } else {
                "Copy sequence numbers"
            },
        ) {
            let numbers: Vec<_> = view
                .rows
                .iter()
                .filter(|row| view.row_selection.contains(&row.sequence_number))
                .map(|row| row.sequence_number.to_string())
                .collect();
            ui.ctx().copy_text(numbers.join("\n"));
        }
        if count == 1
            && let Some(message_id) = &view.rows[target].message_id
            && item(ui, "Copy message ID")
        {
            ui.ctx().copy_text(message_id.clone());
        }
        if count == 1
            && let Some(id) = view.rows[target]
                .correlation_id
                .as_ref()
                .filter(|id| !id.trim().is_empty())
        {
            if item(ui, "Copy correlation ID") {
                ui.ctx().copy_text(id.clone());
            }
            if item(ui, "Filter by this correlation ID") {
                view.correlation_filter = Some(id.clone());
                ui.ctx().request_repaint();
            }
        }
        ui.separator();
        if item(ui, "Export JSONL…") {
            export = Some(ExportFormat::JsonLines);
        }
        if item(ui, "Export CSV…") {
            export = Some(ExportFormat::Csv);
        }
        check_selected(ui, view, now, &mut item);
        ui.separator();
        if item(ui, "Clear row selection") {
            view.clear_row_selection();
            view.selected = None;
        }
    });
    if restore {
        focus.request_focus();
    }
    export
}
