//! Selective dead-letter replay preview and operator receipt.

use std::fmt::Write as _;
use std::sync::Arc;

use sift_backend::{
    EntityPath, MessageSource, ReplayEntry, ReplayOutcome, ReplayPublishEffect, ReplayReport,
    ReplaySourceEffect, RouteConnection,
};
use sift_core::config::MessageColumn;

use crate::state::{Connection, EntityPage, EntityTabState, ReplayPreview, ScopedEntity};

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

#[derive(Debug, Clone)]
pub struct ReplayDialog {
    source: MessageSource,
    destination: EntityPath,
    stopped: Option<String>,
    namespace: String,
    destination_namespace: Option<String>,
    summary: String,
    needs_check: usize,
    rows: Arc<[ReceiptRow]>,
    selected: Option<usize>,
    route: Option<[RouteConnection; 2]>,
}

#[derive(Debug)]
struct ReceiptRow {
    sequence: i64,
    publish: ReplayPublishEffect,
    source: ReplaySourceEffect,
    destination_id: Option<String>,
    detail: String,
}

impl ReceiptRow {
    fn publish_label(&self) -> &'static str {
        match self.publish {
            ReplayPublishEffect::Confirmed => "Confirmed",
            ReplayPublishEffect::NotSent => "Not sent",
            ReplayPublishEffect::Unknown => "Unknown",
        }
    }

    fn source_label(&self) -> &'static str {
        match self.source {
            ReplaySourceEffect::Untouched => "Not attempted",
            ReplaySourceEffect::Submitted => "Submitted",
            ReplaySourceEffect::Confirmed => "Confirmed",
            ReplaySourceEffect::Unknown => "Unknown",
        }
    }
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
        let mut counts = [0; 3];
        let mut needs_check = 0;
        let rows: Arc<[_]> = report
            .entries
            .iter()
            .map(|entry| {
                let effects = entry.outcome.effects();
                counts[effects.publish as usize] += 1;
                if effects.publish == ReplayPublishEffect::Unknown
                    || matches!(
                        entry.outcome,
                        ReplayOutcome::Published { .. }
                            | ReplayOutcome::PublishedNotCompleted { .. }
                    )
                    || effects.source == ReplaySourceEffect::Unknown
                {
                    needs_check += 1;
                }
                ReceiptRow {
                    sequence: entry.selection.sequence_number,
                    publish: effects.publish,
                    source: effects.source,
                    destination_id: effects.destination_id.map(str::to_owned),
                    detail: entry_label(entry, Status::of(&entry.outcome)),
                }
            })
            .collect();
        let summary = if rows.is_empty() {
            "No messages available to move.".to_owned()
        } else {
            let [confirmed, not_sent, unknown] = counts;
            format!(
                "Destination publish: {confirmed} confirmed · {not_sent} not sent · {unknown} unknown"
            )
        };
        Self {
            source: report.source,
            destination: report.destination,
            stopped: report.stopped,
            namespace,
            destination_namespace,
            summary,
            needs_check,
            rows,
            selected: None,
            route: None,
        }
    }

    pub fn bind_route(&mut self, source: RouteConnection, destination: RouteConnection) {
        self.route = Some([source, destination]);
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
        if let Some(reason) = &self.stopped {
            let _ = writeln!(text, "{reason}");
        }
        for row in self.rows.iter() {
            let _ = writeln!(
                text,
                "{}\n  Destination publish: {} · Source completion: {}",
                row.detail,
                row.publish_label(),
                row.source_label()
            );
        }
        text
    }

    fn endpoints(&self) -> (String, String) {
        if let Some(namespace) = &self.destination_namespace {
            (
                format!("Source: {} / {}", self.namespace, self.source),
                format!(
                    "Destination: {namespace} / {} ({})",
                    self.destination,
                    self.destination.kind()
                ),
            )
        } else {
            (
                format!("Source: {}", self.source),
                format!("Destination: {}", self.destination),
            )
        }
    }
}

#[derive(Debug)]
pub struct ReplayInspection {
    pub scoped: ScopedEntity,
    pub page: EntityPage,
    connection: RouteConnection,
    sequence: Option<i64>,
    destination_id: Option<String>,
}

impl ReplayInspection {
    pub fn is_connected(&self, connections: &[Connection]) -> bool {
        connections.iter().any(|connection| {
            connection.profile_id == self.connection.ns
                && connection.generation == self.connection.generation
                && connection.is_connected()
        })
    }

    pub fn prepare_tab(&self, tab: &mut EntityTabState) {
        let Some(sub_queue) = self.page.message_sub_queue() else {
            return;
        };
        let view = tab.view_mut(sub_queue);
        if let Some(sequence) = self.sequence {
            view.sequence_input = sequence.to_string();
        }
        if let Some(id) = &self.destination_id {
            view.table.scope = Some(MessageColumn::MessageId);
            view.table.query.clone_from(id);
        }
    }
}

#[derive(Debug)]
pub enum ReportAction {
    Dismiss,
    Inspect(ReplayInspection),
}

pub fn show_report(ctx: &egui::Context, dialog: &mut ReplayDialog) -> Option<ReportAction> {
    let modal = egui::Modal::new(egui::Id::new("dlq-replay-report")).show(ctx, |ui| {
        ui.set_width(570.0);
        ui.heading("Replay outcome report");
        if dialog.destination_namespace.is_none() {
            ui.label(format!("Namespace: {}", dialog.namespace));
        }
        let (source, destination) = dialog.endpoints();
        ui.label(source);
        ui.label(destination);
        ui.strong(&dialog.summary);
        if let Some(reason) = &dialog.stopped {
            ui.label(reason);
        }
        if dialog.needs_check > 0 {
            ui.strong(format!("{} need checking", dialog.needs_check));
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "Check each side before considering another write. A bounded peek without a match does not resolve an unknown outcome.",
            );
        }
        ui.separator();
        if let Some(target) = show_receipt_rows(ui, dialog) {
            return Some(ReportAction::Inspect(target));
        }
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("Copy report").clicked() {
                ui.ctx().copy_text(dialog.copy_text());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.button("Dismiss report").clicked().then_some(ReportAction::Dismiss)
            }).inner
        }).inner
    });
    let dismissed = modal.should_close();
    modal.inner.or(dismissed.then_some(ReportAction::Dismiss))
}

fn show_receipt_rows(ui: &mut egui::Ui, dialog: &mut ReplayDialog) -> Option<ReplayInspection> {
    let row_height = ui.spacing().interact_size.y;
    egui::ScrollArea::vertical()
        .max_height(260.0_f32.min(ui.ctx().content_rect().height() * 0.35))
        .auto_shrink([false, true])
        .show_rows(ui, row_height, dialog.rows.len(), |ui, range| {
            for index in range {
                let row = &dialog.rows[index];
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(format!("#{}", row.sequence))
                                .selected(dialog.selected == Some(index)),
                        )
                        .clicked()
                    {
                        dialog.selected = Some(index);
                    }
                    ui.label(format!("Destination publish: {}", row.publish_label()));
                    ui.label(format!("Source completion: {}", row.source_label()));
                });
            }
        });
    let row = dialog.selected.and_then(|index| dialog.rows.get(index))?;
    ui.separator();
    ui.label(&row.detail);
    ui.horizontal_wrapped(|ui| {
        if ui.button("Copy source sequence").clicked() {
            ui.ctx().copy_text(row.sequence.to_string());
        }
        if let Some(id) = &row.destination_id
            && ui.button("Copy destination ID").clicked()
        {
            ui.ctx().copy_text(id.clone());
        }
        let [source, destination] = dialog.route?;
        if ui.button("View original").clicked() {
            return Some(ReplayInspection {
                scoped: ScopedEntity::new(source.ns, dialog.source.entity.clone()),
                page: EntityPage::DeadLetter,
                connection: source,
                sequence: Some(row.sequence),
                destination_id: None,
            });
        }
        if ui.button("View destination").clicked() {
            let is_queue = matches!(dialog.destination, EntityPath::Queue(_));
            return Some(ReplayInspection {
                scoped: ScopedEntity::new(destination.ns, dialog.destination.clone()),
                page: if is_queue {
                    EntityPage::Messages
                } else {
                    EntityPage::Overview
                },
                connection: destination,
                sequence: None,
                destination_id: row.destination_id.clone(),
            });
        }
        None
    })
    .inner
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
