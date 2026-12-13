//! Bottom log panel fed by the tracing ring buffer.

use std::sync::Arc;

use egui::{RichText, TextStyle};
use tracing::Level;

use crate::logging::{LogBuffer, LogEntry};

const LEVELS: [Level; 5] = [
    Level::ERROR,
    Level::WARN,
    Level::INFO,
    Level::DEBUG,
    Level::TRACE,
];

#[derive(Default)]
pub(crate) struct LogPanel {
    level: Option<Level>,
    search: String,
    revision: Option<u64>,
    total: usize,
    matches: Vec<Arc<LogEntry>>,
    details: Option<Arc<LogEntry>>,
    diagnostic_preview: Option<String>,
    copied: bool,
}

impl LogPanel {
    pub(crate) fn show(&mut self, ui: &mut egui::Ui, log: &LogBuffer) {
        ui.horizontal_wrapped(|ui| {
            ui.strong("Log");
            let mut changed = false;
            egui::ComboBox::from_id_salt("log-level")
                .selected_text(self.level.map_or("All levels", |level| level.as_str()))
                .show_ui(ui, |ui| {
                    changed |= ui
                        .selectable_value(&mut self.level, None, "All levels")
                        .changed();
                    for level in LEVELS {
                        changed |= ui
                            .selectable_value(&mut self.level, Some(level), level.as_str())
                            .changed();
                    }
                });
            changed |= ui
                .add(
                    egui::TextEdit::singleline(&mut self.search)
                        .desired_width(165.0)
                        .hint_text("Search logs")
                        .char_limit(256),
                )
                .changed();
            if changed {
                self.revision = None;
            }
            if ui
                .small_button("Clear")
                .on_hover_text("Clear local logs and recent diagnostic errors")
                .clicked()
            {
                log.clear();
                self.details = None;
                self.copied = false;
            }
            if ui
                .small_button("Review diagnostics")
                .on_hover_text("Review the shareable report before copying it")
                .clicked()
            {
                self.open_diagnostic_preview(log);
            }
            if self.copied {
                ui.weak("Diagnostics copied");
            }
            self.refresh(log);
            ui.weak(format!("{} / {} entries", self.matches.len(), self.total));
        });
        ui.separator();

        if self.matches.is_empty() {
            ui.weak(if self.total == 0 {
                "No log entries yet."
            } else {
                "No matching log entries."
            });
            return;
        }
        let row_height = ui
            .text_style_height(&TextStyle::Monospace)
            .max(ui.spacing().interact_size.y);
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show_rows(ui, row_height, self.matches.len(), |ui, rows| {
                for index in rows {
                    let entry = &self.matches[index];
                    ui.horizontal(|ui| {
                        ui.monospace(RichText::new(clock_time(entry)).weak());
                        let color = level_color(ui, entry.level);
                        ui.monospace(RichText::new(format!("{:5}", entry.level)).color(color));
                        let response = ui.add(
                            egui::Button::new(RichText::new(&entry.message).monospace())
                                .frame(false)
                                .truncate(),
                        );
                        if response
                            .on_hover_text(format!("{} · Open entry details", entry.target))
                            .clicked()
                        {
                            self.details = Some(Arc::clone(entry));
                        }
                    });
                }
            });
    }

    fn refresh(&mut self, log: &LogBuffer) {
        let Some((revision, mut entries)) = log.snapshot_if_changed(self.revision) else {
            return;
        };
        self.total = entries.len();
        let search = self.search.trim().to_lowercase();
        entries.retain(|entry| {
            self.level.is_none_or(|level| level == entry.level)
                && (search.is_empty()
                    || entry.target.to_lowercase().contains(&search)
                    || entry.message.to_lowercase().contains(&search)
                    || entry
                        .local_error
                        .as_ref()
                        .is_some_and(|error| error.to_lowercase().contains(&search)))
        });
        self.matches = entries;
        self.revision = Some(revision);
    }

    fn open_diagnostic_preview(&mut self, log: &LogBuffer) {
        self.diagnostic_preview = Some(log.diagnostic_report());
        self.copied = false;
    }

    pub(crate) const fn has_dialog(&self) -> bool {
        self.details.is_some() || self.diagnostic_preview.is_some()
    }

    pub(crate) fn show_dialog(&mut self, ctx: &egui::Context, log: &LogBuffer) {
        if let Some(report) = &self.diagnostic_preview {
            let id = egui::Id::new("diagnostic-preview");
            let modal = egui::Modal::new(id)
                .area(
                    egui::Modal::default_area(id)
                        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 20.0)),
                )
                .show(ctx, |ui| {
                    ui.set_width((ctx.content_rect().width() - 48.0).clamp(220.0, 540.0));
                    ui.heading("Copy Diagnostics");
                    let action = ui
                        .horizontal_wrapped(|ui| {
                            (
                                ui.button("Copy Diagnostics").clicked(),
                                ui.button("Cancel").clicked(),
                            )
                        })
                        .inner;
                    ui.separator();
                    show_shareable_report(ui, report);
                    action
                });
            let (copy, cancel) = modal.inner;
            if copy {
                // Copy the displayed snapshot even if new errors arrived.
                ctx.copy_text(report.clone());
                self.copied = true;
            }
            if copy || cancel || modal.should_close() {
                self.diagnostic_preview = None;
            }
            return;
        }

        let Some(entry) = &self.details else {
            return;
        };
        let mut close = false;
        let mut review = false;
        let modal = egui::Modal::new(egui::Id::new("log-entry-details")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 48.0).clamp(220.0, 540.0));
            ui.heading("Log entry details");
            ui.weak(format!(
                "{} UTC  ·  {}  ·  {}",
                clock_time(entry),
                entry.level,
                entry.target
            ));
            ui.separator();
            egui::ScrollArea::vertical()
                .max_height((ctx.content_rect().height() * 0.5).max(120.0))
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(&entry.message).monospace())
                            .wrap()
                            .selectable(false),
                    );
                    if let Some(error) = &entry.local_error {
                        ui.add(egui::Label::new(error).wrap().selectable(false));
                    }
                    if let Some(category) = entry.category {
                        ui.label(crate::diagnostics::guidance(category));
                    }
                });
            ui.separator();
            ui.weak(
                "Entry details are local. The shareable report includes only support metadata.",
            );
            ui.horizontal_wrapped(|ui| {
                close = ui.button("Close").clicked();
                review = ui.button("Review shareable report").clicked();
                if self.copied {
                    ui.weak("Diagnostics copied");
                }
            });
        });
        if review {
            self.open_diagnostic_preview(log);
        } else if close || modal.should_close() {
            self.details = None;
        }
    }
}

fn show_shareable_report(ui: &mut egui::Ui, report: &str) {
    ui.weak("Support report for this run. Log filters and local entry details do not affect it.");
    ui.weak("Use Page Up and Page Down to review the report.");
    ui.separator();
    let page_height = (ui.ctx().content_rect().height() * 0.5).max(120.0);
    egui::ScrollArea::vertical()
        .max_height(page_height)
        .show(ui, |ui| {
            if ui.memory(|memory| memory.top_modal_layer() == Some(ui.layer_id())) {
                let page = ui.input_mut(|input| {
                    if input.consume_key(egui::Modifiers::NONE, egui::Key::PageDown) {
                        -1.0
                    } else if input.consume_key(egui::Modifiers::NONE, egui::Key::PageUp) {
                        1.0
                    } else {
                        0.0
                    }
                });
                if page != 0.0 {
                    // Keep the last few lines of the previous page in view.
                    ui.scroll_with_delta_animation(
                        egui::vec2(0.0, page * (page_height - 32.0)),
                        egui::style::ScrollAnimation::none(),
                    );
                }
            }
            ui.add(
                egui::Label::new(RichText::new(report).monospace())
                    .wrap()
                    .selectable(false),
            );
        });
}

fn clock_time(entry: &LogEntry) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        entry.time.hour(),
        entry.time.minute(),
        entry.time.second()
    )
}

fn level_color(ui: &egui::Ui, level: Level) -> egui::Color32 {
    let active = crate::ui::theme::current(ui.ctx());
    let p = active.palette();
    crate::ui::theme::rgb(match level {
        Level::ERROR => p.error,
        Level::WARN => p.warning,
        Level::INFO => p.info,
        _ => p.text_secondary,
    })
}
