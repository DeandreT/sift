//! Independent action checks and row selection over the already-loaded message table.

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
    pub(crate) fn total(self) -> usize {
        self.visible + self.hidden
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CheckedRows {
    pub(crate) action: CheckCount,
    pub(crate) selection: CheckCount,
}

impl CheckedRows {
    pub(crate) fn from_visible(view: &MessagesView, visible: &[usize]) -> Self {
        if view.checked_locks.is_empty() && view.row_selection.is_empty() {
            return Self::default();
        }
        // Membership is pruned as deliveries leave the source. Unfiltered
        // frames need only the set sizes, even after Select All.
        let count = |total: usize, matches: &dyn Fn(&SiftMessage) -> bool| {
            let shown = if total == 0 || visible.len() == view.rows.len() {
                total
            } else {
                visible.iter().filter(|&&i| matches(&view.rows[i])).count()
            };
            CheckCount {
                visible: shown,
                hidden: total.saturating_sub(shown),
            }
        };
        Self {
            action: count(view.checked_locks.len(), &|row| action_checked(view, row)),
            selection: count(view.row_selection.len(), &|row| {
                view.row_selection.contains(&row.sequence_number)
            }),
        }
    }
}

fn action_checked(view: &MessagesView, row: &SiftMessage) -> bool {
    row.lock_token
        .as_ref()
        .is_some_and(|token| view.checked_locks.contains(token))
}

pub(super) fn show(ui: &mut egui::Ui, view: &MessagesView, visible: &[usize], now: OffsetDateTime) {
    let coverage = CheckedRows::from_visible(view, visible);
    if coverage.action.total() == 0 && coverage.selection.total() == 0 {
        return;
    }
    ui.separator();
    let selection = coverage.selection;
    ui.strong(format!(
        "{} selected · {} hidden",
        selection.total(),
        selection.hidden
    ));
    let action = coverage.action;
    if action.total() > 0 || view.rows.iter().any(|row| row.lock_token.is_some()) {
        ui.label(format!(
            "For action: {} checked · {} visible · {} hidden",
            action.total(),
            action.visible,
            action.hidden,
        ));
    }
    ui.menu_button("Review rows", |ui| {
        let visible: HashSet<usize> = visible.iter().copied().collect();
        let rows: Vec<_> = view
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                let action = action_checked(view, row);
                let selected = view.row_selection.contains(&row.sequence_number);
                (action || selected).then_some((row, visible.contains(&index), action, selected))
            })
            .collect();
        let height = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical()
            .id_salt("checked-message-review-rows")
            .max_height(120.0)
            .auto_shrink([false, true])
            .show_rows(ui, height, rows.len(), |ui, range| {
                for (row, shown, action, selected) in &rows[range] {
                    let kind = match (*action, *selected) {
                        (true, true) => "Selected and checked for action",
                        (true, false) => "For action",
                        (false, _) => "Selected",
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
/// Row selections never enter this snapshot.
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
