//! Selective dead-letter replay preview and operator receipt.

use std::fmt::Write as _;

use sift_backend::{EntityPath, MessageSource, ReplayEntry, ReplayOutcome, ReplayReport};

use crate::state::ReplayPreview;

pub mod route;

pub(super) fn show_preview(
    ui: &mut egui::Ui,
    source: &MessageSource,
    destination: &EntityPath,
    preview: &ReplayPreview,
) {
    ui.label(format!("Source: {source}"));
    ui.label(format!(
        "Destination: {destination} ({})",
        destination.kind()
    ));
    ui.label(
        egui::RichText::new(format!("Messages to replay: {}", preview.selected.len())).strong(),
    );
    ui.add_space(4.0);
    ui.strong("Dead-letter reasons");
    egui::ScrollArea::vertical()
        .max_height(130.0)
        .show(ui, |ui| {
            for (reason, count) in &preview.reasons {
                ui.label(format!(
                    "{count} × {}",
                    reason.as_deref().unwrap_or("No reason recorded")
                ));
            }
        });
    if matches!(source.entity, EntityPath::Subscription { .. }) {
        ui.colored_label(
            ui.visuals().warn_fg_color,
            "Topic fan-out: replay republishes to the parent topic. Matching sibling subscriptions may also receive these messages.",
        );
        #[cfg(target_arch = "wasm32")]
        ui.weak("Demo routing is simplified: replay copies to every subscription on this topic.");
    }
}

#[derive(Debug)]
pub struct ReplayDialog {
    report: ReplayReport,
    namespace: String,
    destination_namespace: Option<String>,
    summary: String,
    rows: Vec<String>,
}

impl ReplayDialog {
    pub fn new(report: ReplayReport, namespace: String) -> Self {
        Self::with_destination(report, namespace, None)
    }

    pub fn with_destination(
        report: ReplayReport,
        namespace: String,
        destination_namespace: Option<String>,
    ) -> Self {
        let mut counts = [0; 8];
        let rows = report
            .entries
            .iter()
            .map(|entry| {
                let status = Status::of(&entry.outcome);
                counts[status as usize] += 1;
                entry_label(entry, status)
            })
            .collect();
        let [
            completed,
            published,
            failed,
            ambiguous,
            copied,
            incomplete,
            uncertain,
            rejected,
        ] = counts;
        let summary = if destination_namespace.is_some() {
            [
                (copied, "copied"),
                (completed, "completed"),
                (published, "completion requested"),
                (incomplete, "published, completion unconfirmed"),
                (uncertain + ambiguous, "publish unconfirmed"),
                (rejected, "rejected"),
                (failed, "not sent"),
            ]
            .into_iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, label)| format!("{count} {label}"))
            .collect::<Vec<_>>()
            .join(" · ")
        } else {
            format!(
                "{completed} completed · {published} published · {failed} failed · {ambiguous} ambiguous"
            )
        };
        Self {
            report,
            namespace,
            destination_namespace,
            summary,
            rows,
        }
    }

    fn copy_text(&self) -> String {
        let (source, destination) = self.endpoints();
        let namespace = if self.destination_namespace.is_none() {
            format!("Namespace: {}\n", self.namespace)
        } else {
            String::new()
        };
        let mut text = format!(
            "Replay outcome report\n{namespace}{source}\n{destination}\n{}\n",
            self.summary,
        );
        if let Some(reason) = &self.report.stopped {
            let _ = writeln!(text, "{reason}");
        }
        for row in &self.rows {
            let _ = writeln!(text, "{row}");
        }
        text
    }

    fn endpoints(&self) -> (String, String) {
        if let Some(namespace) = &self.destination_namespace {
            (
                format!("Source: {} / {}", self.namespace, self.report.source),
                format!(
                    "Destination: {namespace} / {} ({})",
                    self.report.destination,
                    self.report.destination.kind()
                ),
            )
        } else {
            (
                format!("Source: {}", self.report.source),
                format!("Destination: {}", self.report.destination),
            )
        }
    }
}

pub fn show_report(ctx: &egui::Context, dialog: &ReplayDialog) -> bool {
    let modal = egui::Modal::new(egui::Id::new("dlq-replay-report")).show(ctx, |ui| {
        ui.set_width(570.0);
        ui.heading("Replay outcome report");
        if dialog.destination_namespace.is_none() {
            ui.label(format!("Namespace: {}", dialog.namespace));
        }
        let (source, destination) = dialog.endpoints();
        ui.label(source);
        ui.label(destination);
        ui.strong(if dialog.summary.is_empty() { "No messages available to move." } else { &dialog.summary });
        if let Some(reason) = &dialog.report.stopped {
            ui.label(reason);
        }
        if dialog.report.entries.iter().any(|entry| matches!(entry.outcome,
            ReplayOutcome::Published { .. } | ReplayOutcome::Ambiguous { .. }
            | ReplayOutcome::PublishUncertain { .. } | ReplayOutcome::PublishedNotCompleted { .. }
        )) {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "Check the destination and the original before retrying a published or ambiguous replay.",
            );
        }
        ui.separator();
        let scroll = egui::ScrollArea::vertical()
            .max_height(320.0_f32.min(ctx.content_rect().height() * 0.45))
            .auto_shrink([false, true]);
        if dialog.destination_namespace.is_some() {
            scroll.show_rows(ui, ui.text_style_height(&egui::TextStyle::Body), dialog.rows.len(), |ui, range| {
                for row in &dialog.rows[range] {
                    ui.add(egui::Label::new(row).truncate()).on_hover_text(row);
                }
            });
        } else {
            scroll.show(ui, |ui| {
                for row in &dialog.rows {
                    ui.label(row);
                }
            });
        }
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("Copy report").clicked() {
                ui.ctx().copy_text(dialog.copy_text());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.button("Dismiss report").clicked()
            }).inner
        }).inner
    });
    modal.inner || modal.should_close()
}

#[derive(Clone, Copy)]
enum Status {
    Completed,
    Published,
    Failed,
    Ambiguous,
    Copied,
    PublishedNotCompleted,
    PublishUncertain,
    Rejected,
}

impl Status {
    fn of(outcome: &ReplayOutcome) -> Self {
        match outcome {
            ReplayOutcome::Completed { .. } => Self::Completed,
            ReplayOutcome::Published { .. } => Self::Published,
            ReplayOutcome::Failed { .. } => Self::Failed,
            ReplayOutcome::Ambiguous { .. } => Self::Ambiguous,
            ReplayOutcome::Copied { .. } => Self::Copied,
            ReplayOutcome::PublishedNotCompleted { .. } => Self::PublishedNotCompleted,
            ReplayOutcome::PublishUncertain { .. } => Self::PublishUncertain,
            ReplayOutcome::Rejected { .. } => Self::Rejected,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Completed => "Completed",
            Self::Published => "Published",
            Self::Failed => "Failed",
            Self::Ambiguous => "Ambiguous",
            Self::Copied => "Copied",
            Self::PublishedNotCompleted => "Published, completion unconfirmed",
            Self::PublishUncertain => "Publish unconfirmed",
            Self::Rejected => "Rejected",
        }
    }
}

fn entry_label(entry: &ReplayEntry, status: Status) -> String {
    let details = match &entry.outcome {
        ReplayOutcome::Copied { destination_id } => {
            format!("Original untouched. Replay ID: {destination_id}")
        }
        ReplayOutcome::Rejected {
            destination_id,
            reason,
        } => {
            format!(
                "Destination refused the replay. Original untouched. {reason} Replay ID: {destination_id}"
            )
        }
        ReplayOutcome::PublishedNotCompleted {
            destination_id,
            reason,
            ..
        } => {
            format!("Destination accepted the replay. {reason} Replay ID: {destination_id}")
        }
        ReplayOutcome::PublishUncertain {
            destination_id,
            reason,
            ..
        } => {
            format!("{reason} Replay ID: {destination_id}")
        }
        ReplayOutcome::Completed { destination_id } => {
            format!("Original completed. Replay ID: {destination_id}")
        }
        ReplayOutcome::Published {
            destination_id,
            completion_requested,
        } => {
            let completion = if *completion_requested {
                "Completion requested but not confirmed. Refresh the DLQ to check the original."
            } else {
                "The lock expired before completion was attempted."
            };
            format!("Destination accepted the replay. {completion} Replay ID: {destination_id}")
        }
        ReplayOutcome::Failed { reason } => format!("No publish attempted. {reason}"),
        ReplayOutcome::Ambiguous {
            destination_id,
            publication_confirmed,
            reason,
        } => {
            let mut details = if *publication_confirmed {
                format!(
                    "Destination accepted the replay; original completion unconfirmed. {reason}"
                )
            } else {
                format!("Publish unconfirmed. {reason}")
            };
            if let Some(id) = destination_id {
                let _ = write!(details, " Replay ID: {id}");
            }
            details
        }
    };
    format!(
        "#{} · {} — {details}",
        entry.selection.sequence_number,
        status.label()
    )
}
