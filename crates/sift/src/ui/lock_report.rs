//! A compact, copyable receipt for the last operation on this source.

use sift_backend::{LockAction, LockOutcome, LockReport, MessageSource};
use time::format_description::well_known::Rfc3339;

#[derive(Debug)]
pub(crate) struct LockReceipt {
    summary: String,
    rows: Vec<String>,
}

impl LockReceipt {
    pub(crate) fn new(report: LockReport) -> Self {
        let title = match &report.action {
            LockAction::Renew => "Renew lock",
            LockAction::Settle(disposition) => disposition.label(),
        };
        let mut counts = [0; 5];
        let rows = report
            .entries
            .into_iter()
            .map(|entry| {
                let (status, detail) = match &entry.outcome {
                    LockOutcome::Renewed(until) => {
                        (0, format!("Renewed until {}", deadline(*until)))
                    }
                    LockOutcome::Settled => (0, "Settlement confirmed".into()),
                    LockOutcome::Submitted => {
                        (1, "Submitted; broker did not confirm settlement".into())
                    }
                    LockOutcome::Expired(until) => {
                        (2, format!("Lock expired at {}", deadline(*until)))
                    }
                    LockOutcome::Unavailable(reason) | LockOutcome::NotAttempted(reason) => {
                        (3, format!("Not attempted: {reason}"))
                    }
                    LockOutcome::Uncertain(reason) | LockOutcome::ReceiverLost(reason) => {
                        (4, format!("Uncertain: {reason}"))
                    }
                };
                counts[status] += 1;
                let detail =
                    sift_core::body::bounded_text(&detail, 1024).replace(['\n', '\r'], " ");
                format!("#{} · {detail}", entry.delivery.sequence_number)
            })
            .collect();
        let [confirmed, submitted, expired, skipped, uncertain] = counts;
        let summary = format!(
            "{title}: {confirmed} confirmed · {submitted} submitted (unconfirmed) · {expired} expired · {skipped} not attempted · {uncertain} uncertain"
        );
        Self { summary, rows }
    }

    pub(crate) fn show(&self, ui: &mut egui::Ui, source: &MessageSource) {
        egui::CollapsingHeader::new(&self.summary)
            .id_salt(("peeklock-results", source))
            .show(ui, |ui| {
                if ui.button("Copy PeekLock report").clicked() {
                    ui.ctx().copy_text(format!(
                        "Source: {source}\n{}\n{}",
                        self.summary,
                        self.rows.join("\n")
                    ));
                }
                let row_height = ui.text_style_height(&egui::TextStyle::Body);
                egui::ScrollArea::vertical().max_height(140.0).show_rows(
                    ui,
                    row_height,
                    self.rows.len(),
                    |ui, range| {
                        for row in &self.rows[range] {
                            ui.add(egui::Label::new(row).truncate()).on_hover_text(row);
                        }
                    },
                );
            });
    }
}

fn deadline(until: time::OffsetDateTime) -> String {
    until
        .format(&Rfc3339)
        .unwrap_or_else(|_| super::messages_view::format_time(until))
}
