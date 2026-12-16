//! A compact, copyable receipt for the last operation on this source.

use sift_backend::{LockAction, LockOutcome, LockReport, MessageSource, NamespaceId};
use time::format_description::well_known::Rfc3339;

use crate::state::{AppAction, LockReceiptOrigin};

#[derive(Debug)]
pub(crate) struct LockReceipt {
    summary: String,
    rows: Vec<ReceiptRow>,
    show_details: bool,
}

#[derive(Debug)]
struct ReceiptRow {
    sequence: i64,
    status: String,
    inspect: bool,
}

impl LockReceipt {
    pub(crate) fn new(report: LockReport, origin: LockReceiptOrigin) -> Self {
        let simulated = matches!(origin, LockReceiptOrigin::Simulation);
        let title = match &report.action {
            LockAction::Renew => "Renew lock",
            LockAction::Settle(disposition) => disposition.label(),
        };
        let mut counts = [0; 5];
        let rows = report
            .entries
            .into_iter()
            .map(|entry| {
                let (kind, status) = match &entry.outcome {
                    LockOutcome::Renewed(until) => {
                        let label = if simulated {
                            "Simulated renewal until"
                        } else {
                            "Renewed until"
                        };
                        (0, format!("{label} {}", deadline(*until)))
                    }
                    LockOutcome::Settled if simulated => (0, "Simulated settlement".into()),
                    LockOutcome::Settled => (0, "Settlement confirmed".into()),
                    LockOutcome::Submitted => {
                        (1, "Submitted; broker did not confirm settlement".into())
                    }
                    LockOutcome::Expired(until) => {
                        (2, format!("Lock expired at {}", deadline(*until)))
                    }
                    LockOutcome::Unavailable(_) => (3, "Not attempted: delivery not held".into()),
                    LockOutcome::NotAttempted(_) => (3, "Not attempted".into()),
                    LockOutcome::Uncertain(_) => (4, "Unknown: no broker confirmation".into()),
                    LockOutcome::ReceiverLost(_) => (4, "Unknown: owning receiver lost".into()),
                };
                counts[kind] += 1;
                ReceiptRow {
                    sequence: entry.delivery.sequence_number,
                    status,
                    inspect: matches!(kind, 1 | 2 | 4),
                }
            })
            .collect();
        let [confirmed, submitted, expired, skipped, unknown] = counts;
        let prefix = if simulated { "Simulated · " } else { "" };
        let accepted = if simulated {
            "applied in simulation"
        } else {
            "confirmed"
        };
        let summary = format!(
            "{prefix}{title}: {confirmed} {accepted} · {submitted} submitted (unconfirmed) · {expired} expired · {skipped} not attempted · {unknown} unknown"
        );
        Self {
            summary,
            rows,
            show_details: submitted + expired + skipped + unknown > 0,
        }
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut egui::Ui,
        ns: NamespaceId,
        source: &MessageSource,
        profile_name: &str,
        fetch_count: Option<u32>,
        actions: &mut Vec<AppAction>,
    ) {
        egui::CollapsingHeader::new(&self.summary)
            .id_salt(("peeklock-results", source))
            .open(std::mem::take(&mut self.show_details).then_some(true))
            .show(ui, |ui| {
                if ui.button("Copy PeekLock report").clicked() {
                    ui.ctx().copy_text(self.copy_text(profile_name, source));
                }
                if self.rows.iter().any(|row| row.inspect) {
                    ui.weak("Reconcile before retrying. A peek cannot confirm the previous disposition.");
                }
                let row_height = ui.spacing().interact_size.y;
                egui::ScrollArea::vertical().max_height(140.0).show_rows(
                    ui,
                    row_height,
                    self.rows.len(),
                    |ui, range| {
                        for row in &self.rows[range] {
                            ui.horizontal(|ui| {
                                if row.inspect
                                    && ui.add_enabled(fetch_count.is_some(), egui::Button::new("Peek from sequence").small()).clicked()
                                    && let Some(fetch_count) = fetch_count
                                {
                                    actions.push(AppAction::PeekFromSequence {
                                        ns,
                                        source: source.clone(),
                                        sequence: row.sequence,
                                        count: fetch_count,
                                    });
                                }
                                let label = format!("#{} · {}", row.sequence, row.status);
                                ui.add(egui::Label::new(&label).truncate()).on_hover_text(label);
                            });
                        }
                    },
                );
            });
    }

    fn copy_text(&self, profile_name: &str, source: &MessageSource) -> String {
        use std::fmt::Write as _;

        let mut text = format!(
            "Profile: {profile_name}\nSource: {source}\n{}",
            self.summary
        );
        for row in &self.rows {
            let _ = write!(text, "\n#{} · {}", row.sequence, row.status);
        }
        text
    }
}

fn deadline(until: time::OffsetDateTime) -> String {
    until
        .format(&Rfc3339)
        .unwrap_or_else(|_| super::messages_view::format_time(until))
}
