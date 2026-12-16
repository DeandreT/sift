//! Controls, cached filtering/sorting, and the virtualized grid for
//! already-loaded messages.

use std::hash::{Hash as _, Hasher as _};

mod selection;

use egui_extras::{Column, TableBuilder};
use sift_core::config::{MessageColumn as Field, MessageSort, MessageTableSettings, SortDirection};
use sift_core::message::SiftMessage;
use sift_core::triage::{LoadedQuery, available_fields, column_value, visible_indices};

use crate::icons::{Icon, icon};
use crate::state::{LockCountdown, MessagesView, replay_lock};

const HEADER_HEIGHT: f32 = 22.0;
const ROW_HEIGHT: f32 = 18.0;
const SELECT_COLUMN_WIDTH: f32 = 66.0;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RowCacheKey {
    rows_revision: u64,
    rows_ptr: usize,
    rows_len: usize,
    first_seq: Option<i64>,
    last_seq: Option<i64>,
    has_reason: bool,
    lock_state_hash: u64,
    query: String,
    correlation_filter: Option<String>,
    scope: Option<Field>,
    sort: Option<MessageSort>,
    search_body: bool,
}

/// Cached filtered and sorted row indices for a [`MessagesView`].
///
/// Recomputes only when rows, filter parameters, lock-expiry state, or the
/// active sort specification change — idle frames do zero re-sorting or
/// re-filtering.
#[derive(Debug, Default)]
pub struct MessageTableCache {
    key: Option<RowCacheKey>,
    visible: Vec<usize>,
    searches_body: bool,
    recompute_count: u64,
    pub(crate) anchor: Option<i64>,
    menu: Option<selection::RowMenu>,
}

impl MessageTableCache {
    #[cfg(test)]
    #[must_use]
    pub(crate) fn recompute_count(&self) -> u64 {
        self.recompute_count
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn visible_rows(&self) -> &[usize] {
        &self.visible
    }
}

trait ColumnDisplay {
    fn title(self) -> &'static str;
    fn preferred_width(self) -> f32;
    fn grows(self) -> bool;
    fn cell(self, ui: &mut egui::Ui, message: &SiftMessage, now: time::OffsetDateTime);
}

impl ColumnDisplay for Field {
    fn title(self) -> &'static str {
        self.label()
    }

    fn preferred_width(self) -> f32 {
        match self {
            Self::Sequence | Self::Size => 56.0,
            Self::State => 112.0,
            Self::MessageId | Self::CorrelationId => 120.0,
            Self::Subject | Self::DeadLetterReason => 100.0,
            Self::SessionId => 110.0,
            Self::ContentType => 115.0,
            Self::Enqueued | Self::ExpiresAt | Self::ScheduledEnqueueTime => 130.0,
            Self::Deliveries => 46.0,
        }
    }

    fn grows(self) -> bool {
        matches!(
            self,
            Self::MessageId
                | Self::Subject
                | Self::DeadLetterReason
                | Self::SessionId
                | Self::CorrelationId
                | Self::ContentType
        )
    }

    fn cell(self, ui: &mut egui::Ui, message: &SiftMessage, now: time::OffsetDateTime) {
        let value = column_value(self, message, message.body.size());
        let text = match self {
            Self::DeadLetterReason => {
                // The full reason remains in the inspector.
                let preview = sift_core::body::bounded_text(&value, 512);
                egui::RichText::new(preview.replace(['\n', '\r'], " "))
            }
            Self::Subject => egui::RichText::new(value.as_ref()),
            Self::State if message.lock_token.is_some() => {
                match LockCountdown::for_message(message, now) {
                    Some(LockCountdown::Remaining(seconds)) => {
                        egui::RichText::new(format!("Locked · {seconds}s"))
                            .color(ui.visuals().warn_fg_color)
                    }
                    Some(LockCountdown::Expired) => {
                        egui::RichText::new("Lock expired").color(ui.visuals().error_fg_color)
                    }
                    None => egui::RichText::new(value.as_ref()).color(ui.visuals().warn_fg_color),
                }
            }
            Self::State => egui::RichText::new(value.as_ref()).weak(),
            _ => egui::RichText::new(value.as_ref()).monospace(),
        };
        let response = ui.add(egui::Label::new(text).truncate().selectable(false));
        if matches!(
            self,
            Self::MessageId
                | Self::Subject
                | Self::SessionId
                | Self::CorrelationId
                | Self::ContentType
        ) {
            response.on_hover_text(value);
        }
    }
}

fn cycle_sort(sort: &mut Option<MessageSort>, column: Field) {
    let default_dir = column.default_sort_direction();
    *sort = match *sort {
        Some(active) if active.column == column && active.direction == default_dir => {
            Some(MessageSort {
                column,
                direction: default_dir.toggled(),
            })
        }
        Some(active) if active.column == column => None,
        _ => Some(MessageSort {
            column,
            direction: default_dir,
        }),
    };
}

fn scan_row_flags(
    rows: &[SiftMessage],
    track_locks: bool,
    now: time::OffsetDateTime,
) -> (bool, u64) {
    let mut has_reason = false;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut saw_lock = false;

    for (idx, row) in rows.iter().enumerate() {
        if row.dead_letter_reason.is_some() {
            has_reason = true;
            if !track_locks {
                break;
            }
        }
        if track_locks && row.lock_token.is_some() {
            saw_lock = true;
            idx.hash(&mut hasher);
            let expired = LockCountdown::for_message(row, now) == Some(LockCountdown::Expired);
            expired.hash(&mut hasher);
        }
    }
    let lock_hash = if saw_lock { hasher.finish() } else { 0 };
    (has_reason, lock_hash)
}

fn ensure_visible_rows(view: &mut MessagesView, now: time::OffsetDateTime) -> (bool, Vec<Field>) {
    let track_locks = !view.table.query.trim().is_empty()
        || matches!(
            view.table.sort,
            Some(MessageSort {
                column: Field::State,
                ..
            })
        );
    let (has_reason, lock_state_hash) = scan_row_flags(&view.rows, track_locks, now);
    let fields = available_fields(has_reason);

    let key = RowCacheKey {
        rows_revision: view.rows_revision,
        rows_ptr: view.rows.as_ptr() as usize,
        rows_len: view.rows.len(),
        first_seq: view.rows.first().map(|row| row.sequence_number),
        last_seq: view.rows.last().map(|row| row.sequence_number),
        has_reason,
        lock_state_hash,
        query: view.table.query.clone(),
        correlation_filter: view.correlation_filter.clone(),
        scope: view.table.scope,
        sort: view.table.sort,
        search_body: view.table.search_body,
    };

    if view.row_cache.key.as_ref() != Some(&key) {
        let query = LoadedQuery::parse(&view.table.query);
        view.row_cache.searches_body = query.needs_body(view.table.search_body);
        view.row_cache.visible =
            visible_indices(&view.rows, &fields, &view.table, &query, now, |index| {
                view.rows[index].body.size()
            });
        if let Some(id) = &view.correlation_filter {
            view.row_cache
                .visible
                .retain(|&index| view.rows[index].correlation_id.as_ref() == Some(id));
        }
        view.row_cache.key = Some(key);
        view.row_cache.recompute_count = view.row_cache.recompute_count.saturating_add(1);
    }

    (has_reason, fields)
}

trait TableControls {
    fn show(&mut self, ui: &mut egui::Ui, fields: &[Field]);
}

impl TableControls for MessageTableSettings {
    fn show(&mut self, ui: &mut egui::Ui, fields: &[Field]) {
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("columns-menu")
                .selected_text("Columns")
                .width(64.0)
                .height(380.0)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show_ui(ui, |ui| {
                    column_checkboxes(ui, self, fields, false);
                    ui.separator();
                    ui.label(egui::RichText::new("Additional columns").weak().small());
                    column_checkboxes(ui, self, fields, true);
                    ui.separator();
                    if ui.button("Default columns").clicked() {
                        self.reset_columns();
                        ui.close();
                    }
                    if ui.button("Show all columns").clicked() {
                        self.show_all_columns(fields);
                        ui.close();
                    }
                })
                .response
                .on_hover_text("Hide or restore columns");
            let scope_label = match self.scope {
                Some(field) if !fields.contains(&field) => {
                    format!("{} (unavailable)", field.title())
                }
                Some(field) => field.title().to_owned(),
                None => "All columns".to_owned(),
            };
            egui::ComboBox::from_id_salt("search-column")
                .selected_text(scope_label)
                .height(320.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.scope, None, "All columns");
                    for field in fields.iter().copied() {
                        ui.selectable_value(&mut self.scope, Some(field), field.title());
                    }
                })
                .response
                .on_hover_text("Choose which loaded column to search");
            ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .desired_width(225.0)
                    .hint_text("Search messages"),
            )
            .on_hover_text(
                "Filter loaded messages (supports prop:key=val, prop:key, body:text); does not query the broker",
            );
            let body_toggle = ui
                .selectable_label(self.search_body, "+ Body")
                .on_hover_text("Also search decoded message body text (up to 64 KiB per message)");
            if body_toggle.clicked() {
                self.search_body = !self.search_body;
            }
            if ui
                .add_enabled(!self.query.is_empty(), egui::Button::new("Clear search"))
                .clicked()
            {
                self.query.clear();
            }
        });
    }
}

fn column_checkboxes(
    ui: &mut egui::Ui,
    settings: &mut MessageTableSettings,
    fields: &[Field],
    opt_in: bool,
) {
    for &field in fields {
        if field.is_opt_in() != opt_in {
            continue;
        }
        let visible_count = fields
            .iter()
            .filter(|f| settings.is_column_visible(**f))
            .count();
        let mut visible =
            (visible_count == 0 && !field.is_opt_in()) || settings.is_column_visible(field);
        if ui
            .add_enabled(
                !visible || visible_count != 1,
                egui::Checkbox::new(&mut visible, field.title()),
            )
            .changed()
        {
            if visible_count == 0 {
                settings.hidden.retain(|f| !fields.contains(f));
            }
            settings.set_column_visible(field, visible);
        }
    }
}

pub(crate) fn export_visible_rows(view: &mut MessagesView, now: time::OffsetDateTime) -> &[usize] {
    ensure_visible_rows(view, now);
    &view.row_cache.visible
}

pub(super) fn show(
    ui: &mut egui::Ui,
    view: &mut MessagesView,
    height: f32,
    now: time::OffsetDateTime,
) -> Option<sift_core::message_batch::ExportFormat> {
    let has_reason_preview = view
        .rows
        .iter()
        .any(|message| message.dead_letter_reason.is_some());
    let control_fields = available_fields(has_reason_preview);
    let top = ui.cursor().top();
    // Keep the embedded browser demo's compact toolbar; these controls are for desktop.
    if cfg!(not(target_arch = "wasm32")) {
        view.table.show(ui, &control_fields);
    } else if !view.table.query.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.weak("Filtering loaded messages");
            if ui.small_button("Clear search").clicked() {
                view.table.query.clear();
                view.table.scope = None;
            }
        });
    }
    if let Some(id) = &view.correlation_filter {
        let remove = ui.horizontal(|ui| {
            let remove = ui.small_button("Remove correlation filter").clicked();
            ui.add(egui::Label::new(format!("Exact correlation ID: {id}")).truncate())
                .on_hover_text(id);
            remove
        });
        if remove.inner {
            view.correlation_filter = None;
        }
    }
    let (_, fields) = ensure_visible_rows(view, now);
    view.selected = view
        .selected
        .filter(|index| view.row_cache.visible.contains(index));
    let filtered = (view.correlation_filter.is_some() || !view.table.query.trim().is_empty())
        .then_some(view.row_cache.visible.len());
    show_summary(ui, view, filtered, now);
    let mut columns: Vec<_> = fields
        .iter()
        .copied()
        .filter(|field| view.table.is_column_visible(*field))
        .collect();
    // A saved view can hide every currently available column if its only
    // visible column is DLQ reason. Show a usable grid without changing the view.
    if columns.is_empty() {
        columns.extend(fields.iter().copied().filter(|field| !field.is_opt_in()));
    }
    if columns.is_empty() {
        columns.extend_from_slice(&fields);
    }
    let height = (height - (ui.cursor().top() - top)).max(0.0);
    let checkboxes = view.rows.iter().any(|row| row.lock_token.is_some());
    let export = grid(ui, view, height, &columns, now, checkboxes);
    if !view.loading && view.row_cache.visible.is_empty() {
        ui.label(
            egui::RichText::new(if view.rows.is_empty() {
                "No messages loaded — use Peek."
            } else if view.correlation_filter.is_some() {
                "No matches in loaded messages — remove the correlation filter or adjust search."
            } else {
                "No matches — clear search to show all loaded messages."
            })
            .weak(),
        );
    }
    export
}

fn show_summary(
    ui: &mut egui::Ui,
    view: &MessagesView,
    filtered: Option<usize>,
    now: time::OffsetDateTime,
) {
    ui.horizontal_wrapped(|ui| {
        let loaded = view.rows.len();
        let counts = filtered.map_or_else(
            || format!("{loaded} loaded messages"),
            |count| format!("Showing {count} of {loaded} loaded messages"),
        );
        ui.label(egui::RichText::new(counts).strong());
        if view.row_cache.searches_body {
            ui.weak(format!(
                "Body search: first {} KiB per message",
                sift_core::triage::MAX_BODY_SEARCH_BYTES / 1024
            ));
        }
        ui.separator();
        if let Some(message) = view.selected_message() {
            ui.label(format!(
                "Inspecting #{} · {}",
                message.sequence_number,
                message.state.label()
            ));
            match LockCountdown::for_message(message, now) {
                Some(LockCountdown::Remaining(seconds)) => {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        format!("Lock: {seconds}s remaining"),
                    );
                }
                Some(LockCountdown::Expired) => {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        "Lock expired · Receive again to settle",
                    );
                }
                None if message.lock_token.is_some() => {
                    ui.colored_label(ui.visuals().warn_fg_color, "Locked · Expiry unavailable");
                }
                None => {}
            }
        } else {
            ui.weak("Not inspecting a message");
        }
        super::checked_rows::show(ui, view, &view.row_cache.visible, now);
    });
}

#[allow(clippy::too_many_lines)] // header sorting + virtualized row rendering share layout math
fn grid(
    ui: &mut egui::Ui,
    view: &mut MessagesView,
    height: f32,
    columns: &[Field],
    now: time::OffsetDateTime,
    checkboxes: bool,
) -> Option<sift_core::message_batch::ExportFormat> {
    let focus = ui.interact(
        egui::Rect::from_min_size(
            ui.cursor().min,
            egui::vec2(ui.available_width(), HEADER_HEIGHT),
        ),
        ui.make_persistent_id("message-grid-focus"),
        egui::Sense::focusable_noninteractive(),
    );
    focus.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, "Message rows"));
    let active_theme = super::theme::current(ui.ctx());
    let palette = active_theme.palette();
    let (scroll_to, keyboard_menu) = selection::navigate(ui, &focus, view);
    // An offscreen target won't be rendered until the scroll takes effect
    // next frame. Use the grid as the keyboard anchor in that case.
    let mut open_menu = keyboard_menu.map(|index| (index, focus.rect.left_bottom()));
    let start_width = ui.available_width();
    let spacing = ui.spacing().item_spacing.x;
    let gutter = ui.spacing().scroll.allocated_width();
    let selection_width = if checkboxes {
        SELECT_COLUMN_WIDTH + spacing
    } else {
        0.0
    };
    let preferred_total = selection_width
        + columns
            .iter()
            .map(|field| field.preferred_width() + spacing)
            .sum::<f32>();
    // There are at most 13 columns; these counts are safely representable as points.
    #[allow(clippy::cast_precision_loss)]
    let extra = (start_width - preferred_total - gutter - 8.0).max(0.0)
        / columns.iter().filter(|field| field.grows()).count().max(1) as f32;
    let mut clicked_sort = None;
    let result = egui::ScrollArea::horizontal()
        .id_salt("message-grid-horizontal")
        .auto_shrink([false, true])
        .scroll_source(egui::scroll_area::ScrollSource {
            drag: egui::scroll_area::DragScroll::Never,
            ..Default::default()
        })
        .show(ui, |ui| {
            let mut table = TableBuilder::new(ui)
                .id_salt((columns, checkboxes))
                .striped(true)
                .resizable(true)
                .sense(egui::Sense::CLICK)
                .min_scrolled_height(0.0)
                .max_scroll_height((height - HEADER_HEIGHT - gutter).max(ROW_HEIGHT));
            if checkboxes {
                table = table.column(Column::exact(SELECT_COLUMN_WIDTH).clip(true));
            }
            for field in columns {
                let width = field.preferred_width() + if field.grows() { extra } else { 0.0 };
                // Clip after resizing rather than letting the content force widths.
                // A remainder in the last position is never resizable in TableBuilder.
                table = table.column(Column::initial(width).at_least(28.0).clip(true));
            }
            if let Some(position) = scroll_to {
                table = table.scroll_to_row(position, None).animate_scrolling(false);
            }
            let current_sort = view.table.sort;
            table
                .header(HEADER_HEIGHT, |mut row| {
                    if checkboxes {
                        row.col(|ui| {
                            ui.strong("For action").on_hover_text(
                                "Check held locks for settlement or replay. Click the row to inspect it.",
                            );
                        });
                    }
                    for &field in columns {
                        row.col(|ui| {
                            if sort_header_button(ui, field, current_sort) {
                                clicked_sort = Some(field);
                            }
                        });
                    }
                })
                .body(|mut body| {
                    let painter = body.ui_mut().painter().clone();
                    let visible_len = view.row_cache.visible.len();
                    body.rows(ROW_HEIGHT, visible_len, |mut row| {
                        let index = view.row_cache.visible[row.index()];
                        let inspected = view.selected == Some(index);
                        let selected = view.row_selection.contains(&view.rows[index].sequence_number);
                        row.set_selected(selected);
                        let mut checkbox_clicked = false;
                        let mut selected_cells = egui::Rect::NOTHING;
                        if checkboxes {
                            row.col(|ui| {
                                if inspected {
                                    selected_cells = selected_cells.union(ui.max_rect());
                                }
                                checkbox_clicked |= lock_checkbox(ui, view, index, now);
                            });
                        }
                        for field in columns {
                            row.col(|ui| {
                                if inspected {
                                    selected_cells = selected_cells.union(ui.max_rect());
                                }
                                if selected {
                                    let visuals = ui.visuals_mut();
                                    visuals.weak_text_color =
                                        Some(super::theme::rgb(palette.selection_muted));
                                    // The visible state label still identifies a lock or its expiry.
                                    visuals.warn_fg_color = super::theme::rgb(palette.selection_fg);
                                    visuals.error_fg_color = visuals.warn_fg_color;
                                }
                                field.cell(ui, &view.rows[index], now);
                            });
                        }
                        let response = row.response();
                        if inspected {
                            painter.rect_stroke(
                                selected_cells,
                                0.0,
                                egui::Stroke::new(1.5, super::theme::rgb(palette.selection_border)),
                                egui::StrokeKind::Inside,
                            );
                        }
                        if response.secondary_clicked() {
                            focus.request_focus();
                            if !selected {
                                selection::select(view, index, egui::Modifiers::NONE);
                            }
                            open_menu = Some((index, response.interact_pointer_pos().unwrap_or(response.rect.center())));
                        } else if checkbox_clicked {
                            focus.request_focus();
                        } else if response.clicked() {
                            selection::select(view, index, response.ctx.input(|i| i.modifiers));
                            focus.request_focus();
                            response.ctx.request_repaint();
                        }
                        if keyboard_menu == Some(index) {
                            open_menu = Some((index, response.rect.intersect(response.ctx.content_rect()).left_center()));
                        }
                    });
                });
            // Leave a few points after the rightmost divider so it can be dragged.
            ui.set_min_width(ui.min_rect().width() + 6.0);
        });
    if let Some(field) = clicked_sort {
        cycle_sort(&mut view.table.sort, field);
        ui.ctx().request_repaint();
    }
    if focus.has_focus() {
        ui.painter().rect_stroke(
            result.inner_rect,
            1.0,
            egui::Stroke::new(1.5, super::theme::rgb(palette.focus_ring)),
            egui::StrokeKind::Inside,
        );
    }
    selection::menu(ui, &focus, view, now, open_menu)
}

fn sort_header_button(ui: &mut egui::Ui, field: Field, current: Option<MessageSort>) -> bool {
    let title = field.title();
    let active_dir = current.filter(|s| s.column == field).map(|s| s.direction);
    let display = match active_dir {
        Some(SortDirection::Ascending) => format!("{title} {}", icon(Icon::ArrowUp)),
        Some(SortDirection::Descending) => format!("{title} {}", icon(Icon::ArrowDown)),
        None => title.to_owned(),
    };
    let accessible = match active_dir {
        Some(SortDirection::Ascending) => format!("{title} ↑"),
        Some(SortDirection::Descending) => format!("{title} ↓"),
        None => title.to_owned(),
    };
    let default_dir = field.default_sort_direction();
    let hover = match active_dir {
        Some(dir) if dir == default_dir => match dir.toggled() {
            SortDirection::Ascending => {
                format!("Sorted by {title} descending — click to sort ascending")
            }
            SortDirection::Descending => {
                format!("Sorted by {title} ascending — click to sort descending")
            }
        },
        Some(SortDirection::Ascending) => {
            format!("Sorted by {title} ascending — click to clear sort")
        }
        Some(SortDirection::Descending) => {
            format!("Sorted by {title} descending — click to clear sort")
        }
        None => match default_dir {
            SortDirection::Ascending => format!("Sort by {title} ascending"),
            SortDirection::Descending => format!("Sort by {title} descending"),
        },
    };
    let bg_slot = ui.painter().add(egui::Shape::Noop);
    let response = ui
        .add(
            egui::Label::new(egui::RichText::new(display).strong())
                .truncate()
                .selectable(false)
                .sense(egui::Sense::click()),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(hover);
    if response.hovered() {
        ui.painter().set(
            bg_slot,
            egui::Shape::rect_filled(
                response.rect.expand2(egui::vec2(2.0, 1.0)),
                2.0,
                ui.visuals().widgets.hovered.weak_bg_fill,
            ),
        );
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &accessible));
    response.clicked()
}

fn lock_checkbox(
    ui: &mut egui::Ui,
    view: &mut MessagesView,
    index: usize,
    now: time::OffsetDateTime,
) -> bool {
    let message = &view.rows[index];
    let lock = message.lock_token.as_deref();
    let mut checked = lock.is_some_and(|lock| view.checked_locks.contains(lock));
    let label = format!("Check #{} for action", message.sequence_number);
    let busy = view.loading || view.replay_pending || view.lock_operation_pending();
    let response = ui.add_enabled(
        !busy && (checked || replay_lock(message, now).is_some()),
        egui::Checkbox::without_text(&mut checked),
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Checkbox,
            response.enabled(),
            checked,
            &label,
        )
    });
    let clicked = response.clicked();
    response
        .on_hover_text(label)
        .on_disabled_hover_text(if busy {
            "Wait for the current operation to finish."
        } else if lock.is_some() {
            "Lock expired. Use Receive with lock to obtain a new lock."
        } else {
            "This row has no lock. Use Receive with lock to check it for actions."
        });
    if clicked && let Some(lock) = lock {
        if checked {
            view.checked_locks.insert(lock.to_owned());
        } else {
            view.checked_locks.remove(lock);
        }
        ui.ctx().request_repaint();
    }
    clicked
}

#[cfg(test)]
mod tests {
    use sift_core::message::MessageState;

    use super::*;

    fn message(seq: i64) -> SiftMessage {
        SiftMessage {
            sequence_number: seq,
            message_id: Some(format!("msg-{seq:04}")),
            subject: Some(format!("subject-{seq}")),
            content_type: Some("application/json".into()),
            correlation_id: None,
            session_id: None,
            partition_key: None,
            reply_to_session_id: None,
            reply_to: None,
            to: None,
            enqueued_time: Some(time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(seq)),
            expires_at: None,
            scheduled_enqueue_time: None,
            enqueued_sequence_number: None,
            time_to_live: None,
            delivery_count: Some(1),
            state: MessageState::Active,
            lock_token: None,
            locked_until: None,
            dead_letter_reason: None,
            dead_letter_error_description: None,
            dead_letter_source: None,
            broker_ids: None,
            application_properties: Vec::new(),
            body: sift_core::body::decode(format!(r#"{{"seq":{seq}}}"#).into_bytes()),
        }
    }

    #[test]
    fn exact_correlation_and_search_compose_across_repeek() {
        let mut view = MessagesView::new(100);
        let now = time::OffsetDateTime::UNIX_EPOCH;
        let mut first = message(1);
        let mut second = message(2);
        let id = "req-12 body:literal";
        first.correlation_id = Some(id.into());
        second.correlation_id = Some(id.into());
        view.replace_rows(vec![first, second]);
        view.table.query = "subject-2".into();
        view.correlation_filter = Some(id.into());
        assert_eq!(export_visible_rows(&mut view, now), &[1]);
        assert!(!view.row_cache.searches_body);

        view.selected = Some(1);
        view.apply_peek(vec![message(2)], None, false);
        assert_eq!(view.selected, None);
        let no_rows: &[usize] = &[];
        assert_eq!(export_visible_rows(&mut view, now), no_rows);
        view.correlation_filter = None;
        assert_eq!(export_visible_rows(&mut view, now), &[0]);
    }

    #[test]
    fn sorting_orders_numeric_timestamp_and_text_columns_with_missing_last() {
        let base = time::OffsetDateTime::UNIX_EPOCH + time::Duration::hours(10);
        let mut a = message(30);
        a.delivery_count = Some(5);
        a.body = sift_core::body::decode(b"small".to_vec());
        a.session_id = Some("beta".into());
        a.scheduled_enqueue_time = Some(base + time::Duration::minutes(20));

        let mut b = message(10);
        b.delivery_count = Some(12);
        b.body = sift_core::body::decode(vec![b'x'; 2048]);
        b.session_id = None;
        b.scheduled_enqueue_time = None;

        let mut c = message(20);
        c.delivery_count = Some(5); // ties with `a` -> tie-break by sequence_number (20 < 30)
        c.body = sift_core::body::decode(vec![b'y'; 512]);
        c.session_id = Some("Alpha".into());
        c.scheduled_enqueue_time = Some(base + time::Duration::minutes(5));

        let mut view = MessagesView::new(100);
        view.replace_rows(vec![a, b, c]);
        let now = time::OffsetDateTime::now_utc();

        // Deliveries desc: 12 (seq 10), then tie 5 -> seq 20 before seq 30.
        view.table.sort = Some(MessageSort {
            column: Field::Deliveries,
            direction: SortDirection::Descending,
        });
        ensure_visible_rows(&mut view, now);
        let seqs = |v: &MessagesView| -> Vec<i64> {
            v.row_cache
                .visible_rows()
                .iter()
                .map(|&i| v.rows[i].sequence_number)
                .collect()
        };
        assert_eq!(seqs(&view), vec![10, 20, 30]);

        // Size desc: 2048 (seq 10), 512 (seq 20), 5 (seq 30).
        view.table.sort = Some(MessageSort {
            column: Field::Size,
            direction: SortDirection::Descending,
        });
        ensure_visible_rows(&mut view, now);
        assert_eq!(seqs(&view), vec![10, 20, 30]);

        // SessionId asc & desc: missing `None` (seq 10) stays last in both directions.
        view.table.sort = Some(MessageSort {
            column: Field::SessionId,
            direction: SortDirection::Ascending,
        });
        ensure_visible_rows(&mut view, now);
        assert_eq!(seqs(&view), vec![20, 30, 10]);

        view.table.sort = Some(MessageSort {
            column: Field::SessionId,
            direction: SortDirection::Descending,
        });
        ensure_visible_rows(&mut view, now);
        assert_eq!(seqs(&view), vec![30, 20, 10]);

        // ScheduledEnqueueTime asc: +5m (seq 20), +20m (seq 30), None (seq 10).
        view.table.sort = Some(MessageSort {
            column: Field::ScheduledEnqueueTime,
            direction: SortDirection::Ascending,
        });
        ensure_visible_rows(&mut view, now);
        assert_eq!(seqs(&view), vec![20, 30, 10]);
    }

    #[test]
    fn prop_and_body_filters_match_case_insensitively_and_compose() {
        let mut m1 = message(1);
        m1.application_properties = vec![
            ("Tenant".into(), "Acme-Prod".into()),
            ("RetryCount".into(), "3".into()),
            ("Failure".into(), "Gateway timed out".into()),
        ];
        m1.body = sift_core::body::decode(br#"{"orderId":"ORD-9001","status":"FAILED"}"#.to_vec());

        let mut m2 = message(2);
        m2.application_properties = vec![("Tenant".into(), "Globex".into())];
        m2.body = sift_core::body::decode(br#"{"orderId":"ORD-9002","status":"ok"}"#.to_vec());

        let mut m3 = message(3);
        m3.body = sift_core::body::decode(b"plain text timeout marker".to_vec());

        let mut view = MessagesView::new(100);
        view.replace_rows(vec![m1, m2, m3]);
        let now = time::OffsetDateTime::now_utc();
        let matched = |v: &mut MessagesView| -> Vec<i64> {
            ensure_visible_rows(v, now);
            v.row_cache
                .visible_rows()
                .iter()
                .map(|&i| v.rows[i].sequence_number)
                .collect()
        };

        // prop:key=val (case-insensitive key exact, value substring)
        view.table.query = "prop:tenant=acme".into();
        assert_eq!(matched(&mut view), vec![1]);

        // prop:key (case-insensitive key substring)
        view.table.query = "prop:retry".into();
        assert_eq!(matched(&mut view), vec![1]);

        // Quoted value with space
        view.table.query = r#"prop:failure="timed out""#.into();
        assert_eq!(matched(&mut view), vec![1]);

        // body: substring (matches compact JSON too!)
        view.table.query = r#"body:"orderId":"ORD-9002""#.into();
        assert_eq!(matched(&mut view), vec![2]);

        // Composed prop: + body:
        view.table.query = "prop:tenant=acme body:failed".into();
        assert_eq!(matched(&mut view), vec![1]);

        // Plain-text + Body toggle
        view.table.query = "timeout marker".into();
        view.table.search_body = false;
        assert_eq!(matched(&mut view), Vec::<i64>::new());

        view.table.search_body = true;
        assert_eq!(matched(&mut view), vec![3]);
    }

    #[test]
    fn large_batch_cache_avoids_per_frame_recomputation_across_2500_rows() {
        let count = 2_500_i64;
        let rows: Vec<SiftMessage> = (0..count)
            .map(|i| {
                let mut m = message(i);
                m.delivery_count = Some(u32::try_from((i * 7) % 19).expect("small modulo"));
                m.session_id = Some(format!("session-{:03}", i % 50));
                m.application_properties = vec![
                    (
                        "tenant".into(),
                        if i % 5 == 0 {
                            "acme".into()
                        } else {
                            "contoso".into()
                        },
                    ),
                    ("tier".into(), "gold".into()),
                ];
                let payload = if i % 10 == 0 {
                    format!(r#"{{"order":"ORD-{i}","error":"checkout_timeout"}}"#)
                } else {
                    format!(r#"{{"order":"ORD-{i}","status":"ok"}}"#)
                };
                m.body = sift_core::body::decode(payload.into_bytes());
                m
            })
            .collect();

        let mut view = MessagesView::new(100);
        view.replace_rows(rows);
        view.table.sort = Some(MessageSort {
            column: Field::Deliveries,
            direction: SortDirection::Descending,
        });
        view.table.query = "prop:tenant=acme body:checkout_timeout".into();

        let ctx = egui::Context::default();
        crate::icons::install(&ctx);
        let now = time::OffsetDateTime::now_utc();

        // First frame computes filter + sort once.
        let render_frame = |view: &mut MessagesView| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1100.0, 600.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| {
                show(ui, view, 500.0, now);
            });
        };

        render_frame(&mut view);
        assert_eq!(view.row_cache.recompute_count(), 1);
        assert_eq!(view.row_cache.visible_rows().len(), 250);
        selection::select(&mut view, 0, egui::Modifiers::NONE);
        let last = *view.row_cache.visible_rows().last().unwrap();
        selection::select(&mut view, last, egui::Modifiers::SHIFT);
        assert!(
            view.row_selection
                .contains(&view.rows[last].sequence_number)
        );
        // Verify sorted order (highest delivery count first).
        let deliveries: Vec<u32> = view
            .row_cache
            .visible_rows()
            .iter()
            .map(|&idx| view.rows[idx].delivery_count.unwrap_or(0))
            .collect();
        assert!(deliveries.windows(2).all(|w| w[0] >= w[1]));

        // 30 idle frames (including changing selection) must not recompute sort or filter.
        for frame in 0..30 {
            if frame == 10 {
                view.selected = view.row_cache.visible_rows().first().copied();
            }
            render_frame(&mut view);
        }
        assert_eq!(
            view.row_cache.recompute_count(),
            1,
            "idle and selection frames must reuse cached sorted/filtered indices"
        );

        // Changing sort triggers exactly one recomputation.
        view.table.sort = Some(MessageSort {
            column: Field::Sequence,
            direction: SortDirection::Descending,
        });
        render_frame(&mut view);
        assert_eq!(view.row_cache.recompute_count(), 2);
        assert_eq!(
            view.rows[view.row_cache.visible_rows()[0]].sequence_number,
            2490
        );
        for _ in 0..10 {
            render_frame(&mut view);
        }
        assert_eq!(view.row_cache.recompute_count(), 2);

        // Changing query triggers exactly one recomputation.
        view.table.query = "prop:tenant=acme".into();
        render_frame(&mut view);
        assert_eq!(view.row_cache.recompute_count(), 3);
        assert_eq!(view.row_cache.visible_rows().len(), 500);
    }

    #[test]
    fn bounded_body_search_scans_prefix_without_stalling_on_large_payload() {
        use sift_core::triage::MAX_BODY_SEARCH_BYTES;

        let mut msg = message(1);
        let mut huge = String::with_capacity(MAX_BODY_SEARCH_BYTES + 1024);
        huge.push_str("prefix-marker ");
        huge.push_str(&"a".repeat(MAX_BODY_SEARCH_BYTES));
        huge.push_str(" tail-past-bound");
        msg.body = sift_core::body::decode(huge.into_bytes());

        let rows = [msg];
        let fields = available_fields(false);
        let matches = |query: &str| {
            visible_indices(
                &rows,
                &fields,
                &MessageTableSettings::default(),
                &LoadedQuery::parse(query),
                time::OffsetDateTime::UNIX_EPOCH,
                |index| rows[index].body.size(),
            )
        };
        assert_eq!(matches("body:prefix-marker"), [0]);
        assert_eq!(matches("body:tail-past-bound"), [] as [usize; 0]);
    }

    #[test]
    fn hovering_sortable_header_paints_highlight_behind_text() {
        let ctx = egui::Context::default();
        crate::icons::install(&ctx);
        let run = |pointer: Option<egui::Pos2>| {
            let mut events = Vec::new();
            if let Some(pos) = pointer {
                events.push(egui::Event::PointerMoved(pos));
            }
            let mut rect = egui::Rect::NOTHING;
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(400.0, 120.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let response = ui.scope(|ui| {
                        let _ = sort_header_button(ui, Field::Sequence, None);
                    });
                    rect = response.response.rect;
                },
            );
            (output, rect)
        };

        let (_, rect) = run(None);
        let (hovered_output, _) = run(Some(rect.center()));
        let hover_fill = ctx.global_style().visuals.widgets.hovered.weak_bg_fill;

        let mut flat = Vec::new();
        for clipped in &hovered_output.shapes {
            match &clipped.shape {
                egui::Shape::Vec(nested) => flat.extend(nested.iter()),
                other => flat.push(other),
            }
        }
        let bg_pos = flat
            .iter()
            .position(|shape| matches!(shape, egui::Shape::Rect(r) if r.fill == hover_fill))
            .expect("hover background rect must be painted");
        let text_pos = flat
            .iter()
            .position(|shape| matches!(shape, egui::Shape::Text(t) if t.galley.text() == "Seq"))
            .expect("header label text must be painted");
        assert!(
            bg_pos < text_pos,
            "hover fill (index {bg_pos}) must paint behind header text (index {text_pos})"
        );
    }

    #[test]
    fn selected_message_paints_an_outline_even_without_grid_focus() {
        use super::super::theme::{ThemeCache, rgb};
        use sift_core::config::ThemePreference;
        let ctx = egui::Context::default();
        let (theme, _) = ThemeCache::default().sync(
            &ctx,
            ThemePreference::Light,
            "sift-dark",
            "high-contrast-light",
            &[],
            None,
        );
        let mut view = MessagesView::new(20);
        view.replace_rows(vec![message(1), message(2)]);
        view.selected = Some(1);
        let now = time::OffsetDateTime::UNIX_EPOCH;
        let columns = [Field::Sequence, Field::Subject];
        ensure_visible_rows(&mut view, now);
        let render = |view: &mut MessagesView| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(420.0, 160.0),
                    )),
                    ..egui::RawInput::default()
                },
                |ui| {
                    grid(ui, view, 120.0, &columns, now, false);
                },
            )
        };
        let _ = render(&mut view);
        let output = render(&mut view);
        let outlined: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|clipped| {
                if let egui::Shape::Rect(rect) = &clipped.shape
                    && rect.stroke.color == rgb(theme.palette().selection_border)
                {
                    Some(rect.rect)
                } else {
                    None
                }
            })
            .collect();
        assert!(
            outlined
                .iter()
                .any(|rect| { (rect.height() - ROW_HEIGHT).abs() < 1.0 && rect.width() > 200.0 }),
            "expected a row-wide outline, painted {outlined:?}"
        );
    }

    #[test]
    fn cache_invalidates_when_lock_expires_for_state_sort_and_lock_search() {
        let deadline = time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(100);
        let mut first = message(1);
        first.lock_token = Some("lock-1".into());
        first.locked_until = Some(deadline + time::Duration::seconds(60));

        let mut second = message(2);
        second.lock_token = Some("lock-2".into());
        second.locked_until = Some(deadline);

        let mut view = MessagesView::new(100);
        view.replace_rows(vec![first, second]);
        view.table.sort = Some(MessageSort {
            column: Field::State,
            direction: SortDirection::Ascending,
        });

        // Before deadline: both locks are active, cache hits across advancing timestamps.
        ensure_visible_rows(&mut view, deadline - time::Duration::seconds(10));
        assert_eq!(view.row_cache.recompute_count(), 1);
        assert_eq!(view.row_cache.visible_rows(), &[0, 1]);
        ensure_visible_rows(&mut view, deadline - time::Duration::seconds(1));
        assert_eq!(view.row_cache.recompute_count(), 1);

        // At deadline: second lock expires (rank 0) and moves ahead of first (rank 1).
        ensure_visible_rows(&mut view, deadline);
        assert_eq!(view.row_cache.recompute_count(), 2);
        assert_eq!(view.row_cache.visible_rows(), &[1, 0]);

        // "lock expired" query also invalidates cleanly across the deadline.
        view.table.sort = None;
        view.table.query = "lock expired".into();
        ensure_visible_rows(&mut view, deadline - time::Duration::seconds(5));
        assert_eq!(view.row_cache.visible_rows(), &[] as &[usize]);
        ensure_visible_rows(&mut view, deadline);
        assert_eq!(view.row_cache.visible_rows(), &[1]);
    }
}
