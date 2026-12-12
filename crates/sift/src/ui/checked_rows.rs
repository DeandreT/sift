//! Separate action and export checks over the already-loaded message table.

use std::collections::HashSet;

use sift_backend::HeldDelivery;
use sift_core::message::SiftMessage;
use time::OffsetDateTime;

use crate::state::{MessagesView, replay_lock};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CheckCount {
    pub(crate) visible: usize,
    pub(crate) hidden: usize,
}

impl CheckCount {
    fn include(&mut self, visible: bool) {
        if visible {
            self.visible += 1;
        } else {
            self.hidden += 1;
        }
    }

    pub(crate) fn total(self) -> usize {
        self.visible + self.hidden
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CheckedRows {
    pub(crate) action: CheckCount,
    pub(crate) export: CheckCount,
}

impl CheckedRows {
    pub(crate) fn from_visible(view: &MessagesView, visible: &[usize]) -> Self {
        if view.checked_locks.is_empty() && view.export_selection.is_empty() {
            return Self::default();
        }
        let mut result = Self::default();
        let visible: HashSet<usize> = visible.iter().copied().collect();
        for (index, row) in view.rows.iter().enumerate() {
            let shown = visible.contains(&index);
            if action_checked(view, row) {
                result.action.include(shown);
            }
            if view.export_selection.contains(&row.sequence_number) {
                result.export.include(shown);
            }
        }
        result
    }
}

fn action_checked(view: &MessagesView, row: &SiftMessage) -> bool {
    row.lock_token
        .as_ref()
        .is_some_and(|token| view.checked_locks.contains(token))
}

pub(super) fn show(ui: &mut egui::Ui, view: &MessagesView, visible: &[usize], now: OffsetDateTime) {
    let coverage = CheckedRows::from_visible(view, visible);
    if coverage.action.total() == 0 && coverage.export.total() == 0 {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        for (label, count) in [("For action", coverage.action), ("Export", coverage.export)] {
            ui.label(format!(
                "{label}: {} checked · {} visible · {} hidden",
                count.total(),
                count.visible,
                count.hidden,
            ));
        }
    });
    egui::CollapsingHeader::new("Review checked rows")
        .id_salt("checked-message-review")
        .show(ui, |ui| {
            let visible: HashSet<usize> = visible.iter().copied().collect();
            let rows: Vec<_> = view
                .rows
                .iter()
                .enumerate()
                .filter_map(|(index, row)| {
                    let action = action_checked(view, row);
                    let export = view.export_selection.contains(&row.sequence_number);
                    (action || export).then_some((row, visible.contains(&index), action, export))
                })
                .collect();
            let height = ui.spacing().interact_size.y;
            egui::ScrollArea::vertical()
                .id_salt("checked-message-review-rows")
                .max_height(120.0)
                .auto_shrink([false, true])
                .show_rows(ui, height, rows.len(), |ui, range| {
                    for (row, shown, action, export) in &rows[range] {
                        let kind = match (*action, *export) {
                            (true, true) => "For action and Export",
                            (true, false) => "For action",
                            (false, _) => "Export",
                        };
                        let expired = if *action && replay_lock(row, now).is_none() {
                            " · Expired lock"
                        } else {
                            ""
                        };
                        ui.label(format!(
                            "#{} · {} · {kind} · {}{expired}",
                            row.sequence_number,
                            row.message_id.as_deref().unwrap_or("No message id"),
                            if *shown {
                                "Visible"
                            } else {
                                "Hidden by filter"
                            },
                        ));
                    }
                });
        });
}

#[derive(Debug)]
struct ReviewedLock {
    delivery: HeldDelivery,
    hidden: bool,
    eligible: bool,
}

/// A review of the exact checked deliveries for one settlement action.
/// Export checks never enter this snapshot.
#[derive(Debug)]
pub struct HiddenLockReview {
    rows: Vec<ReviewedLock>,
}

impl HiddenLockReview {
    pub fn for_settlement(
        view: &mut MessagesView,
        selected: &[HeldDelivery],
        now: OffsetDateTime,
    ) -> Option<Self> {
        if view.checked_locks.is_empty() || selected.is_empty() {
            return None;
        }
        let visible: HashSet<usize> = super::message_table::export_visible_rows(view, now)
            .iter()
            .copied()
            .collect();
        let requested: HashSet<_> = selected
            .iter()
            .map(|delivery| (delivery.sequence_number, delivery.lock_token.as_str()))
            .collect();
        let rows: Vec<_> = view
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                let token = row.lock_token.as_deref()?;
                if !requested.contains(&(row.sequence_number, token)) || !action_checked(view, row)
                {
                    return None;
                }
                Some(ReviewedLock {
                    delivery: HeldDelivery {
                        sequence_number: row.sequence_number,
                        lock_token: token.to_owned(),
                    },
                    hidden: !visible.contains(&index),
                    eligible: replay_lock(row, now).is_some(),
                })
            })
            .collect();
        rows.iter().any(|row| row.hidden).then_some(Self { rows })
    }

    #[must_use]
    pub fn eligible(&self) -> Vec<HeldDelivery> {
        self.rows
            .iter()
            .filter(|row| row.eligible)
            .map(|row| row.delivery.clone())
            .collect()
    }

    #[must_use]
    pub fn is_current(&self, view: &MessagesView, now: OffsetDateTime) -> bool {
        let reviewed: HashSet<_> = self
            .rows
            .iter()
            .map(|row| {
                (
                    row.delivery.sequence_number,
                    row.delivery.lock_token.as_str(),
                    row.eligible,
                )
            })
            .collect();
        let current: HashSet<_> = view
            .rows
            .iter()
            .filter_map(|row| {
                let token = row.lock_token.as_deref()?;
                action_checked(view, row)
                    .then(|| (row.sequence_number, token, replay_lock(row, now).is_some()))
            })
            .collect();
        current == reviewed
    }

    pub(crate) fn show(&self, ui: &mut egui::Ui) {
        let hidden = self.rows.iter().filter(|row| row.hidden).count();
        ui.label(format!("{hidden} checked deliveries hidden by the filter."));
        let height = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical()
            .id_salt("settlement-hidden-selection")
            .max_height(144.0)
            .auto_shrink([false, true])
            .show_rows(ui, height, self.rows.len(), |ui, range| {
                for row in &self.rows[range] {
                    ui.label(format!(
                        "#{} · {} · {}",
                        row.delivery.sequence_number,
                        if row.hidden {
                            "Hidden by filter"
                        } else {
                            "Visible"
                        },
                        if row.eligible {
                            "Will submit"
                        } else {
                            "Expired · excluded"
                        },
                    ));
                }
            });
    }
}
