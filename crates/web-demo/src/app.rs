use std::collections::HashMap;
use std::time::Duration;

use egui_dock::{DockArea, DockState};
use sift_backend::{
    Disposition, EntityDescription, EntityInfo, EntityPath, HeldDelivery, LockAction, LockEntry,
    LockOutcome, LockReport, MessageSource, MessageSubQueue, NamespaceId, ReceiveMode, ReplayEntry,
    ReplayMode, ReplayOutcome, ReplayPatch, ReplayReport, ReplayScope, ReplaySelection, RequestId,
    SessionSnapshot, SessionState, SessionStateChange, SessionStateTarget,
};
use sift_core::body::decode;
use sift_core::config::{AppConfig, ThemePreference, UiConfig};
use sift_core::message::{MessageState, PropertyValue, SiftMessage, is_dead_letter_property};
use sift_mgmt::{
    CorrelationPropertyType, EntityRuntimeInfo, MessageCountDetails, NamespaceInfo, QueueInfo,
    QueueProperties, RuleFilter, RuleInfo, RuleProperties, SubscriptionInfo,
    SubscriptionProperties, TopicInfo, TopicProperties,
    rule_preview::{FilterSample, MatchBudget, PreparedFilter, PreviewError},
};
use sift_ui::icons::{Icon, icon};
use sift_ui::state::{
    AppAction, Connection, CreateKind, DashboardState, EntityPage, EntityTabState, EntityTree,
    Loadable, ScopedEntity, TreeFilter,
};
use sift_ui::ui::appearance::Appearance;
use sift_ui::ui::command_palette::CommandPaletteState;
use sift_ui::ui::dialogs::{
    self, ConfirmAction, ConfirmDialog, CreateAction, CreateDialog, PendingConfirm,
};
use sift_ui::ui::edit_dialog::{self, EditAction, EditDialog};
use sift_ui::ui::replay::route::{RouteAction, RouteDialog};
use sift_ui::ui::replay::{self, ReplayDialog};
use sift_ui::ui::{
    tabs::TabId,
    tabs::TabViewerCtx,
    theme::{self, ThemeCache},
    tree_panel,
};
use time::{OffsetDateTime, macros::datetime};
use uuid::Uuid;

use crate::composer::{
    ComposerOutcome, DemoComposer, SubmittedBatch, build_simulated_messages, submission_notice,
    target_requires_session,
};

mod commands;
mod fixtures;

pub(crate) const DEMO_NAMESPACE: NamespaceId =
    Uuid::from_u128(0x54d9b9a4_2c76_4e72_9426_19a2f01a91c4);
const SIMULATION_INTERVAL: f64 = 3.5;
const PEEK_BATCH: u32 = 20;
const TOPIC_FILTER_WORK: usize = 4_000_000;

pub struct DemoApp {
    pub(crate) connections: Vec<Connection>,
    filter: TreeFilter,
    dashboard: DashboardState,
    pub(crate) entities: HashMap<ScopedEntity, EntityTabState>,
    dock: DockState<TabId>,
    palette: CommandPaletteState,
    pub(crate) messages: HashMap<MessageSource, Vec<SiftMessage>>,
    session_states: HashMap<(MessageSource, String), SessionState>,
    next_sequence: i64,
    generated: u64,
    paused: bool,
    tree_visible: bool,
    layout_initialized: bool,
    last_emit_at: f64,
    frame_time: f64,
    pub(crate) notice: Option<(String, f64)>,
    confirm: Option<ConfirmDialog>,
    replay_report: Option<ReplayDialog>,
    route_dialog: Option<RouteDialog>,
    edit_dialog: Option<EditDialog>,
    create_rule_dialog: Option<CreateDialog>,
    ui_config: UiConfig,
    theme_cache: ThemeCache,
    appearance: Option<Appearance>,
    pub(crate) composer: DemoComposer,
}

impl DemoApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        sift_ui::icons::install(&cc.egui_ctx);

        let mut app = Self::seeded();
        if let Some(storage) = cc.storage {
            app.ui_config.theme = match storage.get_string("sift-demo-mode").as_deref() {
                Some("dark") => ThemePreference::Dark,
                Some("light") => ThemePreference::Light,
                _ => ThemePreference::System,
            };
            if let Some(id) = storage.get_string("sift-demo-dark-preset") {
                app.ui_config.dark_theme = id;
            }
            if let Some(id) = storage.get_string("sift-demo-light-preset") {
                app.ui_config.light_theme = id;
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        if std::env::var("SIFT_DEMO_THEME").is_ok_and(|value| value.eq_ignore_ascii_case("light")) {
            app.ui_config.theme = ThemePreference::Light;
        }
        app.sync_theme(&cc.egui_ctx);
        app
    }

    #[allow(clippy::too_many_lines)] // Static fixture assembly is clearest in one place.
    pub(crate) fn seeded() -> Self {
        let queues = vec![
            queue("orders", 14, 2, 1, false),
            queue("payment-capture", 6, 0, 0, false),
            queue("billing-retry", 3, 4, 0, false),
            queue("session-work", 8, 0, 0, true),
            queue(fixtures::PAYLOAD_LAB, 0, 0, 0, false),
        ];
        let topics = vec![topic("order-events", 3), topic("inventory-events", 2)];
        let order_subscriptions = vec![
            subscription("order-events", "fulfillment", 9, 1, false),
            subscription("order-events", "analytics", 18, 0, false),
            subscription("order-events", "notifications", 4, 2, false),
        ];
        let inventory_subscriptions = vec![
            subscription("inventory-events", "allocation", 7, 0, false),
            subscription("inventory-events", "replenishment", 2, 1, false),
        ];

        let mut subscriptions = HashMap::new();
        subscriptions.insert(
            "order-events".to_owned(),
            Loadable::Loaded(order_subscriptions.clone()),
        );
        subscriptions.insert(
            "inventory-events".to_owned(),
            Loadable::Loaded(inventory_subscriptions.clone()),
        );

        let mut rules = HashMap::new();
        for subscription in order_subscriptions.iter().chain(&inventory_subscriptions) {
            let key = (
                subscription.properties.topic.clone(),
                subscription.properties.name.clone(),
            );
            rules.insert(
                key,
                Loadable::Loaded(vec![rule(
                    &subscription.properties.topic,
                    &subscription.properties.name,
                    "$Default",
                    RuleFilter::True,
                )]),
            );
        }
        rules.insert(
            ("order-events".to_owned(), "analytics".to_owned()),
            Loadable::Loaded(vec![
                rule(
                    "order-events",
                    "analytics",
                    "completed-orders",
                    RuleFilter::Sql {
                        expression: "eventType = 'order.completed'".to_owned(),
                    },
                ),
                rule(
                    "order-events",
                    "analytics",
                    "high-value",
                    RuleFilter::Sql {
                        expression: "total >= 500".to_owned(),
                    },
                ),
            ]),
        );
        let mut notifications = RuleFilter::empty_correlation();
        if let RuleFilter::Correlation {
            properties,
            property_types,
            ..
        } = &mut notifications
        {
            properties.push(("schemaVersion".into(), "3".into()));
            property_types.insert("schemaVersion".into(), CorrelationPropertyType::Int);
        }
        rules.insert(
            ("order-events".into(), "notifications".into()),
            Loadable::Loaded(vec![rule(
                "order-events",
                "notifications",
                "schema-v3",
                notifications,
            )]),
        );

        let connection = Connection {
            scope: None,
            scoped_session_required: false,
            profile_id: DEMO_NAMESPACE,
            name: "northstar-demo".to_owned(),
            environment: None,
            generation: RequestId(0),
            info: Some(NamespaceInfo {
                name: "northstar-demo".to_owned(),
                alias: Some("Browser simulation".to_owned()),
                namespace_type: Some("Messaging".to_owned()),
                messaging_sku: Some("Standard".to_owned()),
                messaging_units: Some(1),
                created_time: Some(datetime!(2025-11-03 09:30 UTC)),
                modified_time: Some(datetime!(2026-07-24 16:00 UTC)),
            }),
            tree: EntityTree {
                queues: Loadable::Loaded(queues.clone()),
                topics: Loadable::Loaded(topics),
                subscriptions,
                rules,
            },
        };

        let mut messages = HashMap::new();
        seed_source(&mut messages, EntityPath::Queue("orders".to_owned()), 12, 0);
        seed_source(
            &mut messages,
            EntityPath::Queue("payment-capture".to_owned()),
            6,
            100,
        );
        seed_source(
            &mut messages,
            EntityPath::Queue("billing-retry".to_owned()),
            3,
            200,
        );
        seed_source(
            &mut messages,
            EntityPath::Queue("session-work".to_owned()),
            8,
            300,
        );
        seed_source(
            &mut messages,
            EntityPath::Subscription {
                topic: "order-events".to_owned(),
                name: "fulfillment".to_owned(),
            },
            9,
            400,
        );
        seed_source(
            &mut messages,
            EntityPath::Subscription {
                topic: "order-events".to_owned(),
                name: "analytics".to_owned(),
            },
            18,
            500,
        );
        seed_source(
            &mut messages,
            EntityPath::Subscription {
                topic: "order-events".to_owned(),
                name: "notifications".to_owned(),
            },
            4,
            600,
        );

        seed_dead_letters(
            &mut messages,
            EntityPath::Queue("orders".to_owned()),
            2,
            700,
        );
        seed_dead_letters(
            &mut messages,
            EntityPath::Queue("billing-retry".to_owned()),
            4,
            710,
        );
        seed_dead_letters(
            &mut messages,
            EntityPath::Subscription {
                topic: "order-events".to_owned(),
                name: "fulfillment".to_owned(),
            },
            1,
            720,
        );
        for (entity, sequence) in [
            (EntityPath::Queue("orders".to_owned()), 801),
            (
                EntityPath::Subscription {
                    topic: "order-events".to_owned(),
                    name: "fulfillment".to_owned(),
                },
                802,
            ),
        ] {
            let mut row = sample_message(sequence, entity.name(), true);
            row.dead_letter_reason = Some("Forwarding destination unavailable".to_owned());
            row.dead_letter_error_description = None;
            messages.insert(
                MessageSource {
                    entity,
                    sub_queue: MessageSubQueue::TransferDeadLetter,
                },
                vec![row],
            );
        }
        for (queue, sequence) in [("billing-retry", 203), ("session-work", 307)] {
            if let Some(rows) =
                messages.get_mut(&MessageSource::main(EntityPath::Queue(queue.to_owned())))
                && let Some(row) = rows.iter_mut().find(|row| row.sequence_number == sequence)
            {
                row.state = MessageState::Deferred;
            }
        }
        fixtures::seed_payload_lab(&mut messages);

        let orders = ScopedEntity::new(DEMO_NAMESPACE, EntityPath::Queue("orders".to_owned()));
        let orders_info = EntityInfo::Queue(queues[0].clone());
        let mut orders_state = EntityTabState::new(PEEK_BATCH);
        orders_state.info = Loadable::Loaded(orders_info);
        orders_state.page = EntityPage::Messages;
        orders_state.main.rows = messages
            .get(&source(orders.path.clone(), false))
            .cloned()
            .unwrap_or_default();
        orders_state.main.selected = Some(0);
        orders_state.dead_letter.rows = messages
            .get(&source(orders.path.clone(), true))
            .cloned()
            .unwrap_or_default();

        let mut entities = HashMap::new();
        entities.insert(orders.clone(), orders_state);

        let dock = DockState::new(vec![TabId::Dashboard, TabId::Entity(orders)]);

        let mut app = Self {
            connections: vec![connection],
            filter: TreeFilter::default(),
            dashboard: DashboardState::default(),
            entities,
            dock,
            palette: CommandPaletteState::default(),
            messages,
            session_states: HashMap::from([(
                (
                    source(EntityPath::Queue("session-work".into()), false),
                    "order-1042".into(),
                ),
                SessionState::Present(br#"{"status":"processing","attempt":2}"#.as_slice().into()),
            )]),
            next_sequence: 1_000,
            generated: 0,
            paused: false,
            tree_visible: true,
            layout_initialized: false,
            last_emit_at: 0.0,
            frame_time: 0.0,
            notice: None,
            confirm: None,
            replay_report: None,
            route_dialog: None,
            edit_dialog: None,
            create_rule_dialog: None,
            composer: DemoComposer::default(),
            ui_config: UiConfig {
                peek_batch: PEEK_BATCH,
                ..UiConfig::default()
            },
            theme_cache: ThemeCache::default(),
            appearance: None,
        };
        app.sync_counts();
        app
    }

    fn tick_simulation(&mut self, ctx: &egui::Context) {
        self.frame_time = ctx.input(|input| input.time);
        if self.last_emit_at == 0.0 {
            self.last_emit_at = self.frame_time;
        }
        if !self.paused && self.frame_time - self.last_emit_at >= SIMULATION_INTERVAL {
            self.last_emit_at = self.frame_time;
            self.emit_message();
        }
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, until)| self.frame_time >= *until)
        {
            self.notice = None;
        }
        ctx.request_repaint_after(Duration::from_millis(200));
    }

    fn emit_message(&mut self) {
        let path = match self.generated % 5 {
            0 | 3 => EntityPath::Queue("orders".to_owned()),
            1 => EntityPath::Queue("payment-capture".to_owned()),
            2 => EntityPath::Subscription {
                topic: "order-events".to_owned(),
                name: "fulfillment".to_owned(),
            },
            _ => EntityPath::Subscription {
                topic: "order-events".to_owned(),
                name: "analytics".to_owned(),
            },
        };
        let dead_letter = self.generated > 0 && self.generated.is_multiple_of(11);
        let message = sample_message(self.next_sequence, path.name(), dead_letter);
        self.next_sequence += 1;
        self.generated += 1;

        let message_source = source(path.clone(), dead_letter);
        self.messages
            .entry(message_source.clone())
            .or_default()
            .push(message.clone());

        let scoped = ScopedEntity::new(DEMO_NAMESPACE, path);
        if let Some(state) = self.entities.get_mut(&scoped) {
            let view = state.view_mut(message_source.sub_queue);
            if !view.rows.is_empty() && !view.has_peeked() {
                view.rows.push(message);
                view.trim_front_rows(200);
                view.invalidate_row_cache();
            }
        }
        self.sync_counts();
    }

    #[allow(clippy::too_many_lines)] // dispatches the shared desktop actions to simulated operations
    pub(crate) fn run_action(&mut self, action: AppAction) {
        match action {
            #[cfg(not(target_arch = "wasm32"))]
            AppAction::EditTriageView { .. } => {} // The demo has no saved connection profiles.
            AppAction::OpenEntity(scoped) | AppAction::DockEntity(scoped) => {
                self.open_entity(scoped);
            }
            AppAction::OpenEntityPage { scoped, page } => {
                self.open_entity(scoped.clone());
                if let Some(state) = self.entities.get_mut(&scoped)
                    && matches!(
                        scoped.path,
                        EntityPath::Queue(_) | EntityPath::Subscription { .. }
                    )
                {
                    if state.page == EntityPage::Sessions && page != EntityPage::Sessions {
                        state.sessions.release();
                    }
                    state.page = page;
                }
            }
            AppAction::OpenDashboard => {
                let tab = TabId::Dashboard;
                if !self.focus_tab(&tab) {
                    self.dock.push_to_focused_leaf(tab);
                }
            }
            AppAction::PeekMessages {
                source,
                from_seq,
                count,
                ..
            } => self.peek(&source, from_seq, count, from_seq.is_some()),
            AppAction::PeekFromSequence {
                source,
                sequence,
                count,
                ..
            } => {
                self.peek(&source, Some(sequence), count, false);
            }
            AppAction::ReceiveMessages {
                source,
                mode,
                count,
                ..
            } => self.receive(&source, mode, count),
            AppAction::ActOnLocks {
                ns,
                source,
                action,
                selected,
            } => {
                if ns != DEMO_NAMESPACE || selected.is_empty() {
                    return;
                }
                match action {
                    LockAction::Renew => {
                        self.act_on_locks(&source, selected, action, OffsetDateTime::now_utc());
                    }
                    LockAction::Settle(disposition) => {
                        let review = sift_ui::ui::checked_rows::HiddenLockReview::for_settlement(
                            self.message_view_mut(&source),
                            &selected,
                            OffsetDateTime::now_utc(),
                        );
                        let selected = review.as_ref().map_or(
                            selected,
                            sift_ui::ui::checked_rows::HiddenLockReview::eligible,
                        );
                        let pending = PendingConfirm::SettleLocks {
                            ns,
                            source,
                            selected,
                            disposition,
                            review,
                        };
                        if let Some(typed) = pending.confirmation_policy(None, false) {
                            let name = &self.connections[0].name;
                            self.confirm =
                                Some(ConfirmDialog::new(pending, None, name, name.clone(), typed));
                        } else {
                            self.confirmed_settlement(pending);
                        }
                    }
                }
            }
            AppAction::RequestPurge { ns, source } => {
                let Some(connection) = self
                    .connections
                    .iter()
                    .find(|connection| connection.profile_id == ns)
                else {
                    return;
                };
                self.confirm = Some(ConfirmDialog::new(
                    PendingConfirm::Purge { ns, source },
                    None,
                    &connection.name,
                    connection.name.clone(),
                    true,
                ));
            }
            AppAction::ResubmitAll { ns, source, target } => {
                if matches!(target, EntityPath::Topic(_)) {
                    let name = &self.connections[0].name;
                    self.confirm = Some(ConfirmDialog::new(
                        PendingConfirm::ResubmitAll { ns, source, target },
                        None,
                        name,
                        name.clone(),
                        false,
                    ));
                } else {
                    self.resubmit_all(&source, &target);
                }
            }
            AppAction::ReplaySelected {
                ns,
                source,
                preview,
            } => {
                if let Some(destination) = source
                    .replay_destination()
                    .filter(|_| !preview.selected.is_empty())
                {
                    let name = &self.connections[0].name;
                    self.confirm = Some(ConfirmDialog::new(
                        PendingConfirm::ReplaySelected {
                            ns,
                            source,
                            destination,
                            preview,
                        },
                        None,
                        name,
                        name.clone(),
                        false,
                    ));
                }
            }
            AppAction::OpenRoutedReplay {
                ns,
                source,
                preview,
            } => {
                self.route_dialog = RouteDialog::new(&self.connections, ns, source, preview);
            }
            AppAction::CancelReplay { .. } => {}
            AppAction::CancelScheduled {
                target,
                sequence_number,
                ..
            } => self.cancel_scheduled(target, sequence_number),
            AppAction::ReceiveDeferred {
                source,
                sequence_numbers,
                ..
            } => self.receive_deferred(&source, &sequence_numbers, None),
            AppAction::RetrieveDeferredSequence {
                source, sequence, ..
            } => {
                self.receive_deferred(&source, &[sequence], Some(sequence));
            }
            AppAction::BrowseSession {
                source,
                session_id,
                count,
                ..
            } => self.browse_session(source, session_id, count),
            AppAction::ReceiveSession {
                source,
                lease_id,
                count,
                sequence_numbers,
                ..
            } => {
                self.receive_session(&source, lease_id, count, &sequence_numbers);
            }
            AppAction::RenewSession {
                source,
                lease_id,
                lock_token,
                ..
            } => {
                self.renew_session(&source, lease_id, lock_token.as_deref());
            }
            AppAction::ReadSessionState(target) => self.session_state(&target, None),
            AppAction::ChangeSessionState { target, change } => {
                self.session_state(&target, Some(&change));
            }
            AppAction::SettleSessionMessage {
                source,
                lease_id,
                lock_token,
                disposition,
                ..
            } => {
                self.settle_session(&source, lease_id, &lock_token, disposition);
            }
            AppAction::ReleaseSession { source, .. } => {
                let scoped = ScopedEntity::new(DEMO_NAMESPACE, source.entity);
                if let Some(state) = self.entities.get_mut(&scoped) {
                    state.sessions.release();
                }
                self.note("Released the simulated session");
            }
            AppAction::OpenSendDialog {
                ns,
                target,
                prefill,
            } => {
                if let Err(notice) = self.composer.open(ns, target, prefill.map(|m| *m)) {
                    self.note(notice);
                }
            }
            AppAction::SaveMessageBody(message) => {
                match self.composer.save_message_body(&message) {
                    Ok(notice) | Err(notice) => self.note(notice),
                }
            }
            AppAction::SaveMessageTemplate(message) => {
                match self.composer.save_message_template(&message) {
                    Ok(notice) | Err(notice) => self.note(notice),
                }
            }
            AppAction::ExportMessageRows { format, rows } => {
                match self.composer.export_rows(format, rows) {
                    Ok(notice) | Err(notice) => self.note(notice),
                }
            }
            AppAction::RefreshEntity(scoped) => self.refresh_entity(&scoped),
            AppAction::UpdateEntity { info, .. } => {
                self.update_entity(*info);
                self.note("Entity status updated in the simulation");
            }
            AppAction::OpenEditDialog { ns, info } => {
                let sku = self
                    .connections
                    .first()
                    .and_then(|c| c.info.as_ref())
                    .and_then(|i| i.messaging_sku.as_deref());
                self.edit_dialog = Some(EditDialog::new(ns, &info, sku));
            }
            AppAction::OpenCreateDialog {
                ns,
                kind: kind @ CreateKind::Rule { .. },
            } => {
                self.create_rule_dialog = Some(CreateDialog::new(ns, kind));
            }
            AppAction::SetDashboardAutoRefresh(mode) => {
                self.dashboard.auto_refresh = mode;
            }
            AppAction::RefreshDashboard
            | AppAction::LoadQueues(_)
            | AppAction::LoadTopics(_)
            | AppAction::LoadSubscriptions { .. }
            | AppAction::LoadRules { .. } => {
                self.sync_counts();
                self.note("Simulation data refreshed");
            }
            AppAction::RefreshTree(_) => {
                self.sync_counts();
                self.note("Namespace tree refreshed");
            }
            AppAction::PopOutEntity(_) => {
                self.note("Detached windows are available in the desktop application");
            }
            AppAction::OpenConnectDialog
            | AppAction::Disconnect(_)
            | AppAction::ImportLegacyProfiles
            | AppAction::OpenCreateDialog { .. }
            | AppAction::RequestDelete(_)
            | AppAction::CancelOp(_)
            | AppAction::ExportNamespace(_)
            | AppAction::ImportNamespace { .. } => {
                self.note("This command is disabled in the public simulation");
            }
        }
    }

    fn open_entity(&mut self, scoped: ScopedEntity) {
        let info = self.lookup_info(&scoped.path);
        let state = self
            .entities
            .entry(scoped.clone())
            .or_insert_with(|| EntityTabState::new(PEEK_BATCH));
        if let Some(info) = info {
            state.info = Loadable::Loaded(info);
        }

        let tab = TabId::Entity(scoped);
        if !self.focus_tab(&tab) {
            self.dock.push_to_focused_leaf(tab);
        }
    }

    fn focus_tab(&mut self, tab: &TabId) -> bool {
        let Some(location) = self.dock.find_tab(tab) else {
            return false;
        };
        let _ = self.dock.set_active_tab(location);
        self.dock.set_focused_node_and_surface(location.node_path());
        true
    }

    fn peek(
        &mut self,
        message_source: &MessageSource,
        from_seq: Option<i64>,
        count: u32,
        append: bool,
    ) {
        let mut candidates: Vec<_> = self
            .messages
            .get(message_source)
            .into_iter()
            .flatten()
            .filter(|message| from_seq.is_none_or(|sequence| message.sequence_number >= sequence))
            .collect();
        candidates.sort_unstable_by_key(|message| message.sequence_number);
        let rows = candidates
            .into_iter()
            .take(count as usize)
            .cloned()
            .map(|mut message| {
                clear_lock(&mut message);
                message
            })
            .collect();
        let view = self.message_view_mut(message_source);
        view.apply_peek(rows, from_seq, append);
        view.loading = false;
        view.error = None;
        self.note("Peek completed");
    }

    fn receive(&mut self, message_source: &MessageSource, mode: ReceiveMode, count: u32) {
        self.receive_at(message_source, mode, count, OffsetDateTime::now_utc());
    }

    fn receive_at(
        &mut self,
        message_source: &MessageSource,
        mode: ReceiveMode,
        count: u32,
        now: OffsetDateTime,
    ) {
        if message_source.require_receivable().is_err() {
            return;
        }
        let take = count as usize;
        // The source, not the current message view, owns outstanding locks.
        let available = |message: &SiftMessage| {
            message.state == MessageState::Active && !has_live_lock(message, now)
        };
        let messages = self.messages.entry(message_source.clone()).or_default();
        let rows = match mode {
            ReceiveMode::PeekLock => messages
                .iter_mut()
                .filter(|message| available(message))
                .take(take)
                .map(|message| {
                    lock_message(message, now);
                    message.delivery_count = Some(message.delivery_count.unwrap_or(0) + 1);
                    message.clone()
                })
                .collect(),
            ReceiveMode::ReceiveAndDelete => messages
                .extract_if(.., |message| available(message))
                .take(take)
                .map(|mut message| {
                    clear_lock(&mut message);
                    message
                })
                .collect(),
        };

        let view = self.message_view_mut(message_source);
        view.replace_rows(rows);
        view.loading = false;
        view.error = None;
        view.notice = None;
        self.sync_counts();
        self.note(match mode {
            ReceiveMode::PeekLock => "Messages received with simulated locks",
            ReceiveMode::ReceiveAndDelete => "Messages received and removed",
        });
    }

    #[cfg(test)]
    fn settle(
        &mut self,
        message_source: &MessageSource,
        lock_token: &str,
        disposition: Disposition,
    ) {
        self.settle_at(
            message_source,
            lock_token,
            disposition,
            OffsetDateTime::now_utc(),
        );
    }

    #[cfg(test)]
    fn settle_at(
        &mut self,
        message_source: &MessageSource,
        lock_token: &str,
        disposition: Disposition,
        now: OffsetDateTime,
    ) {
        if let Some(row) = self
            .messages
            .get(message_source)
            .into_iter()
            .flatten()
            .find(|row| row.lock_token.as_deref() == Some(lock_token))
        {
            let delivery = HeldDelivery {
                sequence_number: row.sequence_number,
                lock_token: lock_token.to_owned(),
            };
            self.act_on_locks(
                message_source,
                vec![delivery],
                LockAction::Settle(disposition),
                now,
            );
        }
    }

    fn confirmed_settlement(&mut self, pending: PendingConfirm) {
        if let PendingConfirm::SettleLocks {
            source,
            selected,
            disposition,
            review,
            ..
        } = pending
        {
            let now = OffsetDateTime::now_utc();
            if review.is_some_and(|review| !review.is_current(self.message_view_mut(&source), now))
            {
                self.note("Checked deliveries or their locks changed. Review the selection again.");
                return;
            }
            self.act_on_locks(&source, selected, LockAction::Settle(disposition), now);
        }
    }

    fn act_on_locks(
        &mut self,
        source_path: &MessageSource,
        selected: Vec<HeldDelivery>,
        action: LockAction,
        now: OffsetDateTime,
    ) {
        let validation = action.validate(source_path);
        let mut outcomes = HashMap::new();
        let mut entries = Vec::with_capacity(selected.len());
        for delivery in selected {
            let key = (delivery.lock_token.clone(), delivery.sequence_number);
            if let std::collections::hash_map::Entry::Vacant(entry) = outcomes.entry(key) {
                entry.insert(entries.len());
                entries.push(LockEntry {
                    delivery,
                    outcome: match &validation {
                        Ok(()) => LockOutcome::Unavailable(
                            "This simulated delivery is no longer held on this source.".into(),
                        ),
                        Err(error) => LockOutcome::NotAttempted(error.message.clone()),
                    },
                });
            }
        }
        if validation.is_ok()
            && let Some(messages) = self.messages.get_mut(source_path)
        {
            let mut settled: Vec<_> = messages
                .extract_if(.., |row| {
                    let Some(token) = &row.lock_token else {
                        return false;
                    };
                    let Some(&index) = outcomes.get(&(token.clone(), row.sequence_number)) else {
                        return false;
                    };
                    let outcome = &mut entries[index].outcome;
                    if let Some(until) = row.locked_until.filter(|&until| until <= now) {
                        *outcome = LockOutcome::Expired(until);
                        return false;
                    }
                    match &action {
                        LockAction::Renew => {
                            let until = now + time::Duration::minutes(1);
                            row.locked_until = Some(until);
                            *outcome = LockOutcome::Renewed(until);
                            false
                        }
                        LockAction::Settle(disposition) => {
                            *outcome = LockOutcome::Settled;
                            clear_lock(row);
                            disposition != &Disposition::Abandon
                        }
                    }
                })
                .collect();
            match &action {
                LockAction::Settle(Disposition::Defer) => {
                    for message in &mut settled {
                        message.state = MessageState::Deferred;
                    }
                    messages.append(&mut settled);
                }
                LockAction::Settle(Disposition::DeadLetter {
                    reason,
                    description,
                }) => {
                    for message in &mut settled {
                        message.dead_letter_reason.clone_from(reason);
                        message
                            .dead_letter_error_description
                            .clone_from(description);
                        message.dead_letter_source = Some(source_path.entity.to_string());
                    }
                    self.messages
                        .entry(source(source_path.entity.clone(), true))
                        .or_default()
                        .append(&mut settled);
                }
                _ => {}
            }
        }
        self.message_view_mut(source_path)
            .apply_lock_report(LockReport { action, entries });
        self.sync_counts();
    }

    fn apply_disposition(
        &mut self,
        message_source: &MessageSource,
        mut selected: SiftMessage,
        disposition: Disposition,
    ) {
        let lock_token = selected.lock_token.take();
        selected.locked_until = None;
        if disposition == Disposition::Abandon {
            if let Some(token) = lock_token {
                self.message_view_mut(message_source).clear_lock(&token);
            }
            self.note("Abandoned the message");
            return;
        }
        if let Some(messages) = self.messages.get_mut(message_source)
            && let Some(index) = messages
                .iter()
                .position(|message| message.sequence_number == selected.sequence_number)
        {
            messages.remove(index);
        }

        let verb = disposition.verb();
        match disposition {
            Disposition::Defer => {
                selected.state = MessageState::Deferred;
                self.messages
                    .entry(message_source.clone())
                    .or_default()
                    .push(selected);
            }
            Disposition::DeadLetter {
                reason,
                description,
            } => {
                selected.dead_letter_reason = reason.or_else(|| Some("sift demo".to_owned()));
                selected.dead_letter_error_description = description;
                selected.dead_letter_source = Some(message_source.entity.to_string());
                self.messages
                    .entry(source(message_source.entity.clone(), true))
                    .or_default()
                    .push(selected);
            }
            Disposition::Complete | Disposition::Abandon => {}
        }
        if let Some(token) = lock_token {
            self.message_view_mut(message_source)
                .remove_by_lock_token(&token);
        }
        self.sync_counts();
        self.note(format!("{verb} the message"));
    }

    fn purge(&mut self, message_source: &MessageSource) {
        if message_source.require_receivable().is_err() {
            return;
        }
        self.messages
            .entry(message_source.clone())
            .or_default()
            .clear();
        let view = self.message_view_mut(message_source);
        view.replace_rows(Vec::new());
        self.sync_counts();
        self.note("Purged the simulated source");
    }

    fn show_confirm(&mut self, ctx: &egui::Context) {
        let Some(mut confirm) = self.confirm.take() else {
            return;
        };
        match dialogs::show_confirm(ctx, &mut confirm) {
            Some(ConfirmAction::Confirm) => match confirm.action {
                PendingConfirm::Purge { source, .. } => self.purge(&source),
                PendingConfirm::ResubmitAll { source, target, .. } => {
                    self.resubmit_all(&source, &target);
                }
                PendingConfirm::ReplaySelected {
                    source,
                    destination,
                    preview,
                    ..
                } => {
                    self.replay_selected(source, destination, preview.selected);
                }
                action @ PendingConfirm::SettleLocks { .. } => self.confirmed_settlement(action),
                _ => {}
            },
            Some(ConfirmAction::Close) => {}
            None => self.confirm = Some(confirm),
        }
    }

    fn replay_selected(
        &mut self,
        dead_letter: MessageSource,
        destination: EntityPath,
        selected: Vec<ReplaySelection>,
    ) {
        self.replay_messages(
            dead_letter,
            destination,
            ReplayScope::Selected(selected),
            ReplayMode::Move,
            None,
        );
    }

    fn replay_messages(
        &mut self,
        dead_letter: MessageSource,
        destination: EntityPath,
        scope: ReplayScope,
        mode: ReplayMode,
        patch: Option<&ReplayPatch>,
    ) {
        let now = OffsetDateTime::now_utc();
        let bulk = matches!(scope, ReplayScope::All);
        let selected = match scope {
            ReplayScope::Selected(selected) => selected,
            ReplayScope::All => self
                .messages
                .entry(dead_letter.clone())
                .or_default()
                .iter_mut()
                .filter(|message| {
                    message.state == MessageState::Active && !has_live_lock(message, now)
                })
                .map(|message| {
                    lock_message(message, now);
                    ReplaySelection {
                        sequence_number: message.sequence_number,
                        lock_token: message.lock_token.clone().unwrap_or_default(),
                    }
                })
                .collect(),
        };
        let mut warning = None;
        let mut budget = MatchBudget::new(TOPIC_FILTER_WORK);
        let entries = selected
            .into_iter()
            .map(|selection| {
                let mut replay = || -> Result<ReplayOutcome, String> {
                    let lock_expired = "The selected delivery no longer has a simulated lock.";
                    let originals = self.messages.get_mut(&dead_letter).ok_or(lock_expired)?;
                    let index = originals
                        .iter()
                        .position(|message| {
                            message.sequence_number == selection.sequence_number
                                && message.lock_token.as_ref() == Some(&selection.lock_token)
                                && has_live_lock(message, now)
                        })
                        .ok_or(lock_expired)?;
                    let mut message = originals[index].clone();
                    let destination_id = prepare_replay(&mut message, self.next_sequence);
                    if let Some(patch) = patch {
                        apply_replay_patch(&mut message, patch);
                    }
                    let deliveries = match &destination {
                        EntityPath::Topic(topic) => self.topic_deliveries(
                            topic,
                            std::slice::from_ref(&message),
                            &mut warning,
                            &mut budget,
                        ),
                        _ => Ok(vec![(destination.clone(), vec![message])]),
                    };
                    if let Some(originals) = self.messages.get_mut(&dead_letter) {
                        if deliveries.is_ok() && mode == ReplayMode::Move {
                            originals.remove(index);
                        } else if deliveries.is_err() && bulk {
                            // Bulk replay acquired this temporary lock itself.
                            clear_lock(&mut originals[index]);
                        }
                    }
                    let deliveries = deliveries.map_err(|error| error.to_string())?;
                    self.next_sequence += 1;
                    self.store_deliveries(deliveries);
                    Ok(match mode {
                        ReplayMode::Copy => ReplayOutcome::Copied { destination_id },
                        ReplayMode::Move => ReplayOutcome::Completed { destination_id },
                    })
                };
                let outcome = replay().unwrap_or_else(|reason| ReplayOutcome::Failed { reason });
                ReplayEntry { selection, outcome }
            })
            .collect();
        let report = ReplayReport {
            source: dead_letter,
            destination,
            entries,
            stopped: None,
        };
        let view = self.message_view_mut(&report.source);
        view.apply_replay_report(&report);
        if bulk {
            view.rows.retain(|row| {
                !report.entries.iter().any(|entry| {
                    matches!(entry.outcome, ReplayOutcome::Completed { .. })
                        && entry.selection.sequence_number == row.sequence_number
                })
            });
            view.retain_loaded_export_selection();
            view.invalidate_row_cache();
        }
        self.sync_counts();
        let namespace = self.connections[0].name.clone();
        self.replay_report = Some(ReplayDialog::with_destination(
            report,
            namespace.clone(),
            patch.map(|_| namespace),
        ));
        if let Some(warning) = warning {
            self.note(warning);
        }
    }

    fn show_replay_route(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.route_dialog.take() else {
            return;
        };
        let scoped = ScopedEntity::new(dialog.source_namespace(), dialog.source.entity.clone());
        let view = self.entities.get(&scoped).map(|tab| &tab.dead_letter);
        match dialog.show(ctx, &self.connections, view) {
            Some(RouteAction::Dispatch) => match dialog.dispatch(&self.connections) {
                Ok((plan, _, _)) => self.replay_messages(
                    dialog.source,
                    plan.target.entity,
                    plan.scope,
                    plan.mode,
                    Some(&plan.patch),
                ),
                Err(error) => self.note(error),
            },
            Some(RouteAction::Close) => {}
            Some(RouteAction::Load(_)) | None => self.route_dialog = Some(dialog),
        }
    }

    fn resubmit_all(&mut self, dead_letter_source: &MessageSource, target: &EntityPath) {
        if !dead_letter_source.is_dead_letter() {
            return;
        }
        if let EntityPath::Topic(topic) = target {
            self.resubmit_topic(dead_letter_source, topic);
            return;
        }
        let mut messages = self.messages.remove(dead_letter_source).unwrap_or_default();
        for message in &mut messages {
            message.dead_letter_reason = None;
            message.dead_letter_error_description = None;
            message.dead_letter_source = None;
            message.enqueued_sequence_number = None;
            message.scheduled_enqueue_time = None;
            message.lock_token = None;
            message.locked_until = None;
            message.state = MessageState::Active;
        }
        let count = messages.len();
        self.messages
            .entry(source(dead_letter_source.entity.clone(), false))
            .or_default()
            .append(&mut messages);
        let view = self.message_view_mut(dead_letter_source);
        view.replace_rows(Vec::new());
        self.sync_counts();
        self.note(format!("Resubmitted {count} simulated messages"));
    }

    fn resubmit_topic(&mut self, dead_letter: &MessageSource, topic: &str) {
        let mut messages = self.messages.get(dead_letter).cloned().unwrap_or_default();
        let mut next_sequence = self.next_sequence;
        for message in &mut messages {
            prepare_replay(message, next_sequence);
            next_sequence += 1;
        }
        let mut warning = None;
        match self.topic_deliveries(
            topic,
            &messages,
            &mut warning,
            &mut MatchBudget::new(TOPIC_FILTER_WORK),
        ) {
            Ok(deliveries) => {
                self.messages.remove(dead_letter);
                self.next_sequence = next_sequence;
                self.store_deliveries(deliveries);
                self.message_view_mut(dead_letter).replace_rows(Vec::new());
                self.sync_counts();
                self.note(delivery_notice(
                    format!("Resubmitted {} simulated messages", messages.len()),
                    warning,
                ));
            }
            Err(error) => self.note(format!("Nothing was resubmitted: {error}.")),
        }
    }

    fn cancel_scheduled(&mut self, target: EntityPath, sequence_number: i64) {
        let message_source = source(target, false);
        if let Some(messages) = self.messages.get_mut(&message_source) {
            messages.retain(|message| message.sequence_number != sequence_number);
        }
        let view = self.message_view_mut(&message_source);
        view.rows
            .retain(|message| message.sequence_number != sequence_number);
        view.retain_loaded_export_selection();
        view.invalidate_row_cache();
        self.sync_counts();
        self.note("Cancelled the scheduled message");
    }

    fn receive_deferred(
        &mut self,
        message_source: &MessageSource,
        sequences: &[i64],
        explicit: Option<i64>,
    ) {
        if message_source.require_receivable().is_err() {
            return;
        }
        let now = OffsetDateTime::now_utc();
        let rows: Vec<_> = self
            .messages
            .get_mut(message_source)
            .into_iter()
            .flatten()
            .filter(|message| {
                message.state == MessageState::Deferred
                    && sequences.contains(&message.sequence_number)
                    && !has_live_lock(message, now)
            })
            .map(|message| {
                lock_message(message, now);
                message.clone()
            })
            .collect();
        let view = self.message_view_mut(message_source);
        view.error = None;
        view.notice = None;
        if let Some(sequence) = explicit {
            view.apply_deferred(sequence, rows);
        } else {
            view.deferred_seqs
                .retain(|sequence| !rows.iter().any(|row| row.sequence_number == *sequence));
            view.replace_rows(rows);
            self.note("Retrieved deferred messages");
        }
    }

    fn browse_session(
        &mut self,
        message_source: MessageSource,
        session_id: Option<String>,
        count: u32,
    ) {
        if message_source.sub_queue != MessageSubQueue::Main {
            return;
        }
        let wanted = session_id.unwrap_or_else(|| "order-1042".to_owned());
        let opaque_state = self
            .session_states
            .get(&(message_source.clone(), wanted.clone()))
            .cloned()
            .unwrap_or_default();
        let messages: Vec<SiftMessage> = self
            .messages
            .get(&message_source)
            .into_iter()
            .flatten()
            .filter(|message| message.session_id.as_deref() == Some(wanted.as_str()))
            .take(count as usize)
            .cloned()
            .map(|mut row| {
                clear_lock(&mut row);
                row
            })
            .collect();
        let scoped = ScopedEntity::new(DEMO_NAMESPACE, message_source.entity);
        let state = self
            .entities
            .entry(scoped)
            .or_insert_with(|| EntityTabState::new(PEEK_BATCH));
        state.sessions.release();
        state.sessions.error = None;
        state.sessions.replace_snapshot(SessionSnapshot {
            lease_id: Uuid::new_v4(),
            session_id: wanted,
            locked_until: OffsetDateTime::now_utc() + time::Duration::minutes(1),
            state: opaque_state,
            messages,
        });
        self.note("Accepted the simulated session");
    }

    fn session_state(&mut self, target: &SessionStateTarget, change: Option<&SessionStateChange>) {
        if target.ns != DEMO_NAMESPACE {
            return;
        }
        let scoped = ScopedEntity::new(target.ns, target.source.entity.clone());
        let Some(tab) = self.entities.get_mut(&scoped) else {
            return;
        };
        let view = &mut tab.sessions;
        if tab.page != EntityPage::Sessions
            || view.loading
            || !view.state_target_is_current(target, OffsetDateTime::now_utc())
            || change.is_some_and(|change| !view.state_change_reviewed(target, change))
        {
            return;
        }
        let key = (target.source.clone(), target.session_id.clone());
        let state = match change {
            Some(SessionStateChange::Set(bytes)) => SessionState::Present(bytes.clone()),
            Some(SessionStateChange::Clear) => SessionState::Missing,
            None => self.session_states.get(&key).cloned().unwrap_or_default(),
        };
        if change.is_some() {
            self.session_states.insert(key, state.clone());
        }
        // The demo responds synchronously, through the same view transition.
        let req = RequestId(0);
        view.begin_state(req, target.clone(), change.cloned());
        view.finish_state(req, target, Ok(state));
    }

    fn receive_session(
        &mut self,
        source: &MessageSource,
        lease_id: Uuid,
        count: u32,
        sequences: &[i64],
    ) {
        let scoped = ScopedEntity::new(DEMO_NAMESPACE, source.entity.clone());
        let Some(view) = self
            .entities
            .get_mut(&scoped)
            .map(|state| &mut state.sessions)
        else {
            return;
        };
        let Some(snapshot) = &mut view.snapshot else {
            return;
        };
        if snapshot.lease_id != lease_id || snapshot.lock_expired(OffsetDateTime::now_utc()) {
            return;
        }
        let session_id = snapshot.session_id.clone();
        let rows = self
            .messages
            .get(source)
            .into_iter()
            .flatten()
            .filter(|message| {
                message.session_id.as_deref() == Some(session_id.as_str())
                    && (if sequences.is_empty() {
                        message.state == MessageState::Active
                    } else {
                        message.state == MessageState::Deferred
                            && sequences.contains(&message.sequence_number)
                    })
                    && !snapshot.messages.iter().any(|row| {
                        row.sequence_number == message.sequence_number && row.lock_token.is_some()
                    })
            })
            .take(count as usize)
            .cloned()
            .collect::<Vec<_>>();
        view.error = None;
        if !sequences.is_empty() && rows.is_empty() {
            view.error = Some(format!(
                "No deferred messages were returned for {sequences:?} in this session."
            ));
            return;
        }
        for mut row in rows {
            view.deferred.retain(|seq| *seq != row.sequence_number);
            row.lock_token = Some(format!("demo-session-lock-{}", row.sequence_number));
            row.locked_until = Some(snapshot.locked_until);
            snapshot
                .messages
                .retain(|message| message.sequence_number != row.sequence_number);
            snapshot.messages.push(row);
        }
        snapshot
            .messages
            .sort_by_key(|message| message.sequence_number);
        view.loading = false;
        self.note("Received session messages with simulated locks");
    }

    fn renew_session(&mut self, source: &MessageSource, lease_id: Uuid, token: Option<&str>) {
        let scoped = ScopedEntity::new(DEMO_NAMESPACE, source.entity.clone());
        let Some(view) = self
            .entities
            .get_mut(&scoped)
            .map(|state| &mut state.sessions)
        else {
            return;
        };
        let Some(snapshot) = &mut view.snapshot else {
            return;
        };
        if snapshot.lease_id != lease_id || snapshot.lock_expired(OffsetDateTime::now_utc()) {
            return;
        }
        let until = OffsetDateTime::now_utc() + time::Duration::minutes(1);
        if token.is_some_and(|token| {
            !snapshot
                .messages
                .iter()
                .any(|row| row.lock_token.as_deref() == Some(token))
        }) {
            return;
        }
        snapshot.locked_until = until;
        for row in &mut snapshot.messages {
            if row.lock_token.is_some() {
                row.locked_until = Some(until);
            }
        }
        self.note("Renewed the simulated lock");
    }

    fn settle_session(
        &mut self,
        source: &MessageSource,
        lease_id: Uuid,
        token: &str,
        disposition: Disposition,
    ) {
        let scoped = ScopedEntity::new(DEMO_NAMESPACE, source.entity.clone());
        let Some(view) = self
            .entities
            .get_mut(&scoped)
            .map(|state| &mut state.sessions)
        else {
            return;
        };
        let Some(snapshot) = &mut view.snapshot else {
            return;
        };
        if snapshot.lease_id != lease_id || snapshot.lock_expired(OffsetDateTime::now_utc()) {
            return;
        }
        let Some(selected) = snapshot
            .messages
            .iter()
            .find(|row| row.lock_token.as_deref() == Some(token))
            .cloned()
        else {
            return;
        };
        if disposition == Disposition::Defer && !view.deferred.contains(&selected.sequence_number) {
            view.deferred.push(selected.sequence_number);
        }
        // Reuse the message simulation's dispositions, then remove the
        // settled delivery from the session workspace for every disposition.
        snapshot
            .messages
            .retain(|row| row.lock_token.as_deref() != Some(token));
        self.apply_disposition(source, selected, disposition);
    }

    fn show_composer(&mut self, ctx: &egui::Context) {
        let environment = self.composer.dialog_namespace().and_then(|ns| {
            self.connections
                .iter()
                .find(|connection| connection.profile_id == ns)
                .and_then(|connection| connection.environment)
        });
        let connections = &self.connections;
        let outcome = self.composer.show(ctx, environment, |target| {
            target_requires_session(connections, target)
        });
        match outcome {
            ComposerOutcome::None => {}
            ComposerOutcome::Notice(notice) => self.note(notice),
            ComposerOutcome::Submitted(batch) => {
                let result = self.apply_submitted_messages(&batch);
                self.composer.finish_submission(result);
            }
        }
    }

    pub(crate) fn apply_submitted_messages(
        &mut self,
        batch: &SubmittedBatch,
    ) -> Result<(), String> {
        let mut next_sequence = self.next_sequence;
        let messages =
            build_simulated_messages(batch, &mut next_sequence, OffsetDateTime::now_utc());
        let mut warning = None;
        let deliveries = match &batch.target {
            EntityPath::Topic(topic) => self
                .topic_deliveries(
                    topic,
                    &messages,
                    &mut warning,
                    &mut MatchBudget::new(TOPIC_FILTER_WORK),
                )
                .map_err(|error| format!("Nothing was sent: {error}. Try a smaller batch."))?,
            other => vec![(other.clone(), messages)],
        };
        self.next_sequence = next_sequence;
        self.store_deliveries(deliveries);
        self.sync_counts();
        self.note(delivery_notice(submission_notice(batch), warning));
        Ok(())
    }

    fn store_deliveries(&mut self, deliveries: Vec<(EntityPath, Vec<SiftMessage>)>) {
        for (destination, delivered) in deliveries {
            let message_source = source(destination.clone(), false);
            let scoped = ScopedEntity::new(DEMO_NAMESPACE, destination);
            if let Some(state) = self.entities.get_mut(&scoped) {
                let view = &mut state.main;
                if !view.rows.is_empty()
                    && !view.has_peeked()
                    && !view.rows.iter().any(|row| row.lock_token.is_some())
                {
                    view.rows.extend_from_slice(&delivered);
                    view.trim_front_rows(200);
                    view.invalidate_row_cache();
                }
            }
            self.messages
                .entry(message_source)
                .or_default()
                .extend(delivered);
        }
    }

    fn topic_deliveries(
        &self,
        topic: &str,
        messages: &[SiftMessage],
        warning: &mut Option<String>,
        budget: &mut MatchBudget,
    ) -> Result<Vec<(EntityPath, Vec<SiftMessage>)>, PreviewError> {
        let Some(tree) = self.connections.first().map(|connection| &connection.tree) else {
            return Ok(Vec::new());
        };
        let Some(Loadable::Loaded(subscriptions)) = tree.subscriptions.get(topic) else {
            return Ok(Vec::new());
        };
        let mut deliveries = Vec::new();
        for subscription in subscriptions {
            let name = &subscription.properties.name;
            let Some(Loadable::Loaded(rules)) = tree.rules.get(&(topic.to_owned(), name.clone()))
            else {
                warning.get_or_insert_with(|| {
                    format!("Skipped {name}: simulation rules unavailable.")
                });
                continue;
            };
            let filters: Vec<_> = rules
                .iter()
                .filter_map(|rule| {
                    let rule = &rule.properties;
                    let error = if rule.action.is_some() {
                        "SQL actions are unsupported in the simulation.".into()
                    } else {
                        match PreparedFilter::new(&rule.filter) {
                            Ok(filter) => return Some((rule.name.as_str(), filter)),
                            Err(error) => error.to_string(),
                        }
                    };
                    warning.get_or_insert_with(|| format!("Skipped {name}/{}: {error}", rule.name));
                    None
                })
                .collect();
            let mut matched = Vec::new();
            for message in messages {
                let sample = FilterSample::from(message);
                for (rule_name, filter) in &filters {
                    match filter.matches_with_budget(&sample, budget) {
                        Ok(true) => {
                            matched.push(message);
                            break;
                        }
                        Ok(false) => {}
                        Err(PreviewError::WorkLimit) => return Err(PreviewError::WorkLimit),
                        Err(error) => {
                            warning.get_or_insert_with(|| {
                                format!("Skipped {name}/{rule_name}: {error}")
                            });
                        }
                    }
                }
            }
            if !matched.is_empty() {
                deliveries.push((
                    EntityPath::Subscription {
                        topic: topic.into(),
                        name: name.clone(),
                    },
                    matched,
                ));
            }
        }
        Ok(deliveries
            .into_iter()
            .map(|(path, rows)| (path, rows.into_iter().cloned().collect()))
            .collect())
    }

    fn refresh_entity(&mut self, scoped: &ScopedEntity) {
        if let Some(info) = self.lookup_info(&scoped.path)
            && let Some(state) = self.entities.get_mut(scoped)
        {
            state.info = Loadable::Loaded(info);
        }
        self.note("Entity details refreshed");
    }

    fn update_entity(&mut self, info: EntityInfo) {
        let Some(connection) = self.connections.first_mut() else {
            return;
        };
        match &info {
            EntityInfo::Queue(updated) => {
                if let Loadable::Loaded(queues) = &mut connection.tree.queues
                    && let Some(queue) = queues
                        .iter_mut()
                        .find(|queue| queue.properties.name == updated.properties.name)
                {
                    *queue = updated.clone();
                }
            }
            EntityInfo::Topic(updated) => {
                if let Loadable::Loaded(topics) = &mut connection.tree.topics
                    && let Some(topic) = topics
                        .iter_mut()
                        .find(|topic| topic.properties.name == updated.properties.name)
                {
                    *topic = updated.clone();
                }
            }
            EntityInfo::Subscription(updated) => {
                if let Some(Loadable::Loaded(subscriptions)) = connection
                    .tree
                    .subscriptions
                    .get_mut(&updated.properties.topic)
                    && let Some(subscription) = subscriptions
                        .iter_mut()
                        .find(|item| item.properties.name == updated.properties.name)
                {
                    *subscription = updated.clone();
                }
            }
            EntityInfo::Rule(updated) => {
                let key = (
                    updated.properties.topic.clone(),
                    updated.properties.subscription.clone(),
                );
                if let Some(Loadable::Loaded(rules)) = connection.tree.rules.get_mut(&key)
                    && let Some(rule) = rules
                        .iter_mut()
                        .find(|item| item.properties.name == updated.properties.name)
                {
                    *rule = updated.clone();
                }
            }
        }
        let scoped = ScopedEntity::new(DEMO_NAMESPACE, info.path());
        if let Some(state) = self.entities.get_mut(&scoped) {
            state.info = Loadable::Loaded(info);
        }
    }

    fn show_edit_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.edit_dialog.take() else {
            return;
        };
        match edit_dialog::show(ctx, &mut dialog, None) {
            Some(EditAction::Save) => {
                if let Some(description) = dialog.build() {
                    if let Some(mut info) = self.lookup_info(&description.path()) {
                        match (&mut info, description) {
                            (EntityInfo::Queue(info), EntityDescription::Queue(p)) => {
                                info.properties = p;
                            }
                            (EntityInfo::Topic(info), EntityDescription::Topic(p)) => {
                                info.properties = p;
                            }
                            (
                                EntityInfo::Subscription(info),
                                EntityDescription::Subscription(p),
                            ) => info.properties = p,
                            (EntityInfo::Rule(info), EntityDescription::Rule(p)) => {
                                info.properties = p;
                            }
                            _ => {
                                dialog.error =
                                    Some("Entity kind changed; refresh before editing.".into());
                                self.edit_dialog = Some(dialog);
                                return;
                            }
                        }
                        self.update_entity(info);
                        self.note("Entity properties updated in the simulation");
                    } else {
                        dialog.error =
                            Some("The entity is unavailable; refresh before editing.".into());
                        self.edit_dialog = Some(dialog);
                    }
                } else {
                    self.edit_dialog = Some(dialog);
                }
            }
            Some(EditAction::Close) => {}
            None => self.edit_dialog = Some(dialog),
        }
    }

    fn show_create_rule_dialog(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.create_rule_dialog.take() else {
            return;
        };
        match dialogs::show_create(ctx, &mut dialog) {
            Some(CreateAction::Close) => return,
            Some(CreateAction::Create) => {
                if let Some(EntityDescription::Rule(rule)) = dialog.build() {
                    match self.create_rule(rule) {
                        Ok(()) => {
                            self.note("Rule added to the simulation");
                            return;
                        }
                        Err(error) => dialog.error = Some(error.into()),
                    }
                }
            }
            None => {}
        }
        self.create_rule_dialog = Some(dialog);
    }

    fn create_rule(&mut self, rule: RuleProperties) -> Result<(), &'static str> {
        let key = (rule.topic.clone(), rule.subscription.clone());
        let Some(Loadable::Loaded(rules)) = self
            .connections
            .first_mut()
            .and_then(|connection| connection.tree.rules.get_mut(&key))
        else {
            return Err("The subscription's rules are unavailable.");
        };
        if rules
            .iter()
            .any(|existing| existing.properties.name.eq_ignore_ascii_case(&rule.name))
        {
            return Err("A rule with that name already exists.");
        }
        rules.push(RuleInfo {
            properties: rule,
            created_at: Some(OffsetDateTime::now_utc()),
        });
        Ok(())
    }

    fn message_view_mut(
        &mut self,
        message_source: &MessageSource,
    ) -> &mut sift_ui::state::MessagesView {
        let scoped = ScopedEntity::new(DEMO_NAMESPACE, message_source.entity.clone());
        self.entities
            .entry(scoped)
            .or_insert_with(|| EntityTabState::new(PEEK_BATCH))
            .view_mut(message_source.sub_queue)
    }

    fn lookup_info(&self, path: &EntityPath) -> Option<EntityInfo> {
        let tree = &self.connections.first()?.tree;
        match path {
            EntityPath::Queue(name) => match &tree.queues {
                Loadable::Loaded(queues) => queues
                    .iter()
                    .find(|queue| queue.properties.name == *name)
                    .cloned()
                    .map(EntityInfo::Queue),
                _ => None,
            },
            EntityPath::Topic(name) => match &tree.topics {
                Loadable::Loaded(topics) => topics
                    .iter()
                    .find(|topic| topic.properties.name == *name)
                    .cloned()
                    .map(EntityInfo::Topic),
                _ => None,
            },
            EntityPath::Subscription { topic, name } => match tree.subscriptions.get(topic) {
                Some(Loadable::Loaded(subscriptions)) => subscriptions
                    .iter()
                    .find(|subscription| subscription.properties.name == *name)
                    .cloned()
                    .map(EntityInfo::Subscription),
                _ => None,
            },
            EntityPath::Rule {
                topic,
                subscription,
                name,
            } => match tree.rules.get(&(topic.clone(), subscription.clone())) {
                Some(Loadable::Loaded(rules)) => rules
                    .iter()
                    .find(|rule| rule.properties.name == *name)
                    .cloned()
                    .map(EntityInfo::Rule),
                _ => None,
            },
        }
    }

    fn sync_counts(&mut self) {
        let Some(connection) = self.connections.first_mut() else {
            return;
        };
        if let Loadable::Loaded(queues) = &mut connection.tree.queues {
            for queue in queues {
                queue.runtime = runtime_for(
                    &self.messages,
                    &EntityPath::Queue(queue.properties.name.clone()),
                );
            }
        }
        for subscriptions in connection.tree.subscriptions.values_mut() {
            if let Loadable::Loaded(subscriptions) = subscriptions {
                for subscription in subscriptions {
                    subscription.runtime = runtime_for(
                        &self.messages,
                        &EntityPath::Subscription {
                            topic: subscription.properties.topic.clone(),
                            name: subscription.properties.name.clone(),
                        },
                    );
                }
            }
        }

        let open: Vec<ScopedEntity> = self.entities.keys().cloned().collect();
        for scoped in open {
            if let Some(info) = self.lookup_info(&scoped.path)
                && let Some(state) = self.entities.get_mut(&scoped)
            {
                state.info = Loadable::Loaded(info);
            }
        }
    }

    fn note(&mut self, text: impl Into<String>) {
        self.notice = Some((text.into(), self.frame_time + 4.0));
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.strong("sift");
            ui.label(egui::RichText::new("interactive demo").weak());
            ui.separator();
            ui.colored_label(
                theme::rgb(theme::current(ui.ctx()).palette().success),
                format!("{} in-memory", icon(Icon::Activity)),
            );
            if ui
                .button(icon(if self.tree_visible {
                    Icon::PanelLeftClose
                } else {
                    Icon::PanelLeftOpen
                }))
                .on_hover_text(if self.tree_visible {
                    "Hide namespace tree"
                } else {
                    "Show namespace tree"
                })
                .clicked()
            {
                self.tree_visible = !self.tree_visible;
            }
            if self.composer.is_parked() && ui.button("Reopen send draft").clicked() {
                self.composer.reopen();
            }
            if ui
                .button(format!("{} Appearance", icon(Icon::Settings)))
                .clicked()
            {
                self.appearance = Some(Appearance::new(self.ui_config.clone()));
            }
            if ui
                .add_enabled(
                    !self.has_blocking_modal(),
                    egui::Button::new(format!("{} Commands", icon(Icon::Search))),
                )
                .on_hover_text("Command palette · Ctrl+K / ⌘K")
                .clicked()
            {
                self.palette.open_from(ui.ctx());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button(format!("{} Reset", icon(Icon::RotateCcw)))
                    .clicked()
                {
                    let mut reset = Self::seeded();
                    std::mem::swap(&mut reset.ui_config, &mut self.ui_config);
                    std::mem::swap(&mut reset.theme_cache, &mut self.theme_cache);
                    *self = reset;
                    self.note("Simulation reset");
                }
                let (glyph, label) = if self.paused {
                    (Icon::Play, "Resume")
                } else {
                    (Icon::Pause, "Pause")
                };
                if ui.button(format!("{} {label}", icon(glyph))).clicked() {
                    self.paused = !self.paused;
                    self.last_emit_at = self.frame_time;
                }
            });
        });
    }

    fn status_bar(&self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            let state = if self.paused { "paused" } else { "running" };
            ui.label(format!("Simulation {state}"));
            ui.separator();
            ui.label(format!("{} generated", self.generated));
            if let Some((notice, _)) = &self.notice {
                ui.separator();
                ui.label(egui::RichText::new(notice).weak());
            }
        });
    }

    fn sync_theme(&mut self, ctx: &egui::Context) {
        if let Some(preview) = &self.appearance {
            preview.sync(ctx, &mut self.theme_cache, &[]);
        } else {
            self.theme_cache.sync(
                ctx,
                self.ui_config.theme,
                &self.ui_config.dark_theme,
                &self.ui_config.light_theme,
                &[],
                None,
            );
        }
    }

    fn show_appearance(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let Some(mut preview) = self.appearance.take() else {
            return;
        };
        let mut save = false;
        let mut cancel = false;
        let modal = egui::Modal::new(egui::Id::new("demo-appearance")).show(ctx, |ui| {
            ui.set_width((ctx.content_rect().width() - 48.0).clamp(280.0, 560.0));
            egui::ScrollArea::vertical()
                .max_height((ctx.content_rect().height() - 112.0).max(160.0))
                .show(ui, |ui| preview.show(ui, &[]));
            ui.separator();
            ui.horizontal(|ui| {
                save = ui.button("Save").clicked();
                cancel = ui.button("Cancel").clicked();
            });
        });
        if save {
            self.ui_config = preview.choices;
            if let Some(storage) = frame.storage_mut() {
                storage.set_string("sift-demo-mode", self.ui_config.theme.as_str().to_owned());
                storage.set_string("sift-demo-dark-preset", self.ui_config.dark_theme.clone());
                storage.set_string("sift-demo-light-preset", self.ui_config.light_theme.clone());
                storage.flush();
            }
        } else if !cancel && !modal.should_close() {
            self.appearance = Some(preview);
        }
    }
}

impl eframe::App for DemoApp {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.sync_theme(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.tick_simulation(ui.ctx());
        self.handle_palette_shortcut(ui.ctx());
        if !self.layout_initialized {
            self.tree_visible = ui.available_width() >= 720.0;
            self.layout_initialized = true;
        }
        let mut actions = Vec::new();

        egui::Panel::top("demo_top").show(ui, |ui| self.top_bar(ui));
        egui::Panel::bottom("demo_status").show(ui, |ui| self.status_bar(ui));
        if self.tree_visible {
            egui::Panel::left("demo_tree")
                .resizable(true)
                .default_size(255.0)
                .size_range(175.0..=430.0)
                .show(ui, |ui| {
                    tree_panel::show(ui, &self.connections, &mut self.filter, &mut actions);
                });
        }

        let config = AppConfig {
            ui: self.ui_config.clone(),
            ..AppConfig::default()
        };
        let active_theme = theme::current(ui.ctx());
        let mut viewer = TabViewerCtx {
            connections: &self.connections,
            palette: active_theme.palette(),
            dashboard: &mut self.dashboard,
            entities: &mut self.entities,
            config: &config,
            actions: &mut actions,
        };
        DockArea::new(&mut self.dock)
            .style(active_theme.dock_style.clone())
            .show_inside(ui, &mut viewer);

        for action in actions {
            self.run_action(action);
        }
        self.show_edit_dialog(ui.ctx());
        self.show_create_rule_dialog(ui.ctx());
        self.show_composer(ui.ctx());
        self.show_confirm(ui.ctx());
        self.show_replay_route(ui.ctx());
        if let Some(report) = self.replay_report.as_ref()
            && replay::show_report(ui.ctx(), report)
        {
            self.replay_report = None;
        }
        self.show_appearance(ui.ctx(), frame);
        self.show_palette(ui.ctx(), &config);
        self.sync_theme(ui.ctx());
    }
}

fn apply_replay_patch(message: &mut SiftMessage, patch: &ReplayPatch) {
    for (value, replacement) in [
        (&mut message.subject, &patch.subject),
        (&mut message.content_type, &patch.content_type),
        (&mut message.correlation_id, &patch.correlation_id),
    ] {
        if let Some(replacement) = replacement {
            *value = Some(replacement.clone());
        }
    }
    if let Some(ms) = patch.ttl_ms {
        message.time_to_live = Some(Duration::from_millis(u64::from(ms)));
    }
    message.application_properties.retain(|(key, _)| {
        !is_dead_letter_property(key)
            && !patch
                .application_properties
                .iter()
                .any(|(patched, _)| patched == key)
    });
    message
        .application_properties
        .extend(patch.application_properties.iter().cloned());
}

fn has_live_lock(message: &SiftMessage, now: OffsetDateTime) -> bool {
    message.lock_token.is_some() && message.locked_until.is_some_and(|until| until > now)
}

fn prepare_replay(message: &mut SiftMessage, sequence: i64) -> String {
    let id = Uuid::new_v4().to_string();
    message.sequence_number = sequence;
    message.message_id = Some(id.clone());
    message.dead_letter_reason = None;
    message.dead_letter_error_description = None;
    message.dead_letter_source = None;
    message.delivery_count = None;
    message.enqueued_sequence_number = None;
    message.scheduled_enqueue_time = None;
    message.state = MessageState::Active;
    clear_lock(message);
    id
}

fn delivery_notice(mut notice: String, warning: Option<String>) -> String {
    if let Some(warning) = warning {
        notice.push_str(" · ");
        notice.push_str(&warning);
    }
    notice
}

fn lock_message(message: &mut SiftMessage, now: OffsetDateTime) {
    message.lock_token = Some(format!("demo-lock-{}", Uuid::new_v4()));
    message.locked_until = Some(now + time::Duration::minutes(1));
}

fn clear_lock(message: &mut SiftMessage) {
    message.lock_token = None;
    message.locked_until = None;
}

fn queue(
    name: &str,
    active: i64,
    dead_letter: i64,
    scheduled: i64,
    requires_session: bool,
) -> QueueInfo {
    QueueInfo {
        properties: QueueProperties {
            name: name.to_owned(),
            requires_session,
            user_metadata: Some("Managed by the sift browser simulation".to_owned()),
            ..QueueProperties::default()
        },
        runtime: runtime(active, dead_letter, scheduled),
    }
}

fn topic(name: &str, subscription_count: i64) -> TopicInfo {
    TopicInfo {
        properties: TopicProperties {
            name: name.to_owned(),
            support_ordering: true,
            user_metadata: Some("Demo event stream".to_owned()),
            ..TopicProperties::default()
        },
        subscription_count,
        size_in_bytes: 184_320,
        scheduled_message_count: 1,
        created_at: Some(datetime!(2025-11-03 09:30 UTC)),
        updated_at: Some(datetime!(2026-07-24 16:00 UTC)),
        accessed_at: Some(datetime!(2026-07-24 16:04 UTC)),
    }
}

fn subscription(
    topic: &str,
    name: &str,
    active: i64,
    dead_letter: i64,
    requires_session: bool,
) -> SubscriptionInfo {
    SubscriptionInfo {
        properties: SubscriptionProperties {
            topic: topic.to_owned(),
            name: name.to_owned(),
            requires_session,
            user_metadata: Some("Demo subscription".to_owned()),
            ..SubscriptionProperties::default()
        },
        runtime: runtime(active, dead_letter, 0),
    }
}

fn rule(topic: &str, subscription: &str, name: &str, filter: RuleFilter) -> RuleInfo {
    RuleInfo {
        properties: RuleProperties {
            topic: topic.to_owned(),
            subscription: subscription.to_owned(),
            name: name.to_owned(),
            filter,
            action: None,
        },
        created_at: Some(datetime!(2025-11-03 09:35 UTC)),
    }
}

fn runtime(active: i64, dead_letter: i64, scheduled: i64) -> EntityRuntimeInfo {
    runtime_with_transfer(active, dead_letter, scheduled, 0)
}

fn runtime_with_transfer(
    active: i64,
    dead_letter: i64,
    scheduled: i64,
    transfer_dead_letter: i64,
) -> EntityRuntimeInfo {
    let count_details = MessageCountDetails {
        active,
        dead_letter,
        scheduled,
        transfer_dead_letter: Some(transfer_dead_letter),
        ..MessageCountDetails::default()
    };
    EntityRuntimeInfo {
        message_count: count_details.total(),
        size_in_bytes: count_details.total() * 1_536,
        count_details,
        created_at: Some(datetime!(2025-11-03 09:30 UTC)),
        updated_at: Some(datetime!(2026-07-24 16:00 UTC)),
        accessed_at: Some(datetime!(2026-07-24 16:04 UTC)),
    }
}

fn runtime_for(
    messages: &HashMap<MessageSource, Vec<SiftMessage>>,
    path: &EntityPath,
) -> EntityRuntimeInfo {
    let main = messages.get(&source(path.clone(), false));
    let dead_letters = messages.get(&source(path.clone(), true));
    let active = main.map_or(0, |items| {
        count_i64(
            items
                .iter()
                .filter(|message| message.state != MessageState::Scheduled)
                .count(),
        )
    });
    let scheduled = main.map_or(0, |items| {
        count_i64(
            items
                .iter()
                .filter(|message| message.state == MessageState::Scheduled)
                .count(),
        )
    });
    let dead_letter = dead_letters.map_or(0, |items| count_i64(items.len()));
    let transfer_dead_letter = messages
        .get(&MessageSource {
            entity: path.clone(),
            sub_queue: MessageSubQueue::TransferDeadLetter,
        })
        .map_or(0, |items| count_i64(items.len()));
    runtime_with_transfer(active, dead_letter, scheduled, transfer_dead_letter)
}

fn source(entity: EntityPath, dead_letter: bool) -> MessageSource {
    if dead_letter {
        MessageSource::dead_letter(entity)
    } else {
        MessageSource::main(entity)
    }
}

fn seed_source(
    messages: &mut HashMap<MessageSource, Vec<SiftMessage>>,
    path: EntityPath,
    count: usize,
    sequence_offset: i64,
) {
    let rows = (1_i64..)
        .take(count)
        .map(|index| sample_message(sequence_offset + index, path.name(), false))
        .collect();
    messages.insert(source(path, false), rows);
}

fn seed_dead_letters(
    messages: &mut HashMap<MessageSource, Vec<SiftMessage>>,
    path: EntityPath,
    count: usize,
    sequence_offset: i64,
) {
    let rows = (1_i64..)
        .take(count)
        .map(|index| sample_message(sequence_offset + index, path.name(), true))
        .collect();
    messages.insert(source(path, true), rows);
}

fn sample_message(sequence: i64, destination: &str, dead_letter: bool) -> SiftMessage {
    let event = match sequence.rem_euclid(4) {
        0 => "order.created",
        1 => "order.validated",
        2 => "order.allocated",
        _ => "order.completed",
    };
    let order = 1_000 + sequence.rem_euclid(97);
    let amount = 48 + sequence.rem_euclid(17) * 23;
    let body = format!(
        "{{\"eventType\":\"{event}\",\"orderId\":\"ORD-{order}\",\"destination\":\"{destination}\",\"total\":{amount},\"currency\":\"USD\"}}"
    );
    let enqueued =
        datetime!(2026-07-24 16:00 UTC) + time::Duration::seconds(sequence.rem_euclid(3_600));
    let scheduled = !dead_letter && sequence.rem_euclid(13) == 0;

    SiftMessage {
        sequence_number: sequence,
        message_id: Some(format!("msg-{sequence:06}")),
        subject: Some(event.to_owned()),
        content_type: Some("application/json".to_owned()),
        correlation_id: Some(format!("order-{order}")),
        session_id: (destination == "session-work").then(|| "order-1042".to_owned()),
        partition_key: (destination == "session-work").then(|| "order-1042".to_owned()),
        reply_to_session_id: Some(format!("order-{order}-reply")),
        reply_to: None,
        to: Some(destination.to_owned()),
        enqueued_time: Some(enqueued),
        expires_at: Some(enqueued + time::Duration::days(14)),
        scheduled_enqueue_time: scheduled.then(|| enqueued + time::Duration::minutes(15)),
        enqueued_sequence_number: dead_letter.then_some(sequence),
        time_to_live: Some(Duration::from_hours(336)),
        delivery_count: Some(if dead_letter { 10 } else { 0 }),
        state: if scheduled {
            MessageState::Scheduled
        } else {
            MessageState::Active
        },
        lock_token: None,
        locked_until: None,
        dead_letter_reason: dead_letter.then(|| "MaxDeliveryCountExceeded".to_owned()),
        dead_letter_error_description: dead_letter
            .then(|| "The simulated handler exhausted its retry policy.".to_owned()),
        dead_letter_source: dead_letter.then(|| destination.to_owned()),
        application_properties: vec![
            ("tenant".to_owned(), "northstar".into()),
            ("region".to_owned(), "westus2".into()),
            ("schemaVersion".to_owned(), PropertyValue::Int(3)),
        ],
        body: decode(body.into_bytes()),
    }
}

fn count_i64(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sift_core::message::OutboundMessage;

    #[test]
    fn typed_routes_apply_per_message_and_fail_closed_for_unsupported_rules() {
        let mut app = DemoApp::seeded();
        let topic = "order-events".to_owned();
        let analytics = EntityPath::Subscription {
            topic: topic.clone(),
            name: "analytics".into(),
        };
        let notifications = EntityPath::Subscription {
            topic: topic.clone(),
            name: "notifications".into(),
        };
        let analytics_source = source(analytics, false);
        let notifications_source = source(notifications, false);
        let before = (
            app.messages[&analytics_source].len(),
            app.messages[&notifications_source].len(),
        );
        app.create_rule(
            rule(
                &topic,
                "notifications",
                "unknown",
                RuleFilter::Sql {
                    expression: "newid() = newid()".into(),
                },
            )
            .properties,
        )
        .expect("create a rule");
        assert!(
            app.create_rule(
                rule(&topic, "notifications", "SCHEMA-V3", RuleFilter::True).properties
            )
            .is_err()
        );

        app.apply_submitted_messages(&SubmittedBatch {
            target: EntityPath::Topic(topic),
            messages: vec![
                OutboundMessage {
                    message_id: Some("only-analytics".into()),
                    application_properties: vec![("eventType".into(), "order.completed".into())],
                    ..Default::default()
                },
                OutboundMessage {
                    message_id: Some("only-notifications".into()),
                    application_properties: vec![("schemaVersion".into(), PropertyValue::Int(3))],
                    ..Default::default()
                },
                OutboundMessage {
                    message_id: Some("neither".into()),
                    application_properties: vec![("schemaVersion".into(), "3".into())],
                    ..Default::default()
                },
            ],
            schedule_minutes: None,
            imported: false,
        })
        .expect("route the topic batch");
        assert_eq!(app.messages[&analytics_source].len(), before.0 + 1);
        assert_eq!(app.messages[&notifications_source].len(), before.1 + 1);
        assert_eq!(
            app.messages[&analytics_source][before.0]
                .message_id
                .as_deref(),
            Some("only-analytics")
        );
        assert_eq!(
            app.messages[&notifications_source][before.1]
                .message_id
                .as_deref(),
            Some("only-notifications")
        );
        assert!(
            app.notice
                .as_ref()
                .is_some_and(|(notice, _)| notice.contains("Skipped notifications/unknown"))
        );
    }

    #[test]
    fn replayed_topic_publications_use_the_same_rules() {
        let destination = EntityPath::Topic("order-events".into());
        let subscription = |name: &str| EntityPath::Subscription {
            topic: "order-events".into(),
            name: name.into(),
        };
        let dlq = source(subscription("fulfillment"), true);
        let analytics = source(subscription("analytics"), false);
        let notifications = source(subscription("notifications"), false);
        for selected in [false, true] {
            let mut app = DemoApp::seeded();
            let before = (
                app.messages[&analytics].len(),
                app.messages[&notifications].len(),
            );
            if selected {
                let now = OffsetDateTime::now_utc();
                app.receive_at(&dlq, ReceiveMode::PeekLock, 1, now);
                let row = &app.messages[&dlq][0];
                let selection = ReplaySelection {
                    sequence_number: row.sequence_number,
                    lock_token: row.lock_token.clone().expect("peek lock"),
                };
                app.replay_selected(dlq.clone(), destination.clone(), vec![selection]);
            } else {
                app.run_action(AppAction::ResubmitAll {
                    ns: DEMO_NAMESPACE,
                    source: dlq.clone(),
                    target: destination.clone(),
                });
                assert!(app.confirm.as_ref().is_some_and(|confirmation| {
                    matches!(confirmation.action, PendingConfirm::ResubmitAll { .. })
                }));
                assert_eq!(app.messages[&dlq].len(), 1);
                app.resubmit_all(&dlq, &destination);
            }
            assert!(app.messages.get(&dlq).is_none_or(Vec::is_empty));
            assert_eq!(app.messages[&analytics].len(), before.0);
            assert_eq!(app.messages[&notifications].len(), before.1 + 1);
        }
    }

    #[test]
    fn routed_copy_filters_the_patched_message_and_keeps_its_original() {
        let mut app = DemoApp::seeded();
        let subscriptions = |name: &str, dead_letter| {
            source(
                EntityPath::Subscription {
                    topic: "order-events".into(),
                    name: name.into(),
                },
                dead_letter,
            )
        };
        let dlq = subscriptions("fulfillment", true);
        let fulfillment = subscriptions("fulfillment", false);
        let analytics = subscriptions("analytics", false);
        let notifications = subscriptions("notifications", false);
        let fulfillment_before = app.messages[&fulfillment].len();
        let before = (
            app.messages[&analytics].len(),
            app.messages[&notifications].len(),
        );
        app.receive_at(&dlq, ReceiveMode::PeekLock, 1, OffsetDateTime::now_utc());
        let original = app.messages[&dlq][0].clone();
        let selection = ReplaySelection {
            sequence_number: original.sequence_number,
            lock_token: original.lock_token.clone().expect("peek lock"),
        };
        let patch = ReplayPatch {
            application_properties: vec![("schemaVersion".into(), "3".into())],
            ..ReplayPatch::default()
        };

        app.replay_messages(
            dlq.clone(),
            EntityPath::Topic("order-events".into()),
            ReplayScope::Selected(vec![selection]),
            ReplayMode::Copy,
            Some(&patch),
        );

        assert_eq!(app.messages[&analytics].len(), before.0);
        assert_eq!(app.messages[&notifications].len(), before.1);
        assert_eq!(app.messages[&fulfillment].len(), fulfillment_before + 1);
        let expected_properties: Vec<_> = original
            .application_properties
            .iter()
            .filter(|(key, _)| key != "schemaVersion")
            .chain(&patch.application_properties)
            .cloned()
            .collect();
        assert_eq!(
            app.messages[&fulfillment][fulfillment_before].application_properties,
            expected_properties
        );
        let original_after = &app.messages[&dlq][0];
        assert_eq!(app.messages[&dlq].len(), 1);
        assert_eq!(original_after.lock_token, original.lock_token);
        assert_eq!(
            original_after.application_properties,
            original.application_properties
        );
    }

    #[test]
    fn exhausting_the_batch_budget_publishes_nothing() {
        let mut app = DemoApp::seeded();
        let topic = "order-events";
        let original_count = app.messages.values().map(Vec::len).sum::<usize>();
        let sequence = app.next_sequence;
        app.create_rule(
            rule(
                topic,
                "analytics",
                "large-like",
                RuleFilter::Sql {
                    expression: format!("Code LIKE '{}%'", "x".repeat(99)),
                },
            )
            .properties,
        )
        .expect("create valid SQL");
        let outbound = OutboundMessage {
            application_properties: vec![("Code".into(), "x".repeat(8000).into())],
            ..Default::default()
        };
        let result = app.apply_submitted_messages(&SubmittedBatch {
            target: EntityPath::Topic(topic.into()),
            messages: vec![outbound; 10],
            schedule_minutes: None,
            imported: false,
        });
        assert!(
            result
                .expect_err("batch limit")
                .contains("Nothing was sent")
        );
        assert_eq!(
            app.messages.values().map(Vec::len).sum::<usize>(),
            original_count
        );
        assert_eq!(app.next_sequence, sequence);
    }

    #[test]
    fn demo_starts_on_dashboard_with_orders_available() {
        let app = DemoApp::seeded();
        let (_, leaf) = app.dock.iter_leaves().next().expect("startup dock");
        assert_eq!(leaf.tabs.get(leaf.active.0), Some(&TabId::Dashboard));
        let orders = ScopedEntity::new(DEMO_NAMESPACE, EntityPath::Queue("orders".into()));
        assert!(app.dock.find_tab(&TabId::Entity(orders)).is_some());
    }

    #[test]
    fn session_state_reacquisition_uses_its_own_source_and_lease() {
        let mut app = DemoApp::seeded();
        let source = source(EntityPath::Queue("session-work".into()), false);
        let scoped = ScopedEntity::new(DEMO_NAMESPACE, source.entity.clone());
        app.browse_session(source.clone(), None, 10);
        let tab = app.entities.get_mut(&scoped).expect("session tab");
        tab.page = EntityPage::Sessions;
        let first = tab.sessions.snapshot.as_ref().expect("first lease");
        let stale = SessionStateTarget {
            ns: DEMO_NAMESPACE,
            source: source.clone(),
            session_id: first.session_id.clone(),
            lease_id: first.lease_id,
        };
        let binary = SessionState::Present([0, 255].as_slice().into());
        let key = (source.clone(), stale.session_id.clone());
        app.session_states.insert(key.clone(), binary.clone());
        app.browse_session(source.clone(), None, 10);
        let tab = app.entities.get_mut(&scoped).expect("session tab");
        let held = tab.sessions.snapshot.as_mut().expect("new lease");
        assert_eq!(held.state, binary);
        let current = SessionStateTarget {
            lease_id: held.lease_id,
            ..stale.clone()
        };
        assert_ne!(current.lease_id, stale.lease_id);
        held.state = SessionState::Unavailable;

        let wrong_namespace = SessionStateTarget {
            ns: Uuid::new_v4(),
            ..current.clone()
        };
        let wrong_source = SessionStateTarget {
            source: MessageSource {
                sub_queue: MessageSubQueue::TransferDeadLetter,
                ..source.clone()
            },
            ..current.clone()
        };
        for invalid in [&stale, &wrong_namespace, &wrong_source] {
            app.session_state(invalid, None);
            assert_eq!(
                app.entities[&scoped]
                    .sessions
                    .snapshot
                    .as_ref()
                    .expect("held")
                    .state,
                SessionState::Unavailable
            );
        }
        app.session_state(&current, None);
        assert_eq!(
            app.entities[&scoped]
                .sessions
                .snapshot
                .as_ref()
                .expect("held")
                .state,
            binary
        );
        app.browse_session(source.clone(), Some("another-session".into()), 10);
        assert_eq!(
            app.entities[&scoped]
                .sessions
                .snapshot
                .as_ref()
                .expect("held")
                .state,
            SessionState::Missing
        );
        let empty = SessionState::Present([].as_slice().into());
        app.session_states.insert(key, empty.clone());
        app.browse_session(source, None, 10);
        assert_eq!(
            app.entities[&scoped]
                .sessions
                .snapshot
                .as_ref()
                .expect("held")
                .state,
            empty
        );
    }

    #[test]
    fn receives_skip_a_held_delivery_without_extending_its_lock() {
        let mut app = DemoApp::seeded();
        let orders = source(EntityPath::Queue("orders".to_owned()), false);
        let first = datetime!(2026-12-03 15:42 UTC);

        app.receive_at(&orders, ReceiveMode::PeekLock, 1, first);
        let held = app.message_view_mut(&orders).rows[0].clone();
        assert_eq!(held.sequence_number, 1);

        let second = first + time::Duration::seconds(3);
        app.receive_at(&orders, ReceiveMode::PeekLock, 1, second);
        assert_eq!(app.message_view_mut(&orders).rows[0].sequence_number, 2);

        app.receive_at(&orders, ReceiveMode::ReceiveAndDelete, 1, second);
        assert_eq!(app.message_view_mut(&orders).rows[0].sequence_number, 3);
        let stored = &app.messages[&orders];
        assert!(!stored.iter().any(|row| row.sequence_number == 3));
        assert_eq!(stored[0].lock_token, held.lock_token);
        assert_eq!(stored[0].locked_until, held.locked_until);
        assert_eq!(stored[0].delivery_count, held.delivery_count);

        let expiry = held.locked_until.expect("lock deadline");
        app.receive_at(&orders, ReceiveMode::ReceiveAndDelete, 1, expiry);
        let deleted = &app.message_view_mut(&orders).rows[0];
        assert_eq!(deleted.sequence_number, 1);
        assert!(deleted.lock_token.is_none() && deleted.locked_until.is_none());
    }

    #[test]
    fn settlement_is_source_scoped_and_redelivery_gets_a_new_lock() {
        let mut app = DemoApp::seeded();
        let orders = source(EntityPath::Queue("orders".to_owned()), false);
        let payments = source(EntityPath::Queue("payment-capture".to_owned()), false);
        // Sequence numbers can overlap across sources.
        app.messages.insert(
            payments.clone(),
            vec![sample_message(1, "payment-capture", false)],
        );
        let first = datetime!(2026-12-03 15:42 UTC);
        app.receive_at(&orders, ReceiveMode::PeekLock, 1, first);
        let original = app.message_view_mut(&orders).rows[0].clone();
        let token = original.lock_token.as_deref().expect("orders lock");
        let expiry = original.locked_until.expect("lock deadline");

        app.receive_at(&payments, ReceiveMode::PeekLock, 1, first);
        let payment_token = app.message_view_mut(&payments).rows[0].lock_token.clone();
        app.settle_at(&payments, token, Disposition::Complete, first);
        assert_eq!(app.messages[&payments][0].lock_token, payment_token);

        app.settle_at(&orders, token, Disposition::Complete, expiry);
        app.receive_at(&orders, ReceiveMode::PeekLock, 1, expiry);
        let received = app.message_view_mut(&orders).rows[0].clone();
        let new_token = received.lock_token.as_deref().expect("redelivery lock");
        assert_eq!(received.sequence_number, 1);
        assert_ne!(new_token, token);
        assert_eq!(received.delivery_count, Some(2));
        app.settle_at(&orders, token, Disposition::Complete, expiry);
        assert_eq!(app.messages[&orders][0].lock_token, received.lock_token);

        app.settle_at(&orders, new_token, Disposition::Abandon, expiry);
        assert!(app.messages[&orders][0].lock_token.is_none());
        app.receive_at(&orders, ReceiveMode::ReceiveAndDelete, 1, expiry);
        let deleted = &app.message_view_mut(&orders).rows[0];
        assert_eq!(deleted.sequence_number, 1);
        assert!(deleted.lock_token.is_none() && deleted.locked_until.is_none());
        assert!(
            !app.messages[&orders]
                .iter()
                .any(|row| row.sequence_number == 1)
        );
    }

    #[test]
    fn producer_updates_store_and_open_message_view() {
        let mut app = DemoApp::seeded();
        let orders = source(EntityPath::Queue("orders".to_owned()), false);
        let stored_before = app.messages.get(&orders).map_or(0, Vec::len);
        let visible_before = app.message_view_mut(&orders).rows.len();

        app.emit_message();

        assert_eq!(app.generated, 1);
        assert_eq!(
            app.messages.get(&orders).map_or(0, Vec::len),
            stored_before + 1
        );
        assert_eq!(app.message_view_mut(&orders).rows.len(), visible_before + 1);
    }

    #[test]
    fn completing_a_simulated_lock_removes_the_message() {
        let mut app = DemoApp::seeded();
        let orders = source(EntityPath::Queue("orders".to_owned()), false);
        let stored_before = app.messages.get(&orders).map_or(0, Vec::len);

        app.receive(&orders, ReceiveMode::PeekLock, 1);
        let token = app
            .message_view_mut(&orders)
            .rows
            .first()
            .and_then(|message| message.lock_token.clone())
            .expect("peek-lock receive should assign a token");
        app.settle(&orders, &token, Disposition::Complete);

        assert_eq!(
            app.messages.get(&orders).map_or(0, Vec::len),
            stored_before - 1
        );
        assert!(app.message_view_mut(&orders).rows.is_empty());
    }

    #[test]
    fn normal_receives_leave_scheduled_and_deferred_messages_in_the_queue() {
        let mut app = DemoApp::seeded();
        let payments = source(EntityPath::Queue("payment-capture".to_owned()), false);

        app.receive(&payments, ReceiveMode::PeekLock, 1);
        let token = app.message_view_mut(&payments).rows[0]
            .lock_token
            .clone()
            .expect("peek-lock receive should assign a token");
        app.settle(&payments, &token, Disposition::Defer);

        app.receive(&payments, ReceiveMode::PeekLock, 20);
        let rows = &app.message_view_mut(&payments).rows;
        assert_eq!(
            rows.iter()
                .map(|message| message.sequence_number)
                .collect::<Vec<_>>(),
            [102, 103, 105, 106],
        );
        let tokens: Vec<_> = rows
            .iter()
            .map(|row| row.lock_token.clone().expect("active message was locked"))
            .collect();
        app.settle(&payments, &tokens[0], Disposition::Complete);
        for token in &tokens[1..] {
            app.settle(&payments, token, Disposition::Abandon);
        }

        app.receive(&payments, ReceiveMode::ReceiveAndDelete, 20);
        assert_eq!(
            app.message_view_mut(&payments)
                .rows
                .iter()
                .map(|message| message.sequence_number)
                .collect::<Vec<_>>(),
            [103, 105, 106],
        );

        app.peek(&payments, None, 20, false);
        assert_eq!(
            app.message_view_mut(&payments)
                .rows
                .iter()
                .map(|message| (message.sequence_number, message.state))
                .collect::<Vec<_>>(),
            [
                (101, MessageState::Deferred),
                (104, MessageState::Scheduled)
            ],
        );
        app.receive_deferred(&payments, &[101], None);
        let [deferred] = app.message_view_mut(&payments).rows.as_slice() else {
            panic!("expected the deferred delivery by sequence number");
        };
        assert_eq!(deferred.sequence_number, 101);
        assert!(deferred.lock_token.is_some());
    }

    #[test]
    fn peek_pages_a_deferred_message_in_sequence_order() {
        let mut app = DemoApp::seeded();
        let orders = MessageSource::main(EntityPath::Queue("orders".into()));
        app.receive(&orders, ReceiveMode::PeekLock, 1);
        let token = app.message_view_mut(&orders).rows[0]
            .lock_token
            .clone()
            .expect("peek-lock receive");
        app.settle(&orders, &token, Disposition::Defer);

        app.peek(&orders, Some(1), 1, false);
        let view = app.message_view_mut(&orders);
        assert_eq!(view.rows[0].sequence_number, 1);
        assert_eq!(view.rows[0].state, MessageState::Deferred);
        assert!(view.notice.is_none());
        let next = view.next_seq();
        app.peek(&orders, next, 1, true);
        assert_eq!(app.message_view_mut(&orders).rows[1].sequence_number, 2);
    }
}
