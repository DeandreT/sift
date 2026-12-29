//! Message browsing surface: toolbar, virtualized message grid, and the
//! body/properties viewer for the selected message.

use std::collections::BTreeMap;

use sift_backend::{
    Disposition, LockAction, MessageSource, MessageSubQueue, NamespaceId, ReceiveMode,
};
use sift_core::body::{BodyFormat, DecodedBody, MAX_INLINE_TEXT_BYTES, hex_dump};
use sift_core::config::{NamespaceProfile, UiConfig};
use sift_core::message::{MessageState, SiftMessage};
use sift_core::message_batch::{ExportFormat, ExportRows};

use crate::icons::{Icon, icon};
use crate::state::{
    AppAction, LockCountdown, MessagesView, ReplayPreview, ScopedEntity, replay_lock, replay_reason,
};
use crate::ui::{message_table, payload_inspector::InspectionSource};

pub(super) const MIN_FETCH_COUNT: u32 = UiConfig::MIN_PEEK_BATCH;
pub(super) const MAX_FETCH_COUNT: u32 = UiConfig::MAX_PEEK_BATCH;

#[cfg(not(target_arch = "wasm32"))]
mod fetch_error;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use fetch_error::FetchError;

#[cfg(test)]
#[path = "message_inspector_tests.rs"]
mod inspector_tests;

#[derive(Clone)]
struct Base64Preview {
    key: (uuid::Uuid, i64, usize, usize),
    decoded: Option<std::sync::Arc<DecodedBody>>,
    attempted: bool,
    error: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct MessageAccess {
    pub can_send_to_source: bool,
    pub can_route: bool,
    pub requires_session: bool,
    pub can_pin_rule_sample: bool,
}

pub(super) fn show(
    ui: &mut egui::Ui,
    origin: InspectionSource<'_>,
    view: &mut MessagesView,
    profile: Option<&NamespaceProfile>,
    access: MessageAccess,
    actions: &mut Vec<AppAction>,
) {
    #[cfg(target_arch = "wasm32")]
    let _ = profile;
    let InspectionSource { ns, source, .. } = origin;
    let now = time::OffsetDateTime::now_utc();
    // Repaint without input, and wake at the first deadline even if it is
    // less than a second away. Keep expired rows available for inspection.
    if let Some(until) = view
        .rows
        .iter()
        .filter(|row| row.lock_token.is_some())
        .filter_map(|row| row.locked_until)
        .filter(|&until| until > now)
        .min()
    {
        ui.ctx().request_repaint_after(
            (until - now)
                .unsigned_abs()
                .min(std::time::Duration::from_secs(1)),
        );
    }
    let selected = view.selected;
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(saved_views) = profile.map(NamespaceProfile::triage_views) {
        ui.push_id(source, |ui| {
            if let Some(edit) = super::triage_views::show(ui, view, saved_views) {
                actions.push(AppAction::EditTriageView {
                    ns,
                    source: source.clone(),
                    edit,
                });
            }
        });
    }
    toolbar(ui, ns, source, view, actions, now, access);
    show_lock_work(ui, ns, source, origin.profile_name, view, now, actions);
    #[cfg(not(target_arch = "wasm32"))]
    fetch_status(ui, ns, source, view, actions);
    grid_and_inspector(
        ui,
        origin,
        view,
        selected,
        access.can_pin_rule_sample,
        now,
        actions,
    );
}

#[cfg(not(target_arch = "wasm32"))]
fn fetch_status(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    source: &MessageSource,
    view: &mut MessagesView,
    actions: &mut Vec<AppAction>,
) {
    if let Some((at, read)) = view.last_peek {
        let kind = match (read.append, read.from_seq) {
            (true, Some(seq)) => format!("appended from #{seq}"),
            (_, Some(seq)) => format!("from #{seq}"),
            _ => "front snapshot".into(),
        };
        ui.weak(format!(
            "Last peek · {kind} · {} {:02}:{:02}:{:02} UTC",
            at.date(),
            at.hour(),
            at.minute(),
            at.second()
        ));
    }
    if let Some(error) = &view.fetch_error {
        let mut acknowledged = false;
        ui.push_id((ns, source), |ui| {
            error.show(ui);
            ui.horizontal_wrapped(|ui| {
                if !view.rows.is_empty() {
                    ui.strong("Showing previous results");
                }
                if error.destructive {
                    acknowledged = ui.button("Acknowledge warning").clicked();
                }
                if error.retry.is_some()
                    && ui
                        .add_enabled(
                            !view.replay_pending && !view.lock_operation_pending(),
                            egui::Button::new("Retry peek"),
                        )
                        .clicked()
                {
                    actions.push(AppAction::RetryPeek {
                        ns,
                        source: source.clone(),
                    });
                }
            });
        });
        if acknowledged {
            view.fetch_error = None;
        }
    }
}

fn grid_and_inspector(
    ui: &mut egui::Ui,
    origin: InspectionSource<'_>,
    view: &mut MessagesView,
    selected: Option<usize>,
    can_pin_rule_sample: bool,
    now: time::OffsetDateTime,
    actions: &mut Vec<AppAction>,
) {
    let InspectionSource { ns, source, .. } = origin;
    if let Some(error) = &view.error {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }
    if let Some(notice) = &view.notice {
        ui.label(notice);
    }
    ui.separator();

    let available_height = ui.available_height().max(0.0);
    let height_id = ui.id().with("message-inspector-height");
    let saved_height = ui.data(|data| data.get_temp::<f32>(height_id));
    let min_grid = 120.0_f32.min(available_height * 0.5);
    // Leave room for the separator and item spacing as well as the inspector.
    let min_inspector = 148.0_f32.min(available_height - min_grid);
    let grid_height = if view.selected.is_none() {
        available_height.max(120.0)
    } else if let Some(height) = saved_height {
        available_height - height.clamp(min_inspector, available_height - min_grid)
    } else {
        (available_height * 0.5).max(120.0)
    };

    ui.scope(|ui| {
        ui.set_max_height(grid_height);
        if saved_height.is_some() && view.selected.is_some() {
            // With a manually sized split, short lists must not pull it up.
            ui.set_min_height(grid_height);
        }
        let export = ui
            .push_id((ns, source), |ui| {
                message_table::show(ui, view, grid_height, now)
            })
            .inner;
        if let Some(format) = export {
            actions.push(AppAction::ExportMessageRows {
                format,
                rows: capture_rows(view, source, ExportScope::Selected, now),
            });
        }
    });
    if view.selected != selected {
        ui.ctx().request_repaint();
    }

    if view.selected.is_some() {
        // The table can report minimum column widths beyond the dock's
        // visible edge. Keep its overflow out of the inspector's layout.
        let rect = ui.available_rect_before_wrap().intersect(ui.clip_rect());
        if rect.is_positive() {
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
                let separator = ui.separator();
                let handle = ui.interact(
                    separator.rect.expand2(egui::vec2(0.0, 4.0)),
                    height_id.with("drag"),
                    egui::Sense::drag(),
                );
                if handle.hovered() || handle.dragged() {
                    ui.set_cursor_icon(egui::CursorIcon::ResizeVertical);
                    ui.painter().hline(
                        separator.rect.x_range(),
                        separator.rect.center().y,
                        ui.visuals().widgets.hovered.fg_stroke,
                    );
                }
                if (handle.dragged() || handle.drag_stopped())
                    && let Some(pointer) = handle.interact_pointer_pos()
                {
                    let separator_offset = separator.rect.center().y - rect.top();
                    let height = rect.bottom() - pointer.y + separator_offset;
                    ui.data_mut(|data| data.insert_temp(height_id, height));
                    ui.ctx().request_repaint();
                }
                message_viewer(ui, origin, view, can_pin_rule_sample, actions);
            });
        }
    }
}

fn toolbar(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    source: &MessageSource,
    view: &mut MessagesView,
    actions: &mut Vec<AppAction>,
    now: time::OffsetDateTime,
    access: MessageAccess,
) {
    ui.add_enabled_ui(
        !view.replay_pending && !view.lock_operation_pending(),
        |ui| {
            browse(ui, ns, source, view, actions, now, access.requires_session);
            if source.sub_queue == MessageSubQueue::TransferDeadLetter {
                ui.weak("Browse only. Transfer dead letters cannot be settled or replayed here.");
                return;
            }
            settlement_toolbar(ui, ns, source, view, actions, access);
        },
    );
    if source.is_dead_letter() && access.can_send_to_source {
        ui.add_enabled_ui(!view.lock_operation_pending(), |ui| {
            toolbar_row(ui, "DLQ replay", |ui| {
                replay_controls(ui, ns, source, view, actions, now, access.can_route);
            });
        });
        if view.last_replay_report.is_some() && ui.button("Reopen replay report").clicked() {
            actions.push(AppAction::ReopenReplayReport(ScopedEntity::new(
                ns,
                source.entity.clone(),
            )));
        }
    }
}

fn show_lock_work(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    source: &MessageSource,
    profile_name: &str,
    view: &mut MessagesView,
    now: time::OffsetDateTime,
    actions: &mut Vec<AppAction>,
) {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(pending) = &view.pending_locks {
        ui.group(|ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spinner();
                let action = match &pending.action {
                    LockAction::Renew => "Renew lock",
                    LockAction::Settle(disposition) => disposition.label(),
                };
                ui.strong(format!("{action} · {} pending", pending.selected.len()));
                lock_source(ui, profile_name, source);
            });
            ui.horizontal_wrapped(|ui| {
                for delivery in pending.selected.iter().take(4) {
                    ui.monospace(format!("#{}", delivery.sequence_number));
                }
                if pending.selected.len() > 4 {
                    ui.weak(format!("+{} more", pending.selected.len() - 4));
                }
                ui.weak(lock_deadline_label(pending.earliest_deadline, now));
            });
            if pending.selected.len() > 4 {
                egui::CollapsingHeader::new("Pending sequences").show(ui, |ui| {
                    let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
                    egui::ScrollArea::vertical().max_height(105.0).show_rows(
                        ui,
                        row_height,
                        pending.selected.len(),
                        |ui, range| {
                            for delivery in &pending.selected[range] {
                                ui.monospace(format!("#{}", delivery.sequence_number));
                            }
                        },
                    );
                });
            }
        });
        ui.add_enabled_ui(false, |ui| {
            ui.horizontal_wrapped(|ui| lock_controls(ui, ns, source, view, actions, now, false));
        });
        return;
    }
    let peek_count = (!view.needs_fetch_acknowledgement()).then_some(view.fetch_count);
    if let Some(report) = &mut view.lock_report {
        ui.group(|ui| {
            lock_source(ui, profile_name, source);
            report.show(ui, ns, source, profile_name, peek_count, actions);
        });
    }

    if source.sub_queue == MessageSubQueue::TransferDeadLetter {
        return;
    }
    let candidates = if view.checked_locks.is_empty() {
        view.selected_message()
            .map(std::slice::from_ref)
            .unwrap_or_default()
    } else {
        view.rows.as_slice()
    };
    let mut eligible = 0;
    let mut earliest = None;
    for row in candidates {
        let Some(token) = replay_lock(row, now) else {
            continue;
        };
        if view.checked_locks.is_empty() || view.checked_locks.contains(token) {
            eligible += 1;
            if let Some(until) = row.locked_until {
                earliest = Some(
                    earliest.map_or(until, |current: time::OffsetDateTime| current.min(until)),
                );
            }
        }
    }
    if !view.checked_locks.is_empty() || view.rows.iter().any(|row| row.lock_token.is_some()) {
        ui.group(|ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong("Settlement");
                lock_source(ui, profile_name, source);
                if view.checked_locks.is_empty() {
                    if let Some(row) = view.selected_message() {
                        ui.label(format!("Inspected #{}", row.sequence_number));
                    }
                } else {
                    ui.label(format!("{} checked", view.checked_locks.len()));
                }
                ui.label(format!("{eligible} eligible"));
                ui.weak(lock_deadline_label(earliest, now));
            });
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(!view.replay_pending, |ui| {
                    lock_controls(ui, ns, source, view, actions, now, eligible > 0);
                });
            });
        });
    }
}

fn lock_source(ui: &mut egui::Ui, profile_name: &str, source: &MessageSource) {
    let subqueue = match source.sub_queue {
        MessageSubQueue::Main => "Main",
        MessageSubQueue::DeadLetter => "Dead-letter",
        MessageSubQueue::TransferDeadLetter => "Transfer dead-letter",
    };
    ui.label(format!("{profile_name} · {} · {subqueue}", source.entity));
}

fn lock_deadline_label(
    earliest: Option<time::OffsetDateTime>,
    now: time::OffsetDateTime,
) -> String {
    match earliest.map(|until| LockCountdown::at(until, now)) {
        Some(LockCountdown::Remaining(seconds)) => format!("Earliest verified expiry: {seconds}s"),
        Some(LockCountdown::Expired) => "Earliest verified deadline expired".into(),
        None => "No verified lock deadline".into(),
    }
}

fn browse(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    source: &MessageSource,
    view: &mut MessagesView,
    actions: &mut Vec<AppAction>,
    now: time::OffsetDateTime,
    requires_session: bool,
) {
    toolbar_row(ui, "Browse", |ui| {
        if ui
            .add_enabled(
                view.can_fetch(),
                egui::Button::new(format!("{} Peek from front", icon(Icon::Search))),
            )
            .on_hover_text("Browse without consuming, from the front")
            .clicked()
        {
            actions.push(AppAction::PeekMessages {
                ns,
                source: source.clone(),
                from_seq: None,
                count: view.fetch_count,
            });
        }
        let next_sequence = view.next_seq();
        if ui
            .add_enabled(
                view.can_fetch() && next_sequence.is_some(),
                egui::Button::new("Load more"),
            )
            .on_hover_text("Peek the next page")
            .clicked()
        {
            actions.push(AppAction::PeekMessages {
                ns,
                source: source.clone(),
                from_seq: next_sequence,
                count: view.fetch_count,
            });
        }
        ui.add(
            egui::DragValue::new(&mut view.fetch_count)
                .range(MIN_FETCH_COUNT..=MAX_FETCH_COUNT)
                .prefix("count: "),
        );
        ui.push_id(source, |ui| {
            sequence_menu(ui, ns, source, view, actions, requires_session);
        });
        if !requires_session
            && source.sub_queue != MessageSubQueue::TransferDeadLetter
            && let Some(row) = view.selected_message()
            && row.state == MessageState::Deferred
            && row.lock_token.is_none()
            && ui
                .add_enabled(
                    view.can_fetch(),
                    egui::Button::new("Retrieve selected deferred"),
                )
                .clicked()
        {
            actions.push(AppAction::RetrieveDeferredSequence {
                ns,
                source: source.clone(),
                sequence: row.sequence_number,
            });
        }
        if view.loading {
            ui.spinner();
        }
        export_menu(ui, source, view, actions, now);
        #[cfg(not(target_arch = "wasm32"))]
        if ui.button("Archive messages…").clicked() {
            actions.push(AppAction::ArchiveMessages {
                ns,
                source: source.clone(),
            });
        }
    });
}

fn sequence_menu(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    source: &MessageSource,
    view: &mut MessagesView,
    actions: &mut Vec<AppAction>,
    requires_session: bool,
) {
    let button = ui.add_enabled(view.can_fetch(), egui::Button::new("By sequence…"));
    egui::Popup::menu(&button)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            sequence_field(ui, &mut view.sequence_input);
            let sequence = MessagesView::sequence(&view.sequence_input);
            let enabled = sequence.is_some() && !view.needs_fetch_acknowledgement();
            if ui
                .add_enabled(enabled, egui::Button::new("Peek from sequence"))
                .clicked()
                && let Some(sequence) = sequence
            {
                actions.push(AppAction::PeekFromSequence {
                    ns,
                    source: source.clone(),
                    sequence,
                    count: view.fetch_count,
                });
                ui.close();
            }
            if source.sub_queue == MessageSubQueue::TransferDeadLetter {
                return;
            }
            if requires_session {
                ui.weak("Retrieve deferred messages from the Sessions page.");
                if ui
                    .add_enabled(enabled, egui::Button::new("Open in Sessions"))
                    .clicked()
                    && let Some(sequence) = sequence
                {
                    actions.push(AppAction::OpenSessionLookup {
                        scoped: ScopedEntity::new(ns, source.entity.clone()),
                        sequence,
                    });
                    ui.close();
                }
                return;
            }
            if ui
                .add_enabled(enabled, egui::Button::new("Retrieve by sequence"))
                .clicked()
                && let Some(sequence) = sequence
            {
                actions.push(AppAction::RetrieveDeferredSequence {
                    ns,
                    source: source.clone(),
                    sequence,
                });
                ui.close();
            }
        });
}

pub(super) fn sequence_field(ui: &mut egui::Ui, input: &mut String) {
    ui.add(
        egui::TextEdit::singleline(input)
            .hint_text("Sequence number")
            .desired_width(145.0)
            .char_limit(22),
    )
    .on_hover_text("Enter a decimal sequence number between 0 and 9223372036854775807");
    if !input.trim().is_empty() && MessagesView::sequence(input).is_none() {
        ui.colored_label(ui.visuals().error_fg_color, "Invalid sequence number");
    }
}

fn settlement_toolbar(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    source: &MessageSource,
    view: &mut MessagesView,
    actions: &mut Vec<AppAction>,
    access: MessageAccess,
) {
    toolbar_row(ui, "Receive", |ui| {
        if ui
            .add_enabled(
                view.can_fetch(),
                egui::Button::new(format!("{} Receive with lock", icon(Icon::Download))),
            )
            .on_hover_text("Receive messages under a PeekLock so they can be settled")
            .clicked()
        {
            actions.push(AppAction::ReceiveMessages {
                ns,
                source: source.clone(),
                mode: ReceiveMode::PeekLock,
                count: view.fetch_count,
            });
        }
        message_tools(ui, ns, source, view, actions, access.can_send_to_source);
        if !source.is_dead_letter()
            && !view.rows.is_empty()
            && !view.loading
            && view.rows.iter().all(|row| row.lock_token.is_none())
        {
            ui.weak("Use Receive with lock to check rows for settlement.");
        }
    });

    toolbar_row(ui, "Destructive", |ui| {
        destructive_controls(ui, ns, source, view, actions, access);
    });
}

#[derive(Clone, Copy)]
enum ExportScope {
    Loaded,
    Filtered,
    Selected,
}

fn export_menu(
    ui: &mut egui::Ui,
    source: &MessageSource,
    view: &mut MessagesView,
    actions: &mut Vec<AppAction>,
    now: time::OffsetDateTime,
) {
    ui.add_enabled_ui(!view.rows.is_empty(), |ui| {
        egui::containers::menu::MenuButton::new("Export rows")
            .config(
                egui::containers::menu::MenuConfig::new()
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
            )
            .ui(ui, |ui| {
                #[cfg(target_arch = "wasm32")]
                ui.add(
                    egui::TextEdit::singleline(&mut view.table.query)
                        .hint_text("Filter message rows"),
                );
                let filtered = message_table::export_visible_rows(view, now).len();
                for (scope, label, enabled) in [
                    (
                        ExportScope::Loaded,
                        format!("Loaded rows ({})", view.rows.len()),
                        true,
                    ),
                    (
                        ExportScope::Filtered,
                        format!("Filtered rows ({filtered})"),
                        true,
                    ),
                    (
                        ExportScope::Selected,
                        format!("Selected rows ({})", view.row_selection.len()),
                        !view.row_selection.is_empty(),
                    ),
                ] {
                    ui.add_enabled_ui(enabled, |ui| {
                        ui.menu_button(label, |ui| {
                            for (format, label) in [
                                (ExportFormat::JsonLines, "JSONL (message templates)"),
                                (ExportFormat::Csv, "CSV (spreadsheet display)"),
                            ] {
                                if ui.button(label).clicked() {
                                    actions.push(AppAction::ExportMessageRows {
                                        format,
                                        rows: capture_rows(view, source, scope, now),
                                    });
                                    ui.close();
                                }
                            }
                        });
                    });
                }
                if !view.row_selection.is_empty() && ui.button("Clear row selection").clicked() {
                    view.clear_row_selection();
                    view.selected = None;
                    ui.close();
                }
            })
            .0
            .on_hover_text(
                "Export loaded, matching, or selected rows. Selection includes hidden rows.",
            );
    });
}

fn capture_rows(
    view: &mut MessagesView,
    source: &MessageSource,
    scope: ExportScope,
    now: time::OffsetDateTime,
) -> Result<ExportRows, String> {
    let source = source.to_string();
    match scope {
        ExportScope::Loaded => ExportRows::capture(&source, &view.rows),
        ExportScope::Filtered => {
            let indices = message_table::export_visible_rows(view, now);
            if indices.len() > sift_core::message_batch::MAX_BATCH_ROWS {
                return Err(
                    "Export is limited to 500 messages. Narrow the filter or selection.".into(),
                );
            }
            let indices = indices.to_vec();
            ExportRows::capture(&source, indices.into_iter().map(|index| &view.rows[index]))
        }
        ExportScope::Selected => ExportRows::capture(
            &source,
            view.rows
                .iter()
                .filter(|row| view.row_selection.contains(&row.sequence_number)),
        ),
    }
}

fn replay_controls(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    source: &MessageSource,
    view: &mut MessagesView,
    actions: &mut Vec<AppAction>,
    now: time::OffsetDateTime,
    can_route: bool,
) {
    if view.replay_pending {
        ui.spinner();
        ui.label("Replay in progress…");
        #[cfg(not(target_arch = "wasm32"))]
        if ui.button("Stop replay").clicked() {
            actions.push(AppAction::CancelReplay {
                ns,
                source: source.clone(),
            });
        }
        return;
    }
    let mut groups: BTreeMap<_, Vec<&str>> = BTreeMap::new();
    for row in &view.rows {
        if let Some(lock) = replay_lock(row, now) {
            groups.entry(replay_reason(row)).or_default().push(lock);
        }
    }
    if groups.is_empty() {
        ui.weak("No active locks. Use Receive with lock to check rows for replay.");
        if !view.checked_locks.is_empty() && ui.button("Clear checks").clicked() {
            view.checked_locks.clear();
        }
        return;
    }
    ui.add_enabled_ui(!view.loading, |ui| {
        if ui
            .button("Check all")
            .on_hover_text(
                "Check all loaded DLQ messages with active locks, even if hidden by search",
            )
            .clicked()
        {
            view.checked_locks
                .extend(groups.values().flatten().map(|lock| (*lock).to_owned()));
        }
        if ui
            .add_enabled(
                !view.checked_locks.is_empty(),
                egui::Button::new("Clear checks"),
            )
            .clicked()
        {
            view.checked_locks.clear();
        }
        ui.menu_button("Check by reason", |ui| {
            egui::ScrollArea::vertical()
                .max_height(240.0)
                .show(ui, |ui| {
                    for (reason, locks) in &groups {
                        let reason = reason.unwrap_or("No reason recorded");
                        let label = format!(
                            "{} ({})",
                            sift_core::body::bounded_text(reason, 96).replace(['\r', '\n'], " "),
                            locks.len()
                        );
                        if ui
                            .button(label)
                            .on_hover_text(
                                "Add these loaded, locked messages to the replay selection",
                            )
                            .clicked()
                        {
                            view.checked_locks
                                .extend(locks.iter().map(|lock| (*lock).to_owned()));
                            ui.close();
                        }
                    }
                });
        });
    });
    let count = groups
        .values()
        .flatten()
        .filter(|&&lock| view.checked_locks.contains(lock))
        .count();
    replay_action_buttons(ui, ns, source, view, actions, now, count, can_route);
}

#[allow(clippy::too_many_arguments)]
fn replay_action_buttons(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    source: &MessageSource,
    view: &MessagesView,
    actions: &mut Vec<AppAction>,
    now: time::OffsetDateTime,
    count: usize,
    can_route: bool,
) {
    if ui
        .add_enabled(
            !view.loading && count > 0,
            egui::Button::new(format!("Replay checked ({count})…")),
        )
        .clicked()
    {
        actions.push(AppAction::ReplaySelected {
            ns,
            source: source.clone(),
            preview: ReplayPreview::from_view(view, now),
        });
    }
    if can_route
        && ui
            .add_enabled(
                !view.loading && count > 0,
                egui::Button::new("Replay checked to…"),
            )
            .on_hover_text(
                "Choose a destination queue or topic, Copy or Move, and optional overrides",
            )
            .clicked()
    {
        actions.push(AppAction::OpenRoutedReplay {
            ns,
            source: source.clone(),
            preview: Some(ReplayPreview::from_view(view, now)),
        });
    }
}

fn toolbar_row(ui: &mut egui::Ui, title: &str, controls: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal_wrapped(|ui| {
        ui.add_sized(
            [82.0, 0.0],
            egui::Label::new(egui::RichText::new(title).strong()).selectable(false),
        );
        ui.separator();
        controls(ui);
    });
}

fn lock_controls(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    source: &MessageSource,
    view: &mut MessagesView,
    actions: &mut Vec<AppAction>,
    now: time::OffsetDateTime,
    has_eligible: bool,
) {
    let count = view.checked_locks.len();
    if !source.is_dead_letter() && view.rows.iter().any(|row| row.lock_token.is_some()) {
        ui.add_enabled_ui(!view.loading, |ui| {
            if ui
                .button("Check all")
                .on_hover_text(
                    "Check all loaded messages with active locks, including rows hidden by search",
                )
                .clicked()
            {
                view.checked_locks.extend(
                    view.rows
                        .iter()
                        .filter_map(|row| replay_lock(row, now))
                        .map(str::to_owned),
                );
            }
            if ui
                .add_enabled(count > 0, egui::Button::new("Clear checks"))
                .clicked()
            {
                view.checked_locks.clear();
            }
        });
    }
    let count = view.checked_locks.len();
    let inspected = view
        .selected_message()
        .filter(|row| row.lock_token.is_some());
    if count > 0 || inspected.is_some() {
        let active = !view.loading && has_eligible;
        let can_renew =
            active && (count > 0 || inspected.is_some_and(|row| row.locked_until.is_some()));
        let mut request = |action| {
            actions.push(AppAction::ActOnLocks {
                ns,
                source: source.clone(),
                action,
                selected: view.lock_selection(now),
            });
        };
        if ui
            .add_enabled(can_renew, egui::Button::new("Renew lock"))
            .on_hover_text("Ask the broker to extend the PeekLock")
            .clicked()
        {
            request(LockAction::Renew);
        }
        for (hint, disposition) in [
            ("Remove the message", Disposition::Complete),
            ("Release the lock; the message stays", Disposition::Abandon),
            (
                "Set aside; retrievable by sequence number",
                Disposition::Defer,
            ),
            (
                "Move the message to the dead-letter queue with a reason and description",
                Disposition::DeadLetter {
                    reason: None,
                    description: None,
                },
            ),
        ] {
            let dead_letter = matches!(disposition, Disposition::DeadLetter { .. });
            if source.is_dead_letter() && dead_letter {
                continue;
            }
            let label = if dead_letter {
                "Dead-letter…"
            } else {
                disposition.label()
            };
            if ui
                .add_enabled(active, egui::Button::new(label))
                .on_hover_text(hint)
                .on_disabled_hover_text("An active PeekLock is required.")
                .clicked()
            {
                request(LockAction::Settle(disposition));
            }
        }
    }
}

fn message_tools(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    source: &MessageSource,
    view: &MessagesView,
    actions: &mut Vec<AppAction>,
    can_send_to_source: bool,
) {
    if let Some(message) = view.selected_message() {
        if can_send_to_source
            && message.state == MessageState::Scheduled
            && ui
                .button("Cancel scheduled")
                .on_hover_text("Remove this scheduled message")
                .clicked()
        {
            actions.push(AppAction::CancelScheduled {
                ns,
                target: send_target(source),
                sequence_number: message.sequence_number,
            });
        }
        if can_send_to_source
            && ui
                .button(format!("{} Resend…", icon(Icon::Send)))
                .on_hover_text("Compose a new message from this one")
                .clicked()
        {
            actions.push(AppAction::OpenSendDialog {
                ns,
                target: send_target(source),
                prefill: Some(Box::new(message.to_outbound())),
            });
        }
    }
    if !view.deferred_seqs.is_empty()
        && ui
            .add_enabled(
                view.can_fetch(),
                egui::Button::new(format!(
                    "{} Retrieve deferred ({})",
                    icon(Icon::ArchiveRestore),
                    view.deferred_seqs.len()
                )),
            )
            .clicked()
    {
        actions.push(AppAction::ReceiveDeferred {
            ns,
            source: source.clone(),
            sequence_numbers: view.deferred_seqs.clone(),
        });
    }
}

fn destructive_controls(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    source: &MessageSource,
    view: &MessagesView,
    actions: &mut Vec<AppAction>,
    access: MessageAccess,
) {
    let danger = ui.visuals().error_fg_color;
    ui.add_enabled_ui(view.can_fetch(), |ui| {
        ui.menu_button(
            egui::RichText::new("Receive and delete…").color(danger),
            |ui| {
                if ui
                    .button(egui::RichText::new("Receive and delete (destructive)").color(danger))
                    .clicked()
                {
                    actions.push(AppAction::ReceiveMessages {
                        ns,
                        source: source.clone(),
                        mode: ReceiveMode::ReceiveAndDelete,
                        count: view.fetch_count,
                    });
                    ui.close();
                }
            },
        );
    });
    if ui
        .button(egui::RichText::new(format!("{} Purge", icon(Icon::Trash2))).color(danger))
        .on_hover_text("Delete every message in this view")
        .clicked()
    {
        actions.push(AppAction::RequestPurge {
            ns,
            source: source.clone(),
        });
    }
    if source.is_dead_letter()
        && access.can_send_to_source
        && ui
            .button(
                egui::RichText::new(format!("{} Resubmit all", icon(Icon::Undo2))).color(danger),
            )
            .on_hover_text(if matches!(source.entity, sift_backend::EntityPath::Subscription { .. }) {
                "Republish to the parent topic. Its current subscription rules determine delivery."
            } else {
                "Move every dead-letter message back to the entity"
            })
            .clicked()
    {
        actions.push(AppAction::ResubmitAll {
            ns,
            source: source.clone(),
            target: send_target(source),
        });
    }
    if source.is_dead_letter()
        && access.can_route
        && ui
            .button("Move all to…")
            .on_hover_text("Move available dead letters to an explicit queue or topic")
            .clicked()
    {
        actions.push(AppAction::OpenRoutedReplay {
            ns,
            source: source.clone(),
            preview: None,
        });
    }
}

/// Where a resend from this source should go: queues to themselves,
/// subscriptions (and their DLQs) back to the topic.
pub(super) fn send_target(source: &MessageSource) -> sift_backend::EntityPath {
    match &source.entity {
        sift_backend::EntityPath::Subscription { topic, .. } => {
            sift_backend::EntityPath::Topic(topic.clone())
        }
        other => other.clone(),
    }
}

fn message_viewer(
    ui: &mut egui::Ui,
    origin: InspectionSource<'_>,
    view: &mut MessagesView,
    can_pin_rule_sample: bool,
    actions: &mut Vec<AppAction>,
) {
    let Some(index) = view.selected else { return };
    let Some(message) = view.rows.get(index) else {
        view.selected = None;
        return;
    };
    inspect_message(
        ui,
        origin,
        message,
        view.body_generation,
        &mut view.inspector,
        can_pin_rule_sample,
        actions,
    );
}

#[derive(Debug, Default)]
pub(crate) struct MessageInspector {
    payload: super::payload_inspector::PayloadInspector,
    show_base64: bool,
}

#[allow(clippy::too_many_lines)] // header + split panels read best in one function
pub(super) fn inspect_message(
    ui: &mut egui::Ui,
    origin: InspectionSource<'_>,
    message: &SiftMessage,
    generation: uuid::Uuid,
    inspector: &mut MessageInspector,
    can_pin_rule_sample: bool,
    actions: &mut Vec<AppAction>,
) {
    // Borrow the complete payload. Cloning it, base64 detection, and laying
    // out its full text on every frame made megabyte messages unresponsive.
    let raw_body = &message.body;
    let text = raw_body.text.as_deref().unwrap_or_default();
    let key = (
        generation,
        message.sequence_number,
        text.as_ptr() as usize,
        text.len(),
    );
    let cache_id = ui.id().with("body-base64-cache");
    let mut cache = ui
        .data_mut(|data| data.get_temp::<Base64Preview>(cache_id))
        .filter(|cache| cache.key == key)
        .unwrap_or_else(|| {
            let automatic =
                raw_body.format == BodyFormat::Text && text.len() <= MAX_INLINE_TEXT_BYTES;
            Base64Preview {
                key,
                decoded: automatic
                    .then(|| sift_core::body::detect_base64(text))
                    .flatten()
                    .map(std::sync::Arc::new),
                attempted: automatic,
                error: None,
            }
        });
    let decoded = cache.decoded.clone(); // Arc clone, independent of payload size.
    let show_base64 = &mut inspector.show_base64;
    let active_base64 = *show_base64 && decoded.is_some();
    let body = decoded
        .as_deref()
        .filter(|_| active_base64)
        .unwrap_or(raw_body);
    let payload = &mut inspector.payload;
    let content_type = (!active_base64)
        .then_some(message.content_type.as_deref())
        .flatten();
    payload.prepare(
        (key.0, key.1, key.2, key.3, active_base64),
        body,
        content_type,
        active_base64 && raw_body.gzip_source_incomplete(),
    );

    ui.horizontal_wrapped(|ui| {
        ui.label(egui::RichText::new(body.format.label()).strong());
        if raw_body.gzipped {
            ui.label(egui::RichText::new("gzip").weak());
        }
        ui.label(egui::RichText::new(format_size(body.size())).weak());
        if let Some(content_type) = &message.content_type {
            ui.label(egui::RichText::new(content_type).weak());
        }
        ui.separator();
        ui.menu_button(icon(Icon::Download), |ui| {
            let bytes = crate::message_files::body_bytes(message).len();
            let label = if bytes == 0 {
                "Save empty body..."
            } else if raw_body.format == BodyFormat::AmqpValue {
                "Save rendered AMQP value..."
            } else if raw_body.gzipped {
                "Save original gzip body..."
            } else if raw_body.format == BodyFormat::Binary {
                "Save original binary body..."
            } else {
                "Save original body..."
            };
            if ui.button(format!("{label} ({bytes} B)")).clicked() {
                actions.push(AppAction::SaveMessageBody(Box::new((*message).clone())));
                ui.close();
            }
            if ui.button("Save message template...").clicked() {
                actions.push(AppAction::SaveMessageTemplate(Box::new((*message).clone())));
                ui.close();
            }
        })
        .response
        .on_hover_text("Export message");
        let (copy_label, copy_text) = payload.copy_body(body);
        if ui
            .button(format!("{} {copy_label}", icon(Icon::Copy)))
            .clicked()
        {
            let text = copy_text.map_or_else(|| hex_dump(&body.bytes, usize::MAX), str::to_owned);
            ui.ctx().copy_text(text);
        }
        if cache.decoded.is_some() {
            ui.checkbox(show_base64, "Base64")
                .on_hover_text("This body looks like base64 — show the decoded content");
        } else if raw_body.format == BodyFormat::Text
            && !cache.attempted
            && ui
                .button("Decode Base64")
                .on_hover_text("Decode this large body once")
                .clicked()
        {
            cache.attempted = true;
            match sift_core::body::decode_base64(text) {
                Ok(decoded) => {
                    cache.decoded = Some(std::sync::Arc::new(decoded));
                    *show_base64 = true;
                }
                Err(error) => cache.error = Some(error),
            }
        }
        if can_pin_rule_sample {
            super::rule_preview::pin_button(ui, origin.ns, origin.source, message);
        }
        // The embedded demo shares this toolbar but cannot spawn native worker threads.
        if cfg!(not(target_arch = "wasm32")) && raw_body.format != BodyFormat::AmqpValue {
            payload.layers.show(ui, &raw_body.bytes);
        }
    });
    if let Some(error) = &cache.error {
        ui.label(egui::RichText::new(error).weak());
    }
    ui.data_mut(|data| data.insert_temp(cache_id, cache));
    payload.controls(ui, origin, message, body);

    // Body on the left, properties on the right (resizable split). The panel
    // id must be salted per ui (panels keep their own persisted state and
    // don't inherit the id stack), or two visible viewers clash.
    let max_properties = (ui.available_width() - 136.0).max(0.0);
    egui::Panel::right(ui.id().with("message-props"))
        .resizable(true)
        .default_size(280.0_f32.min(max_properties))
        .size_range(max_properties.min(140.0)..=max_properties)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("message-props-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if payload.show_comparison_properties(ui) {
                        return;
                    }
                    egui::CollapsingHeader::new("System properties")
                        .default_open(true)
                        .show(ui, |ui| system_properties(ui, message));
                    if !message.application_properties.is_empty() {
                        egui::CollapsingHeader::new(format!(
                            "Custom properties ({})",
                            message.application_properties.len()
                        ))
                        .default_open(true)
                        .show(ui, |ui| {
                            egui::Grid::new("custom-props")
                                .num_columns(2)
                                .striped(true)
                                .max_col_width(property_column_width(ui))
                                .show(ui, |ui| {
                                    for (key, value) in &message.application_properties {
                                        ui.vertical(|ui| {
                                            ui.label(key);
                                            ui.label(
                                                egui::RichText::new(value.kind().label())
                                                    .weak()
                                                    .small(),
                                            );
                                        });
                                        if value.stored_len() > MAX_INLINE_TEXT_BYTES {
                                            ui.label("Large value — export a template to view it.");
                                        } else {
                                            copyable_property(ui, &value.text());
                                        }
                                        ui.end_row();
                                    }
                                });
                        });
                    }
                });
        });
    egui::CentralPanel::default().show(ui, |ui| {
        payload.show(ui, body);
    });
}

fn property_column_width(ui: &egui::Ui) -> f32 {
    ((ui.available_width() - ui.spacing().item_spacing.x) * 0.5).max(0.0)
}

fn system_properties(ui: &mut egui::Ui, m: &SiftMessage) {
    egui::Grid::new("system-props")
        .num_columns(2)
        .striped(true)
        .max_col_width(property_column_width(ui))
        .show(ui, |ui| {
            let mut row = |label: &str, value: String| {
                ui.label(egui::RichText::new(label).weak());
                if value.is_empty() {
                    ui.monospace("");
                } else {
                    copyable_property(ui, &value);
                }
                ui.end_row();
            };
            row("Sequence number", m.sequence_number.to_string());
            if let Some(sequence) = m.enqueued_sequence_number {
                row("Enqueued sequence number", sequence.to_string());
            }
            row("Message id", m.message_id.clone().unwrap_or_default());
            row("Subject", m.subject.clone().unwrap_or_default());
            row(
                "Correlation id",
                m.correlation_id.clone().unwrap_or_default(),
            );
            row("Session id", m.session_id.clone().unwrap_or_default());
            if let Some(key) = &m.partition_key {
                row("Partition key", key.clone());
            }
            row("To", m.to.clone().unwrap_or_default());
            row("Reply to", m.reply_to.clone().unwrap_or_default());
            if let Some(session) = &m.reply_to_session_id {
                row("Reply-to session", session.clone());
            }
            row(
                "Enqueued",
                m.enqueued_time.map(format_time).unwrap_or_default(),
            );
            row("Expires", m.expires_at.map(format_time).unwrap_or_default());
            if let Some(scheduled) = m.scheduled_enqueue_time {
                row("Scheduled", super::payload_diff::timestamp(scheduled));
            }
            row(
                "Delivery count",
                m.delivery_count.map(|c| c.to_string()).unwrap_or_default(),
            );
            row("State", m.state.label().to_owned());
            if let Some(token) = &m.lock_token {
                row("Lock token", token.clone());
            }
            if let Some(until) = m.locked_until {
                row("Locked until", format_time(until));
            }
            if let Some(source) = &m.dead_letter_source {
                row("DLQ source", source.clone());
            }
        });
    for (label, value) in [
        ("DLQ reason", m.dead_letter_reason.as_deref()),
        (
            "DLQ description",
            m.dead_letter_error_description.as_deref(),
        ),
    ] {
        if let Some(value) = value {
            ui.add_space(4.0);
            ui.label(egui::RichText::new(label).weak());
            copyable_property(ui, value);
        }
    }
}

fn copyable_property(ui: &mut egui::Ui, value: &str) {
    let response = ui
        .add(
            egui::Label::new(egui::RichText::new(value).monospace())
                .wrap()
                .sense(egui::Sense::click()),
        )
        .on_hover_text("Click to copy");
    if response.clicked() {
        ui.ctx().copy_text(value.to_owned());
    }
}

pub(super) use sift_core::triage::{format_size, format_time};

#[cfg(test)]
mod tests {
    use super::*;

    fn show_viewer(ui: &mut egui::Ui, view: &mut MessagesView, actions: &mut Vec<AppAction>) {
        message_viewer(
            ui,
            InspectionSource {
                ns: uuid::Uuid::nil(),
                source: &MessageSource::main(sift_backend::EntityPath::Queue("orders".into())),
                profile_name: "Test",
                environment: None,
            },
            view,
            true,
            actions,
        );
    }

    fn largest_text_shape(shape: &egui::epaint::Shape) -> usize {
        match shape {
            egui::epaint::Shape::Text(text) => text.galley.text().len(),
            egui::epaint::Shape::Vec(shapes) => {
                shapes.iter().map(largest_text_shape).max().unwrap_or(0)
            }
            _ => 0,
        }
    }

    #[test]
    fn large_json_viewer_renders_only_a_page_on_every_frame() {
        let original = format!("{{\"data\":\"{}\"}}", "x".repeat(1_400_000));
        let mut view = MessagesView::new(100);
        view.rows.push(SiftMessage {
            sequence_number: 1,
            message_id: None,
            subject: None,
            content_type: Some("application/json".into()),
            correlation_id: None,
            session_id: None,
            partition_key: None,
            reply_to_session_id: None,
            reply_to: None,
            to: None,
            enqueued_time: None,
            expires_at: None,
            scheduled_enqueue_time: None,
            enqueued_sequence_number: None,
            time_to_live: None,
            delivery_count: None,
            state: MessageState::Active,
            lock_token: None,
            locked_until: None,
            dead_letter_reason: None,
            dead_letter_error_description: None,
            dead_letter_source: None,
            broker_ids: None,
            application_properties: Vec::new(),
            body: sift_core::body::decode(original.clone().into_bytes()),
        });
        view.selected = Some(0);
        let ctx = egui::Context::default();
        crate::icons::install(&ctx);
        let mut actions = Vec::new();
        let started = std::time::Instant::now();
        for frame in 0..20 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 900.0),
                )),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| show_viewer(ui, &mut view, &mut actions));
            let largest = output
                .shapes
                .iter()
                .map(|shape| largest_text_shape(&shape.shape))
                .max()
                .unwrap_or(0);
            assert!(
                largest <= MAX_INLINE_TEXT_BYTES + 3,
                "frame {frame} rendered {largest} bytes in one text layout"
            );
            assert_eq!(view.rows[0].body.text.as_deref(), Some(original.as_str()));
            assert_eq!(view.rows[0].body.bytes.len(), original.len());
        }
        assert!(actions.is_empty());
        eprintln!(
            "1.4 MB JSON: 20 bounded viewer frames {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn base64_cache_refreshes_when_equal_length_payload_reuses_its_allocation() {
        let mut view = MessagesView::new(100);
        view.rows.push(SiftMessage {
            sequence_number: 1,
            message_id: None,
            subject: None,
            content_type: None,
            correlation_id: None,
            session_id: None,
            partition_key: None,
            reply_to_session_id: None,
            reply_to: None,
            to: None,
            enqueued_time: None,
            expires_at: None,
            scheduled_enqueue_time: None,
            enqueued_sequence_number: None,
            time_to_live: None,
            delivery_count: None,
            state: MessageState::Active,
            lock_token: None,
            locked_until: None,
            dead_letter_reason: None,
            dead_letter_error_description: None,
            dead_letter_source: None,
            broker_ids: None,
            application_properties: Vec::new(),
            body: sift_core::body::decode(b"eyJhIjoxfQ==".to_vec()),
        });
        view.selected = Some(0);
        let ctx = egui::Context::default();
        crate::icons::install(&ctx);
        let mut actions = Vec::new();
        for number in 1..=2 {
            if number == 2 {
                let text = view.rows[0].body.text.as_mut().expect("text body");
                let original_pointer = text.as_ptr();
                text.replace_range(.., "eyJhIjoyfQ==");
                assert_eq!(text.as_ptr(), original_pointer, "exercise allocation reuse");
                view.rows[0].body.bytes.copy_from_slice(b"eyJhIjoyfQ==");
                view.invalidate_body_cache();
            }
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 900.0),
                )),
                ..Default::default()
            };
            let mut decoded_text = String::new();
            let _ = ctx.run_ui(input, |ui| {
                show_viewer(ui, &mut view, &mut actions);
                let cache = ui
                    .data_mut(|data| {
                        data.get_temp::<Base64Preview>(ui.id().with("body-base64-cache"))
                    })
                    .expect("preview cache");
                decoded_text = cache
                    .decoded
                    .expect("base64 decoded")
                    .text
                    .clone()
                    .expect("decoded JSON");
            });
            assert!(
                decoded_text.contains(&format!("\"a\": {number}")),
                "cache must decode the current payload"
            );
        }
    }
}
