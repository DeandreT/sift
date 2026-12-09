//! Controls and the virtualized grid for already-loaded messages.

use std::borrow::Cow;

use egui_extras::{Column, TableBuilder};
use sift_core::config::{MessageColumn as Field, MessageTableSettings};
use sift_core::message::SiftMessage;

use crate::state::{LockCountdown, MessagesView, replay_lock};
use crate::ui::messages_view::{format_size, format_time};

const HEADER_HEIGHT: f32 = 20.0;
const ROW_HEIGHT: f32 = 18.0;
const REPLAY_COLUMN_WIDTH: f32 = 44.0;

const FIELDS: [Field; 8] = [
    Field::Sequence,
    Field::State,
    Field::MessageId,
    Field::Subject,
    Field::Enqueued,
    Field::Size,
    Field::Deliveries,
    Field::DeadLetterReason,
];

trait ColumnDisplay {
    fn title(self) -> &'static str;
    fn preferred_width(self) -> f32;
    fn grows(self) -> bool;
    fn value(self, message: &SiftMessage) -> Cow<'_, str>;
    fn matches(self, message: &SiftMessage, needle: &str, now: time::OffsetDateTime) -> bool;
    fn cell(self, ui: &mut egui::Ui, message: &SiftMessage, now: time::OffsetDateTime);
}

impl ColumnDisplay for Field {
    fn title(self) -> &'static str {
        match self {
            Self::Sequence => "Seq",
            Self::State => "State",
            Self::MessageId => "Message id",
            Self::Subject => "Subject",
            Self::Enqueued => "Enqueued (UTC)",
            Self::Size => "Size",
            Self::Deliveries => "Dlv",
            Self::DeadLetterReason => "DLQ reason",
        }
    }

    fn preferred_width(self) -> f32 {
        match self {
            Self::Sequence => 56.0,
            Self::State => 112.0,
            Self::MessageId => 120.0,
            Self::Subject | Self::DeadLetterReason => 100.0,
            Self::Enqueued => 130.0,
            Self::Size => 52.0,
            Self::Deliveries => 28.0,
        }
    }

    fn grows(self) -> bool {
        matches!(
            self,
            Self::MessageId | Self::Subject | Self::DeadLetterReason
        )
    }

    fn value(self, message: &SiftMessage) -> Cow<'_, str> {
        match self {
            Self::Sequence => message.sequence_number.to_string().into(),
            Self::State if message.lock_token.is_some() => "Locked".into(),
            Self::State => message.state.label().into(),
            Self::MessageId => message.message_id.as_deref().unwrap_or("—").into(),
            Self::Subject => message.subject.as_deref().unwrap_or("—").into(),
            Self::Enqueued => message
                .enqueued_time
                .map_or(Cow::Borrowed("—"), |t| format_time(t).into()),
            Self::Size => format_size(message.body.size()).into(),
            Self::Deliveries => message
                .delivery_count
                .map_or(Cow::Borrowed("—"), |count| count.to_string().into()),
            Self::DeadLetterReason => message.dead_letter_reason.as_deref().unwrap_or("—").into(),
        }
    }

    fn matches(self, message: &SiftMessage, needle: &str, now: time::OffsetDateTime) -> bool {
        // "Locked" also finds expired deliveries so the timer does not pull
        // a selected row out of an operator's existing lock search.
        self.value(message).to_lowercase().contains(needle)
            || (self == Self::State
                && "lock expired".contains(needle)
                && LockCountdown::for_message(message, now) == Some(LockCountdown::Expired))
    }

    fn cell(self, ui: &mut egui::Ui, message: &SiftMessage, now: time::OffsetDateTime) {
        let value = self.value(message);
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
        if matches!(self, Self::MessageId | Self::Subject) {
            response.on_hover_text(value);
        }
    }
}

trait TableControls {
    fn show(&mut self, ui: &mut egui::Ui, fields: &[Field]);
    fn matching_rows(
        &self,
        fields: &[Field],
        rows: &[SiftMessage],
        now: time::OffsetDateTime,
    ) -> Vec<usize>;
}

impl TableControls for MessageTableSettings {
    fn show(&mut self, ui: &mut egui::Ui, fields: &[Field]) {
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("columns-menu")
                .selected_text("Columns")
                .width(64.0)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show_ui(ui, |ui| {
                    for field in fields.iter().copied() {
                        let visible_count =
                            fields.iter().filter(|f| !self.hidden.contains(f)).count();
                        let mut visible = visible_count == 0 || !self.hidden.contains(&field);
                        if ui
                            .add_enabled(
                                !visible || visible_count != 1,
                                egui::Checkbox::new(&mut visible, field.title()),
                            )
                            .changed()
                        {
                            if visible_count == 0 {
                                self.hidden.retain(|f| !fields.contains(f));
                            }
                            if visible {
                                self.hidden.retain(|f| *f != field);
                            } else {
                                self.hidden.push(field);
                            }
                        }
                    }
                    if ui.button("Show all columns").clicked() {
                        self.hidden.clear();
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
                    .desired_width(145.0)
                    .hint_text("Search messages"),
            )
            .on_hover_text("Filter loaded messages; does not query the broker");
            if ui
                .add_enabled(!self.query.is_empty(), egui::Button::new("Clear search"))
                .clicked()
            {
                self.query.clear();
            }
        });
    }

    fn matching_rows(
        &self,
        fields: &[Field],
        rows: &[SiftMessage],
        now: time::OffsetDateTime,
    ) -> Vec<usize> {
        let needle = self.query.trim().to_lowercase();
        if !needle.is_empty() && self.scope.is_some_and(|field| !fields.contains(&field)) {
            return Vec::new();
        }
        let scope = if self.scope.is_some() {
            self.scope.as_slice()
        } else {
            fields
        };
        rows.iter()
            .enumerate()
            .filter_map(|(index, message)| {
                (needle.is_empty()
                    || scope
                        .iter()
                        .any(|field| field.matches(message, &needle, now)))
                .then_some(index)
            })
            .collect()
    }
}

pub(super) fn show(
    ui: &mut egui::Ui,
    view: &mut MessagesView,
    height: f32,
    now: time::OffsetDateTime,
    dead_letter: bool,
) {
    let has_reason = view
        .rows
        .iter()
        .any(|message| message.dead_letter_reason.is_some());
    let fields = &FIELDS[..FIELDS.len() - usize::from(!has_reason)];
    let top = ui.cursor().top();
    // Keep the embedded browser demo's compact toolbar; these controls are for desktop.
    if cfg!(not(target_arch = "wasm32")) {
        view.table.show(ui, fields);
    }
    let visible = view.table.matching_rows(fields, &view.rows, now);
    view.selected = view
        .selected
        .filter(|index| visible.binary_search(index).is_ok());
    let filtered = (!view.table.query.trim().is_empty()).then_some(visible.len());
    show_summary(ui, view, filtered, now);
    let mut columns: Vec<_> = fields
        .iter()
        .copied()
        .filter(|field| !view.table.hidden.contains(field))
        .collect();
    // A saved view can hide every currently available column if its only
    // visible column is DLQ reason. Show a usable grid without changing the view.
    if columns.is_empty() {
        columns.extend_from_slice(fields);
    }
    let height = (height - (ui.cursor().top() - top)).max(0.0);
    grid(ui, view, height, &columns, &visible, now, dead_letter);
    if !view.loading && visible.is_empty() {
        ui.label(
            egui::RichText::new(if view.rows.is_empty() {
                "No messages loaded — use Peek."
            } else {
                "No matches — clear search to show all loaded messages."
            })
            .weak(),
        );
    }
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
        ui.separator();
        if let Some(message) = view.selected_message() {
            ui.label(format!(
                "Selected: #{} · {}",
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
            ui.weak("No message selected");
        }
    });
}

fn grid(
    ui: &mut egui::Ui,
    view: &mut MessagesView,
    height: f32,
    columns: &[Field],
    visible: &[usize],
    now: time::OffsetDateTime,
    dead_letter: bool,
) {
    let focus = ui.interact(
        egui::Rect::from_min_size(
            ui.cursor().min,
            egui::vec2(ui.available_width(), HEADER_HEIGHT),
        ),
        ui.make_persistent_id("message-grid-focus"),
        egui::Sense::focusable_noninteractive(),
    );
    focus.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, "Message rows"));
    let scroll_to = navigate(ui, &focus, visible, &mut view.selected);
    let start_width = ui.available_width();
    let spacing = ui.spacing().item_spacing.x;
    let gutter = ui.spacing().scroll.allocated_width();
    let selection_width = if dead_letter {
        REPLAY_COLUMN_WIDTH + spacing
    } else {
        0.0
    };
    let preferred_total = selection_width
        + columns
            .iter()
            .map(|field| field.preferred_width() + spacing)
            .sum::<f32>();
    // There are at most eight columns; these counts are safely representable as points.
    #[allow(clippy::cast_precision_loss)]
    let extra = (start_width - preferred_total - gutter - 8.0).max(0.0)
        / columns.iter().filter(|field| field.grows()).count().max(1) as f32;
    let result = egui::ScrollArea::horizontal()
        .id_salt("message-grid-horizontal")
        .auto_shrink([false, true])
        .scroll_source(egui::scroll_area::ScrollSource {
            drag: egui::scroll_area::DragScroll::Never,
            ..Default::default()
        })
        .show(ui, |ui| {
            let mut table = TableBuilder::new(ui)
                .id_salt((columns, dead_letter))
                .striped(true)
                .resizable(true)
                .sense(egui::Sense::CLICK)
                .min_scrolled_height(0.0)
                .max_scroll_height((height - HEADER_HEIGHT - gutter).max(ROW_HEIGHT));
            if dead_letter {
                table = table.column(Column::exact(REPLAY_COLUMN_WIDTH).clip(true));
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
            table
                .header(HEADER_HEIGHT, |mut row| {
                    if dead_letter {
                        row.col(|ui| {
                            ui.strong("Replay");
                        });
                    }
                    for field in columns {
                        row.col(|ui| {
                            ui.add(
                                egui::Label::new(egui::RichText::new(field.title()).strong())
                                    .truncate(),
                            );
                        });
                    }
                })
                .body(|body| {
                    body.rows(ROW_HEIGHT, visible.len(), |mut row| {
                        let index = visible[row.index()];
                        row.set_selected(view.selected == Some(index));
                        let mut checkbox_clicked = false;
                        if dead_letter {
                            row.col(|ui| {
                                checkbox_clicked = replay_checkbox(ui, view, index, now);
                                if checkbox_clicked {
                                    focus.request_focus();
                                }
                            });
                        }
                        for field in columns {
                            row.col(|ui| field.cell(ui, &view.rows[index], now));
                        }
                        if !checkbox_clicked && row.response().clicked() {
                            view.selected = (view.selected != Some(index)).then_some(index);
                            focus.request_focus();
                        }
                    });
                });
            // Leave a few points after the rightmost divider so it can be dragged.
            ui.set_min_width(ui.min_rect().width() + 6.0);
        });
    if focus.has_focus() {
        ui.painter().rect_stroke(
            result.inner_rect,
            1.0,
            ui.visuals().selection.stroke,
            egui::StrokeKind::Inside,
        );
    }
}

fn replay_checkbox(
    ui: &mut egui::Ui,
    view: &mut MessagesView,
    index: usize,
    now: time::OffsetDateTime,
) -> bool {
    let message = &view.rows[index];
    let lock = replay_lock(message, now);
    let mut checked = lock.is_some_and(|lock| view.replay_tokens.contains(lock));
    let label = format!("Select message #{} for replay", message.sequence_number);
    let response = ui.add_enabled(
        !view.loading && !view.replay_pending && lock.is_some(),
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
        .on_disabled_hover_text("Replay requires a live lock.");
    if clicked && let Some(lock) = lock {
        if checked {
            view.replay_tokens.insert(lock.to_owned());
        } else {
            view.replay_tokens.remove(lock);
        }
        ui.ctx().request_repaint();
    }
    clicked
}

fn navigate(
    ui: &egui::Ui,
    focus: &egui::Response,
    visible: &[usize],
    selected: &mut Option<usize>,
) -> Option<usize> {
    if !focus.has_focus() || !ui.memory(|memory| memory.is_above_modal_layer(ui.layer_id())) {
        return None;
    }
    ui.memory_mut(|memory| {
        memory.set_focus_lock_filter(
            focus.id,
            egui::EventFilter {
                vertical_arrows: true,
                ..Default::default()
            },
        );
    });
    let mut position = selected.and_then(|index| visible.binary_search(&index).ok());
    let mut moved = false;
    ui.input_mut(|input| {
        let last = visible.len().saturating_sub(1);
        input.events.retain(|event| {
            if let egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = event
                && *modifiers == egui::Modifiers::NONE
            {
                match key {
                    egui::Key::ArrowUp => {
                        position = Some(position.map_or(last, |p| p.saturating_sub(1)));
                    }
                    egui::Key::ArrowDown => {
                        position = Some(position.map_or(0, |p| (p + 1).min(last)));
                    }
                    _ => return true,
                }
                moved = true;
                return false;
            }
            true
        });
    });
    if !moved {
        return None;
    }
    // The first key immediately after a click can arrive before egui installs
    // the focus filter; don't let its default directional focus navigation run.
    ui.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
    *selected = position.and_then(|p| visible.get(p).copied());
    position.filter(|_| selected.is_some())
}
