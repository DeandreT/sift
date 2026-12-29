use sift_backend::{Command, MessageSource, NamespaceId, ReplaySelection, RouteConnection};

use super::{PendingReplay, SiftApp, ToastKind};
use crate::state::{AppAction, EntityPage, ReplayPreview, ScopedEntity};
use crate::ui::replay::route::{RouteAction, RouteDialog};
use crate::ui::replay::{self, ReportAction};

impl SiftApp {
    pub(super) fn dispatch_selected_replay(
        &mut self,
        ns: NamespaceId,
        source: MessageSource,
        selected: Vec<ReplaySelection>,
    ) {
        let Some(connection) = self
            .connection(ns)
            .filter(|connection| connection.is_connected())
        else {
            self.toast(
                ToastKind::Error,
                "Reconnect before replaying dead-letter messages.",
            );
            return;
        };
        let scoped = ScopedEntity::new(ns, source.entity.clone());
        let op = self.backend.next_op();
        let namespace = connection.name.clone();
        let route = RouteConnection {
            ns,
            generation: connection.generation,
        };
        if self.backend.try_send(Command::ReplaySelected {
            op,
            ns,
            source,
            selected,
        }) {
            self.tab_state(&scoped).dead_letter.replay_pending = true;
            self.pending_replay = Some(PendingReplay {
                op,
                scoped,
                namespace,
                destination_namespace: None,
                route: [route; 2],
            });
        } else {
            self.toast(
                ToastKind::Error,
                "Replay could not start because the backend stopped.",
            );
        }
    }
    pub(super) fn open_replay_route(
        &mut self,
        ns: NamespaceId,
        source: MessageSource,
        preview: Option<ReplayPreview>,
    ) {
        if self.replay_source_busy(ns, &source) {
            self.toast(
                ToastKind::Info,
                "Wait for the current replay or bulk operation to finish.",
            );
        } else if !self.has_blocking_modal() {
            self.route_dialog = RouteDialog::new(&self.connections, ns, source, preview);
        }
    }

    fn replay_source_busy(&self, ns: NamespaceId, source: &MessageSource) -> bool {
        self.pending_replay.is_some()
            || self.peeklocks_pending(ns, source)
            || self
                .bulk_targets
                .values()
                .any(|target| target.ns == ns && target.path == source.entity)
    }

    pub(super) fn invalidate_replay_route(&mut self, ns: NamespaceId) {
        if self
            .route_dialog
            .as_ref()
            .is_some_and(|dialog| dialog.uses_connection(ns))
        {
            self.route_dialog = None;
            self.toast(
                ToastKind::Info,
                "A replay connection changed. Choose the destination and confirm again.",
            );
        }
    }

    pub(super) fn show_replay_route(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.route_dialog.take() else {
            return;
        };
        let scoped = ScopedEntity::new(dialog.source_namespace(), dialog.source.entity.clone());
        let view = self.open_entities.get(&scoped).map(|tab| &tab.dead_letter);
        match dialog.show(ctx, &self.connections, view) {
            Some(RouteAction::Load(ns)) => {
                let needs = self.connection(ns).map(|connection| {
                    (
                        !matches!(connection.tree.queues, crate::state::Loadable::Loaded(ref queues) if !queues.is_empty()),
                        !matches!(connection.tree.topics, crate::state::Loadable::Loaded(ref topics) if !topics.is_empty()),
                    )
                });
                if let Some((queues, topics)) = needs {
                    if queues {
                        self.run_action(AppAction::LoadQueues(ns));
                    }
                    if topics {
                        self.run_action(AppAction::LoadTopics(ns));
                    }
                }
                self.route_dialog = Some(dialog);
            }
            Some(RouteAction::Dispatch) => self.dispatch_replay_route(dialog, scoped),
            Some(RouteAction::Close) => {}
            None => self.route_dialog = Some(dialog),
        }
    }

    fn dispatch_replay_route(&mut self, mut dialog: RouteDialog, scoped: ScopedEntity) {
        if self.replay_source_busy(scoped.ns, &dialog.source) {
            self.toast(
                ToastKind::Info,
                "Wait for the current replay or bulk operation to finish.",
            );
            return;
        }
        let view = self.open_entities.get(&scoped).map(|tab| &tab.dead_letter);
        let (plan, namespace, destination_namespace) =
            match dialog.dispatch(&self.connections, view) {
                Ok(confirmed) => confirmed,
                Err(error) => {
                    self.toast(ToastKind::Error, error);
                    return;
                }
            };
        let op = self.backend.next_op();
        let route = [plan.source_connection, plan.target.connection];
        if self.backend.try_send(Command::ReplayRouted {
            op,
            source: dialog.source,
            plan,
            progress: sift_backend::ReplayProgress::default(),
        }) {
            self.tab_state(&scoped).dead_letter.replay_pending = true;
            self.pending_replay = Some(PendingReplay {
                op,
                scoped,
                namespace,
                destination_namespace: Some(destination_namespace),
                route,
            });
        } else {
            self.toast(
                ToastKind::Error,
                "Replay could not start because the backend stopped.",
            );
        }
    }

    pub(super) fn show_replay_report(&mut self, ctx: &egui::Context) {
        let Some(report) = self.replay_report.as_mut() else {
            return;
        };
        match replay::show_report(ctx, report) {
            Some(ReportAction::Dismiss) => self.replay_report = None,
            Some(ReportAction::Inspect(target)) => {
                if !target.is_connected(&self.connections) {
                    self.toast(
                        ToastKind::Info,
                        "The original replay connection is unavailable. The receipt is unchanged.",
                    );
                } else if self
                    .open_entities
                    .get(&target.scoped)
                    .is_some_and(|tab| tab.page == EntityPage::Sessions)
                {
                    self.toast(
                        ToastKind::Info,
                        "Leave the Sessions page before opening this replay check.",
                    );
                } else {
                    self.replay_report = None;
                    self.open_or_focus_entity(ctx, &target.scoped, Some(target.page));
                    target.prepare_tab(self.tab_state(&target.scoped));
                }
            }
            None => {}
        }
    }
}
