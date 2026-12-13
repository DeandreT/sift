use std::collections::HashSet;

use egui_toast::ToastKind;
use sift_backend::{
    Command, Disposition, HeldDelivery, LockAction, LockEntry, LockOutcome, LockReport,
    MessageSource, MessageSubQueue, NamespaceId, RequestId,
};

use super::SiftApp;
use crate::diagnostics::ErrorCategory;
use crate::state::{AppAction, LockReceiptOrigin, PendingLockAction, ScopedEntity};
use crate::ui::checked_rows::HiddenLockReview;

impl SiftApp {
    pub(super) fn peeklocks_pending(&self, ns: NamespaceId, source: &MessageSource) -> bool {
        self.open_entities
            .get(&ScopedEntity::new(ns, source.entity.clone()))
            .is_some_and(|tab| {
                let view = match source.sub_queue {
                    MessageSubQueue::Main => &tab.main,
                    MessageSubQueue::DeadLetter => &tab.dead_letter,
                    MessageSubQueue::TransferDeadLetter => return false,
                };
                view.lock_operation_pending()
            })
    }

    pub(super) fn start_lock_action(
        &mut self,
        ns: NamespaceId,
        source: MessageSource,
        selected: Vec<HeldDelivery>,
        action: LockAction,
    ) {
        if selected.is_empty() || !self.is_connected(ns) {
            return;
        }
        if let Err(error) = action.validate(&source) {
            self.toast(ToastKind::Error, error.message);
            return;
        }
        let scoped = ScopedEntity::new(ns, source.entity.clone());
        if self.bulk_targets.values().any(|target| target == &scoped) {
            self.toast(ToastKind::Info, "Wait for the bulk operation to finish.");
            return;
        }
        let Some(tab) = self.open_entities.get_mut(&scoped) else {
            return;
        };
        let view = tab.view_mut(source.sub_queue);
        if view.loading || view.replay_pending || view.lock_operation_pending() {
            return;
        }
        let req = self.backend.next_request();
        let identities: HashSet<_> = selected
            .iter()
            .map(|delivery| (delivery.sequence_number, delivery.lock_token.as_str()))
            .collect();
        let earliest_deadline = view
            .rows
            .iter()
            .filter_map(|row| {
                let token = row.lock_token.as_deref()?;
                identities
                    .contains(&(row.sequence_number, token))
                    .then_some(row.locked_until)
                    .flatten()
            })
            .min();
        if self.backend.try_send(Command::ActOnLocks {
            req,
            ns,
            source,
            selected: selected.clone(),
            action: action.clone(),
        }) {
            view.pending_locks = Some(PendingLockAction {
                request: req,
                action,
                selected,
                earliest_deadline,
            });
        } else {
            self.toast(
                ToastKind::Error,
                "The PeekLock action could not start because the backend stopped.",
            );
        }
    }

    pub(super) fn confirm_lock_settlement(
        &mut self,
        ns: NamespaceId,
        source: MessageSource,
        selected: Vec<HeldDelivery>,
        disposition: Disposition,
        review: Option<&HiddenLockReview>,
    ) {
        if let Some(review) = review {
            let scoped = ScopedEntity::new(ns, source.entity.clone());
            let now = time::OffsetDateTime::now_utc();
            if !self
                .open_entities
                .get_mut(&scoped)
                .is_some_and(|tab| review.is_current(tab.view_mut(source.sub_queue), now))
            {
                self.toast(
                    ToastKind::Info,
                    "Checked deliveries or their locks changed. Review the selection again.",
                );
                return;
            }
        }
        self.start_lock_action(ns, source, selected, LockAction::Settle(disposition));
    }

    pub(super) fn finish_lock_action(
        &mut self,
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        report: LockReport,
    ) {
        let scoped = ScopedEntity::new(ns, source.entity);
        let Some(tab) = self.open_entities.get_mut(&scoped) else {
            return;
        };
        let view = tab.view_mut(source.sub_queue);
        let Some(pending) = view.pending_locks.take_if(|pending| pending.request == req) else {
            return;
        };
        let report = if report.action == pending.action
            && report
                .entries
                .iter()
                .map(|entry| &entry.delivery)
                .eq(&pending.selected)
        {
            report
        } else {
            lost_receipt(pending, false)
        };
        if report.entries.iter().any(|entry| {
            !matches!(
                entry.outcome,
                LockOutcome::Renewed(_) | LockOutcome::Settled | LockOutcome::Submitted
            )
        }) {
            let category = match report.action {
                LockAction::Renew => ErrorCategory::LockRenewal,
                LockAction::Settle(_) => ErrorCategory::Settlement,
            };
            self.log.record_error(category, None);
        }
        if view.apply_lock_report(report, LockReceiptOrigin::Broker) {
            self.run_action(AppAction::RefreshEntity(scoped));
        }
    }

    pub(super) fn finish_locks_after_backend_exit(&mut self) {
        for tab in self.open_entities.values_mut() {
            for view in [&mut tab.main, &mut tab.dead_letter] {
                if let Some(pending) = view.pending_locks.take() {
                    view.apply_lock_report(lost_receipt(pending, true), LockReceiptOrigin::Broker);
                } else if view.rows.iter().any(|row| row.lock_token.is_some()) {
                    view.invalidate_locks();
                }
            }
            tab.sessions.receiver_lost();
        }
    }
}

fn lost_receipt(pending: PendingLockAction, backend_stopped: bool) -> LockReport {
    let entries = pending
        .selected
        .into_iter()
        .map(|delivery| LockEntry {
            delivery,
            outcome: if backend_stopped {
                LockOutcome::ReceiverLost("The backend stopped before returning a result.".into())
            } else {
                LockOutcome::Uncertain("The result did not match the submitted lock action.".into())
            },
        })
        .collect();
    LockReport {
        action: pending.action,
        entries,
    }
}
