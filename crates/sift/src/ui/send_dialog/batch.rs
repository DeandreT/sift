use sift_core::body::{bounded_text, hex_dump};
use sift_core::message::{OutboundMessage, PropertyValue};
use sift_core::message_batch::{BATCH_FILE_FORMATS, BatchPreflight};
use time::format_description::well_known::Rfc3339;

use super::{SendAction, SendDialog, format_ttl};

#[derive(Debug)]
pub(super) struct BatchPreview {
    pub(super) file_name: String,
    pub(super) preflight: BatchPreflight,
    selected: usize,
}

impl BatchPreview {
    pub(super) fn new(file_name: String, preflight: BatchPreflight) -> Self {
        let selected = match &preflight {
            BatchPreflight::Ready(_) => 0,
            BatchPreflight::Blocked { preceding, .. } => preceding.len(),
        };
        Self {
            file_name,
            preflight,
            selected,
        }
    }

    fn show(&mut self, ui: &mut egui::Ui) {
        let (items, issue) = match &self.preflight {
            BatchPreflight::Ready(batch) => (batch.items(), None),
            BatchPreflight::Blocked { preceding, issue } => (&preceding[..], Some(issue)),
        };
        if !self.file_name.is_empty() {
            ui.strong(bounded_text(&self.file_name, 120));
        }
        if issue.is_some() {
            ui.colored_label(ui.visuals().error_fg_color, "Batch blocked");
        } else {
            ui.strong(format!("{} valid · 0 sent", items.len()));
        }

        let invalid_row = issue.and_then(|issue| issue.location);
        let row_count = items.len() + usize::from(invalid_row.is_some());
        let row_height = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical()
            .id_salt("batch-rows")
            .max_height(160.0)
            .show_rows(ui, row_height, row_count, |ui, visible| {
                for index in visible {
                    let label = if let Some(item) = items.get(index) {
                        let id = item.message.message_id.as_deref().unwrap_or("(auto ID)");
                        let id = bounded_text(id, 72).replace(['\r', '\n'], " ");
                        format!(
                            "{}: {id} · {} bytes",
                            item.location,
                            payload(&item.message).len()
                        )
                    } else if let Some(location) = invalid_row {
                        format!("{location}: Invalid")
                    } else {
                        continue;
                    };
                    if ui.selectable_label(self.selected == index, label).clicked() {
                        self.selected = index;
                    }
                }
            });
        if let Some(item) = items.get(self.selected) {
            ui.separator();
            egui::ScrollArea::vertical()
                .id_salt(("batch-record", self.selected))
                .max_height(200.0)
                .auto_shrink([true, false])
                .show(ui, |ui| show_record(ui, &item.message));
        }
        if let Some(issue) = issue {
            ui.colored_label(ui.visuals().error_fg_color, issue.to_string());
            ui.label("Fix the record in a copy of the file, then open the corrected file.");
        }
    }
}

pub(super) fn show(ui: &mut egui::Ui, dialog: &mut SendDialog, action: &mut Option<SendAction>) {
    ui.label(BATCH_FILE_FORMATS);
    if dialog.batch_loading {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Reading batch file…");
        });
    } else if let Some(preview) = &mut dialog.batch {
        preview.show(ui);
    }
    if let Some(error) = &dialog.error {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }
    ui.weak("Local preflight only. No messages were submitted.");
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        let open = match dialog.batch.as_ref().map(|preview| &preview.preflight) {
            Some(BatchPreflight::Blocked { .. }) => Some("Open corrected file…"),
            Some(BatchPreflight::Ready(_)) => Some("Open another batch…"),
            None => None, // Open batch is in the header before the first selection.
        };
        if let Some(open) = open
            && ui
                .add_enabled(!dialog.batch_loading, egui::Button::new(open))
                .clicked()
        {
            *action = Some(SendAction::LoadBatch);
        }
        if ui
            .add_enabled(
                dialog.reviewable_batch().is_some(),
                egui::Button::new("Review batch send…"),
            )
            .clicked()
        {
            *action = Some(SendAction::ReviewBatch);
        }
        if dialog.batch_only {
            if ui.button("Reopen send draft").clicked() {
                *action = Some(SendAction::ReopenDraft);
            }
        } else if ui
            .add_enabled(
                !dialog.batch_loading,
                egui::Button::new("Return to single message"),
            )
            .clicked()
        {
            dialog.batch = None;
            dialog.error = None;
        }
        if ui.button("Cancel").clicked() {
            *action = Some(SendAction::Close);
        }
    });
}

fn payload(message: &OutboundMessage) -> &[u8] {
    message
        .raw_bytes
        .as_deref()
        .unwrap_or(message.body.as_bytes())
}

fn show_record(ui: &mut egui::Ui, message: &OutboundMessage) {
    let bytes = payload(message);
    let encoding = if message.raw_bytes.is_some() {
        "Binary"
    } else {
        "UTF-8"
    };
    ui.strong(format!("Body · {encoding} · {} bytes", bytes.len()));
    if message.raw_bytes.is_some() {
        ui.monospace(hex_dump(bytes, 128));
    } else {
        ui.monospace(preview_text(&message.body, 512));
    }
    let ttl = message
        .time_to_live
        .map_or_else(|| "Entity default".to_owned(), format_ttl);
    ui.label(format!("TTL (s): {ttl}"));
    for (label, value) in [
        ("Message ID", &message.message_id),
        ("Subject", &message.subject),
        ("Content type", &message.content_type),
        ("Correlation ID", &message.correlation_id),
        ("Session ID", &message.session_id),
        ("Partition key", &message.partition_key),
        ("Reply-to session ID", &message.reply_to_session_id),
        ("To", &message.to),
        ("Reply to", &message.reply_to),
    ] {
        if let Some(value) = value {
            ui.label(format!("{label}: {}", preview_text(value, 160)));
        }
    }
    if let Some(when) = message.scheduled_enqueue_time {
        let when = when.format(&Rfc3339).unwrap_or_else(|_| when.to_string());
        ui.label(format!("Scheduled enqueue time: {when}"));
    }
    ui.strong(format!(
        "Custom properties ({})",
        message.application_properties.len()
    ));
    let row_height = ui.spacing().interact_size.y;
    egui::ScrollArea::vertical()
        .id_salt("batch-properties")
        .max_height(106.0)
        .show_rows(
            ui,
            row_height,
            message.application_properties.len(),
            |ui, visible| {
                for (name, value) in &message.application_properties[visible] {
                    let text = if value.stored_len() > 256 {
                        format!("({} bytes; preview omitted)", value.stored_len())
                    } else if let PropertyValue::String(text) = value {
                        format!("{text:?}")
                    } else {
                        value.text().into_owned()
                    };
                    let label = format!(
                        "{} · {} · {text}",
                        preview_text(name, 96),
                        value.kind().label()
                    );
                    ui.add(egui::Label::new(egui::RichText::new(label).monospace()).truncate());
                }
            },
        );
}

fn preview_text(text: &str, limit: usize) -> String {
    let preview = bounded_text(text, limit);
    if preview.len() == text.len() {
        preview.to_owned()
    } else {
        format!("{preview}…")
    }
}
