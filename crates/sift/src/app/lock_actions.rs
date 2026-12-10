use egui_toast::ToastKind;
use sift_backend::{
    Command, HeldDelivery, LockAction, LockEntry, LockOutcome, LockReport, MessageSource,
    NamespaceId, RequestId,
};

use super::SiftApp;
use crate::state::{AppAction, ScopedEntity};

impl SiftApp {
    pub(super) fn peeklocks_pending(&self, ns: NamespaceId, source: &MessageSource) -> bool {
        self.open_entities
            .get(&ScopedEntity::new(ns, source.entity.clone()))
            .is_some_and(|tab| {
                let view = if source.dead_letter {
                    &tab.dead_letter
                } else {
                    &tab.main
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
        let dead_letter = source.dead_letter;
        let view = tab.view_mut(dead_letter);
        if view.loading || view.replay_pending || view.lock_operation_pending() {
            return;
        }
        let req = self.backend.next_request();
        if self.backend.try_send(Command::ActOnLocks {
            req,
            ns,
            source,
            selected: selected.clone(),
            action: action.clone(),
        }) {
            view.pending_locks = Some((req, action, selected));
        } else {
            self.toast(
                ToastKind::Error,
                "The PeekLock action could not start because the backend stopped.",
            );
        }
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
        let view = tab.view_mut(source.dead_letter);
        if view
            .pending_locks
            .take_if(|(pending, ..)| *pending == req)
            .is_some()
            && view.apply_lock_report(report)
        {
            self.run_action(AppAction::RefreshEntity(scoped));
        }
    }

    pub(super) fn finish_locks_after_backend_exit(&mut self) {
        for tab in self.open_entities.values_mut() {
            for view in [&mut tab.main, &mut tab.dead_letter] {
                if let Some((_, action, selected)) = view.pending_locks.take() {
                    let entries = selected
                        .into_iter()
                        .map(|delivery| LockEntry {
                            delivery,
                            outcome: LockOutcome::Uncertain(
                                "The backend stopped before returning a result.".into(),
                            ),
                        })
                        .collect();
                    view.apply_lock_report(LockReport { action, entries });
                }
            }
        }
    }
}
