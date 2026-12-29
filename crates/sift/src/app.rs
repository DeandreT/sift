//! The eframe application: owns all UI state, drains backend events at the
//! top of each frame, and renders the panel layout. Multiple namespace
//! connections can be live at once; every entity, tab and running op is
//! qualified by the namespace it belongs to.

use std::collections::HashMap;
use std::sync::Arc;

use egui_dock::{DockArea, DockState};
use egui_toast::{Toast, ToastKind, ToastOptions, Toasts};
use sift_backend::{
    BackendHandle, Command, EntityDescription, EntityInfo, EntityPath, Event, LockAction,
    MessageSource, MutationOp, NamespaceId, OpId, ReceiveMode, ReplayReport, RequestId,
    SessionStateChange, SessionStateTarget,
};
use sift_core::config::{
    AppConfig, AuthMethod, ConfigError, NamespaceProfile, ProfileEnvironment, ThemePreference,
    TriageViewEdit, TriageViewError,
};
use sift_core::secrets::{SecretKind, SecretRef, SecretStore, SecretString};

use crate::diagnostics::{self, ErrorCategory};
use crate::icons::{Icon, icon};
use crate::logging::LogBuffer;
use crate::message_files;
use crate::state::{
    AppAction, AutoRefresh, Connection, DashboardState, EntityPage, EntityTabState, EntityTree,
    Loadable, MessageFetch, PendingConnect, RunningOp, ScopedEntity, TreeFilter,
};
use crate::ui::command_palette::{
    self, COMMAND_PALETTE_SHORTCUT, CommandPaletteState, OpenTabTarget, PaletteCommand,
    PaletteContext, PaletteSurface,
};
use crate::ui::connect_dialog::{Authentication, ConnectDialog, DialogAction};
use crate::ui::dialogs::{
    ConfirmAction, ConfirmDialog, CreateAction, CreateDialog, PendingConfirm,
};
use crate::ui::edit_dialog;
use crate::ui::edit_dialog::{EditAction, EditDialog};
use crate::ui::profile_status::{CredentialObservations, CredentialReadiness};
use crate::ui::send_dialog::{SendAction, SendDialog};
use crate::ui::settings_dialog::{
    self, SETTINGS_SHORTCUT, SettingsAction, SettingsDialog, theme_icon,
};
use crate::ui::tabs::{self, TabId, TabViewerCtx};
use crate::ui::theme::{self, ThemeCache};
use crate::ui::{connect_dialog, dialogs, freshness, log_panel, replay, send_dialog, tree_panel};
use sift_core::theme::{
    load_custom_theme_file, resolve_theme_for_mode, save_theme_export_file, upsert_custom_theme,
};

mod advanced_bulk;
mod archive;
mod batch_messages;
mod investigation;
mod lock_actions;
mod namespace_import;
mod profile_connection;
mod routed_replay;
mod saved;
mod search;
#[cfg(test)]
mod ui_tests;
use profile_connection::prepare_connection_profile;

/// The app's command port. UI tests replace the broker at this boundary,
/// leaving the real widgets, action routing, and event handling in place.
enum CommandPort {
    Live(BackendHandle),
    #[cfg(test)]
    Fixture(ui_tests::CommandFixture),
}

impl CommandPort {
    fn send(&self, command: Command) {
        match self {
            Self::Live(handle) => handle.send(command),
            #[cfg(test)]
            Self::Fixture(fixture) => fixture.send(command),
        }
    }

    fn try_send(&self, command: Command) -> bool {
        match self {
            Self::Live(handle) => handle.try_send(command),
            #[cfg(test)]
            Self::Fixture(fixture) => {
                fixture.send(command);
                true
            }
        }
    }

    fn next_request(&self) -> RequestId {
        match self {
            Self::Live(handle) => handle.next_request(),
            #[cfg(test)]
            Self::Fixture(fixture) => RequestId(fixture.next_id()),
        }
    }

    fn next_op(&self) -> OpId {
        match self {
            Self::Live(handle) => handle.next_op(),
            #[cfg(test)]
            Self::Fixture(fixture) => OpId(fixture.next_id()),
        }
    }
}

#[allow(missing_debug_implementations)]
pub struct SiftApp {
    backend: CommandPort,
    evt_rx: crossbeam_channel::Receiver<Event>,
    config: AppConfig,
    secrets: Box<dyn SecretStore>,
    credentials: CredentialObservations,
    /// Every live namespace connection (connected or still connecting).
    connections: Vec<Connection>,
    /// In-flight connect attempts, for stale-response filtering.
    pending_connect: Vec<PendingConnect>,
    /// One tree filter shared across all connections.
    filter: TreeFilter,
    open_entities: HashMap<ScopedEntity, EntityTabState>,
    /// Entities detached into their own OS windows (rendered as viewports).
    popped_out: Vec<ScopedEntity>,
    dashboard: DashboardState,
    dock: DockState<TabId>,
    dashboard_landing_pending: bool,
    command_palette: CommandPaletteState,
    log: LogBuffer,
    log_panel: log_panel::LogPanel,
    log_visible: bool,
    connect_dialog: Option<ConnectDialog>,
    confirm: Option<ConfirmDialog>,
    create_dialog: Option<CreateDialog>,
    edit_dialog: Option<EditDialog>,
    pending_entity_updates: HashMap<ScopedEntity, PendingEntityUpdate>,
    pending_session_writes: HashMap<RequestId, (SessionStateTarget, String)>,
    session_endpoints: HashMap<NamespaceId, String>,
    pending_overwrite_imports: HashMap<NamespaceId, RequestId>,
    namespace_import: Option<namespace_import::ImportDialog>,
    send_dialog: Option<SendDialog>,
    parked_send_draft: Option<SendDialog>,
    pending_send: Option<RequestId>,
    bulk: Option<advanced_bulk::Dialog>,
    archive: Option<archive::Dialog>,
    investigation: Option<investigation::Dialog>,
    search: Option<search::Dialog>,
    saved: Option<saved::Review>,
    batch_messages: batch_messages::BatchMessages,
    pending_replay: Option<PendingReplay>,
    route_dialog: Option<replay::route::RouteDialog>,
    replay_report: Option<replay::ReplayDialog>,
    running_ops: Vec<RunningOp>,
    bulk_targets: HashMap<OpId, ScopedEntity>,
    settings_dialog: Option<SettingsDialog>,
    theme_cache: ThemeCache,
    about_open: bool,
    toasts: Toasts,
}

#[derive(Clone, Copy)]
enum EntityUpdate {
    OverviewStatus,
    EditorStatus,
    EditorProperties,
}

struct PendingEntityUpdate {
    req: RequestId,
    connection_changed: bool,
}

struct PendingReplay {
    op: OpId,
    scoped: ScopedEntity,
    namespace: String,
    destination_namespace: Option<String>,
    route: [sift_backend::RouteConnection; 2],
}

impl SiftApp {
    pub fn new(cc: &eframe::CreationContext<'_>, log: LogBuffer) -> Self {
        crate::icons::install(&cc.egui_ctx);

        let config = AppConfig::load().unwrap_or_else(|e| {
            log.record_error(ErrorCategory::Configuration, None);
            tracing::error!("failed to load config: {e}; starting with defaults");
            AppConfig::default()
        });
        let secrets = sift_core::secrets::open_default_store();
        tracing::info!("secret store: {}", secrets.backend_name());

        let ctx = cc.egui_ctx.clone();
        let (backend, evt_rx) =
            sift_backend::spawn_with_retry(Arc::new(move || ctx.request_repaint()), config.retry);

        let mut app = Self::with_backend(CommandPort::Live(backend), evt_rx, config, secrets, log);
        app.sync_theme(&cc.egui_ctx);
        app.auto_connect_startup();
        app
    }

    fn with_backend(
        backend: CommandPort,
        evt_rx: crossbeam_channel::Receiver<Event>,
        config: AppConfig,
        secrets: Box<dyn SecretStore>,
        log: LogBuffer,
    ) -> Self {
        Self {
            backend,
            evt_rx,
            config,
            secrets,
            credentials: CredentialObservations::default(),
            connections: Vec::new(),
            pending_connect: Vec::new(),
            filter: TreeFilter::default(),
            open_entities: HashMap::new(),
            popped_out: Vec::new(),
            dashboard: DashboardState::default(),
            dock: DockState::new(vec![TabId::Welcome]),
            dashboard_landing_pending: true,
            command_palette: CommandPaletteState::default(),
            log,
            log_panel: log_panel::LogPanel::default(),
            log_visible: true,
            connect_dialog: None,
            confirm: None,
            create_dialog: None,
            edit_dialog: None,
            pending_entity_updates: HashMap::new(),
            pending_session_writes: HashMap::new(),
            session_endpoints: HashMap::new(),
            pending_overwrite_imports: HashMap::new(),
            namespace_import: None,
            send_dialog: None,
            parked_send_draft: None,
            pending_send: None,
            bulk: None,
            archive: None,
            investigation: None,
            search: None,
            saved: None,
            batch_messages: batch_messages::BatchMessages::default(),
            pending_replay: None,
            route_dialog: None,
            replay_report: None,
            running_ops: Vec::new(),
            bulk_targets: HashMap::new(),
            settings_dialog: None,
            theme_cache: ThemeCache::default(),
            about_open: false,
            toasts: theme::configure_toasts(
                Toasts::new()
                    .anchor(egui::Align2::RIGHT_BOTTOM, (-12.0, -12.0))
                    .direction(egui::Direction::BottomUp),
            ),
        }
    }

    /// Open every profile flagged for auto-connect at launch.
    fn auto_connect_startup(&mut self) {
        let profiles: Vec<NamespaceProfile> = self
            .config
            .profiles
            .iter()
            .filter(|p| p.auto_connect)
            .cloned()
            .collect();
        for profile in profiles {
            if profile.auth.secret_kind().is_none() {
                self.start_connect(profile, SecretString::default());
                continue;
            }
            let result = profile
                .secret_ref()
                .map_or(Ok(None), |reference| self.secrets.get(&reference));
            self.credentials
                .record_read(&profile, &result, &self.secrets.status());
            match result {
                Ok(Some(secret)) => self.start_connect(profile, secret),
                Ok(None) => {
                    tracing::warn!("auto-connect '{}' skipped: no stored secret", profile.name);
                }
                Err(e) => tracing::warn!("auto-connect '{}' skipped: {e}", profile.name),
            }
        }
    }

    // ---- connection lookup helpers --------------------------------------

    fn connection(&self, ns: NamespaceId) -> Option<&Connection> {
        self.connections.iter().find(|c| c.profile_id == ns)
    }

    fn connection_mut(&mut self, ns: NamespaceId) -> Option<&mut Connection> {
        self.connections.iter_mut().find(|c| c.profile_id == ns)
    }

    fn tree_mut(&mut self, ns: NamespaceId) -> Option<&mut EntityTree> {
        self.connection_mut(ns)
            .filter(|c| c.can_manage())
            .map(|c| &mut c.tree)
    }

    fn observed_tree_mut(
        &mut self,
        ns: NamespaceId,
    ) -> Option<(
        &mut EntityTree,
        &mut crate::dashboard_counts::NamespaceSamples,
    )> {
        let connection = self
            .connections
            .iter_mut()
            .find(|c| c.profile_id == ns && c.can_manage())?;
        Some((
            &mut connection.tree,
            self.dashboard.count_samples.entry(ns).or_default(),
        ))
    }

    fn is_connected(&self, ns: NamespaceId) -> bool {
        self.connection(ns).is_some_and(Connection::is_connected)
    }

    fn can_manage(&self, ns: NamespaceId) -> bool {
        self.connection(ns).is_some_and(Connection::can_manage)
    }

    fn environment(&self, ns: NamespaceId) -> Option<ProfileEnvironment> {
        self.connection(ns).and_then(|conn| conn.environment)
    }

    fn install_connection(
        &mut self,
        pending: PendingConnect,
        info: sift_mgmt::NamespaceInfo,
        scope: Option<EntityPath>,
        scoped_session_required: bool,
    ) {
        let ns = pending.profile_id;
        self.invalidate_replay_route(ns);
        if let Some(dialog) = &mut self.edit_dialog
            && dialog.ns == ns
            && dialog.saved_rule().is_some()
        {
            dialog.invalidate_rule_target();
        }
        let connection = Connection {
            profile_id: ns,
            name: pending.name,
            environment: pending.environment,
            generation: pending.req,
            info: Some(info),
            scope,
            scoped_session_required,
            tree: EntityTree::default(),
        };
        if let Some(existing) = self.connection_mut(ns) {
            *existing = connection;
        } else {
            self.connections.push(connection);
            self.apply_connection_order();
        }
    }

    fn apply_connection_order(&mut self) {
        let mut order = self.config.connection_order.clone();
        // A profile can be deleted while its live connection remains open. Keep
        // those rows in place without putting a deleted ID back into config.
        for connection in self
            .connections
            .iter()
            .filter(|c| self.config.profile(c.profile_id).is_some())
        {
            if !order.contains(&connection.profile_id) {
                order.push(connection.profile_id);
            }
        }
        order.retain(|id| self.connection(*id).is_some());
        for (index, conn) in self.connections.iter().enumerate() {
            if self.config.profile(conn.profile_id).is_none() {
                order.insert(index, conn.profile_id);
            }
        }
        self.order_live_connections(&order);
    }

    fn order_live_connections(&mut self, order: &[NamespaceId]) {
        self.connections.sort_by_cached_key(|conn| {
            order
                .iter()
                .position(|id| *id == conn.profile_id)
                .unwrap_or(usize::MAX)
        });
    }

    fn save_connection_order(&mut self, order: &[NamespaceId]) {
        let result = self.update_config::<_, ConfigError>(|config, _| {
            // Only replace connected slots. Disconnected profiles retain their positions.
            let mut visible = order
                .iter()
                .copied()
                .filter(|id| config.profile(*id).is_some());
            let mut merged = Vec::new();
            for id in &config.connection_order {
                if order.contains(id) {
                    merged.extend(visible.next());
                } else {
                    merged.push(*id);
                }
            }
            merged.extend(visible);
            config.connection_order = merged;
            Ok(())
        });
        match result {
            Ok(()) => self.order_live_connections(order),
            Err(error) => self.report_config_error(&error),
        }
    }

    // ---- backend events -------------------------------------------------

    fn drain_events(&mut self, now: f64) {
        loop {
            match self.evt_rx.try_recv() {
                Ok(event) => self.apply_event(event, now),
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    let message = "The backend stopped before counts were refreshed.";
                    for tab in self.open_entities.values_mut() {
                        tab.freshness.disable_auto_refresh();
                        if tab.pending_info.take().is_some() {
                            tab.freshness.record_error(message.into(), now);
                            if !matches!(tab.info, Loadable::Loaded(_)) {
                                tab.info = Loadable::Failed(message.into());
                            }
                        }
                    }
                    if self.pending_send.take().is_some() {
                        let message = "The backend stopped. Delivery was not confirmed; check the destination before retrying.";
                        if let Some(dialog) = &mut self.send_dialog {
                            dialog.error = Some(message.into());
                        }
                        self.toast(ToastKind::Error, message);
                    }
                    self.batch_backend_stopped();
                    if let Some(pending) = self.pending_replay.take() {
                        if let Some(tab) = self.open_entities.get_mut(&pending.scoped) {
                            tab.dead_letter.replay_pending = false;
                        }
                        self.toast(
                            ToastKind::Error,
                            "The backend stopped during replay. Check the destination and dead-letter queue before retrying.",
                        );
                    }
                    self.finish_locks_after_backend_exit();
                    break;
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)] // one arm per event variant
    fn apply_event(&mut self, event: Event, now: f64) {
        if let Some((category, error)) = diagnostics::backend_failure(&event) {
            // Include the user-facing error in local details. BackendError::detail
            // can contain raw service responses and stays out of the new row.
            self.log.record_error(category, Some(&error.message));
        }
        match event {
            Event::Connected { req, ns, result } => {
                let Some(idx) = self.pending_connect.iter().position(|p| p.req == req) else {
                    tracing::debug!("ignoring stale connect response");
                    return;
                };
                let pending = self.pending_connect.remove(idx);
                match result {
                    Ok(info) => {
                        self.toast(ToastKind::Success, format!("Connected to {}", info.name));
                        self.install_connection(pending, info, None, false);
                        self.refresh_open_entities(ns);
                    }
                    Err(e) => {
                        if let Some(detail) = &e.detail {
                            tracing::debug!("connect failure detail: {detail}");
                        }
                        if let Some(profile) = self.config.profile(ns)
                            && !matches!(profile.auth, AuthMethod::ConnectionString)
                            && self.connect_dialog.is_none()
                        {
                            let mut dialog = ConnectDialog::from_profile(profile);
                            dialog.error = Some(e.message.clone());
                            self.connect_dialog = Some(dialog);
                        }
                        self.toast(ToastKind::Error, e.message);
                        // Drop the connecting placeholder; keep any other connection.
                        self.connections
                            .retain(|c| c.profile_id != ns || c.is_connected());
                    }
                }
            }
            Event::ConnectedEntity {
                req,
                ns,
                host,
                entity,
                session_id,
                requires_session,
            } => {
                let Some(index) = self
                    .pending_connect
                    .iter()
                    .position(|p| p.req == req && p.profile_id == ns)
                else {
                    return;
                };
                let pending = self.pending_connect.remove(index);
                self.remove_connection(ns);
                self.install_connection(
                    pending,
                    sift_mgmt::NamespaceInfo {
                        namespace_host: sift_backend::archive::namespace_host(&host),
                        name: host,
                        ..Default::default()
                    },
                    Some(entity.clone()),
                    requires_session,
                );
                let scoped = ScopedEntity::new(ns, entity);
                if !matches!(scoped.path, EntityPath::Topic(_)) {
                    let tab = self.tab_state(&scoped);
                    if let Some(session_id) = session_id {
                        tab.sessions.session_id_input = session_id;
                        tab.page = EntityPage::Sessions;
                    } else {
                        tab.page = EntityPage::Messages;
                    }
                }
                self.open_entity_tab(&scoped);
                self.toast(ToastKind::Success, "Connected to the scoped entity.");
            }
            Event::Disconnected { ns } => self.remove_connection(ns),
            Event::Queues { req, ns, result } => {
                if !self
                    .dashboard
                    .count_samples
                    .get(&ns)
                    .is_some_and(|s| s.queues.is_pending(req))
                {
                    return;
                }
                let loadable = load_result(result, &mut self.toasts);
                if let Some((tree, samples)) = self.observed_tree_mut(ns) {
                    samples.queues.finish(
                        &mut tree.queues,
                        loadable,
                        time::OffsetDateTime::now_utc(),
                    );
                }
            }
            Event::Topics { req, ns, result } => {
                if !self
                    .dashboard
                    .count_samples
                    .get(&ns)
                    .is_some_and(|s| s.topics.is_pending(req))
                {
                    return;
                }
                let loadable = load_result(result, &mut self.toasts);
                if let Some((tree, samples)) = self.observed_tree_mut(ns) {
                    samples.topics.finish(
                        &mut tree.topics,
                        loadable,
                        time::OffsetDateTime::now_utc(),
                    );
                }
                // A dashboard refresh needs every subscription's counts, so
                // fan out subscription loads once this namespace's topics land.
                if self.dashboard.wants_subscriptions.remove(&ns) {
                    let names = match self.connection(ns).map(|c| &c.tree.topics) {
                        Some(Loadable::Loaded(topics)) => Some(
                            topics
                                .iter()
                                .map(|t| t.properties.name.clone())
                                .collect::<Vec<_>>(),
                        ),
                        _ => None,
                    };
                    if let Some(names) = names {
                        for topic in names {
                            self.run_action(AppAction::LoadSubscriptions { ns, topic });
                        }
                    }
                }
            }
            Event::Subscriptions {
                req,
                ns,
                topic,
                result,
            } => {
                if !self
                    .dashboard
                    .count_samples
                    .get(&ns)
                    .and_then(|s| s.subscriptions.get(&topic))
                    .is_some_and(|s| s.is_pending(req))
                {
                    return;
                }
                let loadable = load_result(result, &mut self.toasts);
                if let Some((tree, samples)) = self.observed_tree_mut(ns) {
                    samples
                        .subscriptions
                        .entry(topic.clone())
                        .or_default()
                        .finish(
                            tree.subscriptions.entry(topic).or_default(),
                            loadable,
                            time::OffsetDateTime::now_utc(),
                        );
                }
            }
            Event::Rules {
                ns,
                topic,
                subscription,
                result,
                ..
            } => {
                let loadable = load_result(result, &mut self.toasts);
                if let Some(tree) = self.tree_mut(ns) {
                    tree.rules.insert((topic, subscription), loadable);
                }
            }
            Event::Entity {
                req,
                ns,
                path,
                result,
            } => {
                if let Some(dialog) = &mut self.edit_dialog
                    && dialog.ns == ns
                    && dialog.description.path() == path
                {
                    dialog.complete_rule_refresh(req, &result);
                }
                let Some(tab) = self.open_entities.get_mut(&ScopedEntity::new(ns, path)) else {
                    return;
                };
                if tab.pending_info.take_if(|latest| *latest == req).is_none() {
                    return;
                }
                match result {
                    Ok(info) => {
                        let sample = freshness::CountSample::from_entity_info(&info);
                        tab.freshness.record_success(sample, now);
                        sync_tree_entity_info(&mut self.connections, ns, &info);
                        tab.info = Loadable::Loaded(info);
                    }
                    Err(e) => {
                        tab.freshness.record_error(e.message.clone(), now);
                        if !matches!(tab.info, Loadable::Loaded(_)) {
                            tab.info = Loadable::Failed(e.message);
                        }
                    }
                }
            }
            Event::Mutated {
                req,
                ns,
                op,
                path,
                result,
            } => {
                let scoped = ScopedEntity::new(ns, path.clone());
                let previous_connection = self
                    .pending_entity_updates
                    .get(&scoped)
                    .filter(|update| update.req == req)
                    .map(|update| update.connection_changed);
                if let Some(previous_connection) = previous_connection {
                    self.pending_entity_updates.remove(&scoped);
                    if previous_connection {
                        if self.open_entities.contains_key(&scoped) {
                            self.run_action(AppAction::RefreshEntity(scoped));
                        }
                        return;
                    }
                }
                if self
                    .edit_dialog
                    .as_mut()
                    .is_some_and(|dialog| dialog.complete(req, &result))
                {
                    self.edit_dialog = None;
                }
                self.apply_mutation_event(ns, op, path, result, now);
            }
            Event::Messages {
                completed_at,
                req,
                ns,
                source,
                result,
                ..
            } => {
                let scoped = ScopedEntity::new(ns, source.entity.clone());
                let Some(tab) = self.open_entities.get_mut(&scoped) else {
                    return;
                };
                let view = tab.view_mut(source.sub_queue);
                let Some((_, fetch)) = view.pending_fetch.take_if(|(pending, _)| *pending == req)
                else {
                    return;
                };
                view.loading = false;
                if let MessageFetch::TrackedDeferred(requested) = &fetch {
                    let mut missing = Vec::new();
                    for &seq in requested {
                        if !result
                            .as_ref()
                            .is_ok_and(|rows| rows.iter().any(|row| row.sequence_number == seq))
                        {
                            view.remember_deferred(seq);
                            missing.push(seq);
                        }
                    }
                    if result.is_ok() && !missing.is_empty() {
                        view.notice = Some(format!("Deferred sequences not returned: {missing:?}"));
                    }
                }
                match result {
                    Ok(messages) => match fetch {
                        MessageFetch::Receive(_) => view.replace_rows(messages),
                        MessageFetch::Peek(read) => {
                            view.apply_peek(messages, read.from_seq, read.append);
                            view.last_peek = Some((completed_at, read));
                        }
                        MessageFetch::Deferred(seq) => view.apply_deferred(seq, messages),
                        MessageFetch::TrackedDeferred(_) => {
                            view.invalidate_body_cache();
                            view.merge_deferred_messages(messages);
                        }
                    },
                    Err(e) => {
                        view.fetch_error = Some(crate::ui::messages_view::FetchError::new(
                            &fetch, &source, &e,
                        ));
                    }
                }
            }
            Event::LocksInvalidated { req, ns, source } => {
                let scoped = ScopedEntity::new(ns, source.entity);
                if let Some(tab) = self.open_entities.get_mut(&scoped) {
                    let view = tab.view_mut(source.sub_queue);
                    if view
                        .pending_fetch
                        .as_ref()
                        .is_some_and(|(pending, _)| *pending == req)
                    {
                        view.invalidate_locks();
                    }
                }
            }
            Event::LocksFinished {
                req,
                ns,
                source,
                report,
            } => {
                self.finish_lock_action(req, ns, source, report);
            }
            Event::Sent {
                req,
                ns,
                target,
                count,
                result,
            } => {
                if self.pending_send == Some(req) {
                    self.pending_send = None;
                    match &result {
                        Ok(_) => self.send_dialog = None,
                        Err(error) => {
                            if let Some(dialog) = &mut self.send_dialog {
                                dialog.error = Some(error.message.clone());
                            }
                        }
                    }
                }
                match result {
                    Ok(seqs) => {
                        let verb = if seqs.is_empty() { "Sent" } else { "Scheduled" };
                        self.toast(
                            ToastKind::Success,
                            format!("{verb} {count} message(s) to '{target}'"),
                        );
                        let scoped = ScopedEntity::new(ns, target);
                        if self.open_entities.contains_key(&scoped) {
                            self.run_action(AppAction::RefreshEntity(scoped));
                        }
                    }
                    Err(e) => self.toast(ToastKind::Error, e.message),
                }
            }
            Event::ScheduledCancelled {
                ns, target, result, ..
            } => match result {
                Ok(()) => {
                    self.toast(ToastKind::Success, "Cancelled the scheduled message");
                    let scoped = ScopedEntity::new(ns, target);
                    if self.open_entities.contains_key(&scoped) {
                        self.run_action(AppAction::RefreshEntity(scoped));
                    }
                }
                Err(e) => self.toast(ToastKind::Error, e.message),
            },
            Event::NamespaceImportReviewed { req, result } => {
                self.namespace_import_reviewed(req, result);
            }
            Event::NamespaceImportApplied { req, result } => {
                self.namespace_import_applied(req, result);
            }
            Event::NamespaceTransfer { req, ns, result } => {
                let production_overwrite = self.pending_overwrite_imports.get(&ns) == Some(&req);
                if production_overwrite {
                    self.pending_overwrite_imports.remove(&ns);
                }
                match result {
                    Ok(summary) => {
                        tracing::info!("{summary}");
                        self.toast(ToastKind::Success, summary);
                        if let Some(tree) = self.tree_mut(ns) {
                            tree.clear(); // imported entities may have appeared
                        }
                        if production_overwrite {
                            self.refresh_open_entities(ns);
                        }
                    }
                    Err(e) => self.toast(ToastKind::Error, e.message),
                }
            }
            Event::Session {
                req,
                ns,
                source,
                result,
            } => {
                let scoped = ScopedEntity::new(ns, source.entity.clone());
                let release = match self.open_entities.get_mut(&scoped) {
                    Some(tab) => tab.sessions.finish(req, result),
                    None => result.ok().map(|snapshot| snapshot.lease_id),
                };
                if let Some(lease_id) = release {
                    self.backend.send(Command::ReleaseSession {
                        ns,
                        source,
                        lease_id,
                    });
                }
            }
            Event::SessionState {
                req,
                target,
                result,
            } => {
                let scoped = ScopedEntity::new(target.ns, target.source.entity.clone());
                let write = if self
                    .pending_session_writes
                    .get(&req)
                    .is_some_and(|(sent, _)| sent == &target)
                {
                    self.pending_session_writes.remove(&req)
                } else {
                    None
                };
                let applied = self
                    .open_entities
                    .get_mut(&scoped)
                    .is_some_and(|tab| tab.sessions.finish_state(req, &target, result.clone()));
                if let Some((_, namespace)) = write
                    && !applied
                {
                    let context = format!(
                        "session '{}' in '{}' on {namespace}",
                        target.session_id, target.source
                    );
                    let (kind, message) = match result {
                        Ok(_) => (
                            ToastKind::Success,
                            format!("State change confirmed for {context}."),
                        ),
                        Err(error) if error.outcome_unknown => (
                            ToastKind::Error,
                            format!(
                                "State change for {context} was not confirmed. Accept the session and read its state before trying again."
                            ),
                        ),
                        Err(error) => (
                            ToastKind::Error,
                            format!("State change for {context} failed: {}", error.error.message),
                        ),
                    };
                    self.toast(kind, message);
                }
            }
            Event::SessionSettled {
                req,
                ns,
                source,
                lease_id,
                lock_token,
                disposition,
                result,
            } => {
                let scoped = ScopedEntity::new(ns, source.entity.clone());
                let Some(tab) = self.open_entities.get_mut(&scoped) else {
                    return;
                };
                let view = &mut tab.sessions;
                let broker_confirmed =
                    matches!(&result, Ok(sift_backend::SessionSettlement::Confirmed));
                if view.finish_settlement(req, lease_id, &lock_token, &disposition, result) {
                    if broker_confirmed {
                        self.toast(ToastKind::Success, "Session settlement confirmed.");
                    } else {
                        self.toast(
                            ToastKind::Info,
                            "Session settlement submitted; broker did not confirm.",
                        );
                    }
                    self.run_action(AppAction::RefreshEntity(scoped));
                }
            }

            Event::OpProgress {
                op,
                ns,
                kind,
                done,
                target,
            } => {
                if !self.bulk_targets.contains_key(&op) {
                    return;
                }
                if let Some(running) = self.running_ops.iter_mut().find(|o| o.op == op) {
                    running.done = done;
                } else {
                    self.running_ops.push(RunningOp {
                        op,
                        ns,
                        kind,
                        done,
                        target,
                    });
                }
            }
            Event::OpFinished {
                op,
                result,
                cancelled,
                ..
            } => {
                let entity = self.bulk_targets.remove(&op);
                self.running_ops.retain(|o| o.op != op);
                match result {
                    Ok(summary) => {
                        let verb = summary.kind.verb();
                        let msg = if cancelled {
                            format!(
                                "{verb} cancelled after {} message(s) on '{}'",
                                summary.processed, summary.target
                            )
                        } else {
                            format!(
                                "{verb} finished: {} message(s) on '{}'",
                                summary.processed, summary.target
                            )
                        };
                        self.toast(ToastKind::Success, msg);
                    }
                    Err(e) => self.toast(ToastKind::Error, e.message),
                }
                if let Some(scoped) = entity
                    && self.open_entities.contains_key(&scoped)
                {
                    self.run_action(AppAction::RefreshEntity(scoped));
                }
            }
            Event::ReplayFinished { op, ns, result } => self.finish_replay(op, ns, result),
            Event::StatelessWriteFinished { .. } => {}
            Event::BatchSendFinished {
                op,
                ns,
                target,
                report,
            } => {
                self.finish_batch_send(op, ns, &target, report);
            }
        }
    }

    fn finish_replay(
        &mut self,
        op: OpId,
        ns: NamespaceId,
        result: Result<ReplayReport, sift_backend::BackendError>,
    ) {
        let Some(pending) = self
            .pending_replay
            .take_if(|pending| pending.op == op && pending.scoped.ns == ns)
        else {
            return;
        };
        if let Some(tab) = self.open_entities.get_mut(&pending.scoped) {
            tab.dead_letter.replay_pending = false;
            if let Ok(report) = &result {
                tab.dead_letter.apply_replay_report(report);
            }
        }
        match result {
            Ok(report) => {
                if report.entries.iter().any(|entry| {
                    matches!(
                        entry.outcome,
                        sift_backend::ReplayOutcome::Ambiguous { .. }
                            | sift_backend::ReplayOutcome::Published { .. }
                    )
                }) {
                    self.log
                        .record_error(ErrorCategory::ReplayUnconfirmed, None);
                }
                let mut dialog = replay::ReplayDialog::with_destination(
                    report,
                    pending.namespace,
                    pending.destination_namespace,
                );
                dialog.bind_route(pending.route[0], pending.route[1]);
                if let Some(tab) = self.open_entities.get_mut(&pending.scoped) {
                    tab.dead_letter.last_replay_report = Some(dialog.clone());
                    self.run_action(AppAction::RefreshEntity(pending.scoped));
                }
                self.replay_report = Some(dialog);
            }
            Err(error) => self.toast(ToastKind::Error, error.message),
        }
    }

    /// Forget a connection and everything scoped to it.
    fn remove_connection(&mut self, ns: NamespaceId) {
        self.invalidate_connection_mutation_targets(ns);
        self.invalidate_replay_route(ns);
        self.connections.retain(|c| c.profile_id != ns);
        self.session_endpoints.remove(&ns);
        self.pending_connect.retain(|p| p.profile_id != ns);
        self.open_entities.retain(|scoped, _| scoped.ns != ns);
        self.popped_out.retain(|scoped| scoped.ns != ns);
        self.running_ops.retain(|o| o.ns != ns);
        self.bulk_targets.retain(|_, scoped| scoped.ns != ns);
        self.dashboard.wants_subscriptions.remove(&ns);
        self.dashboard.count_samples.remove(&ns);
        self.command_palette.remove_namespace(ns);
        self.close_entity_tabs_for(ns);
    }

    /// Tab state for a scoped entity, created on demand.
    fn tab_state(&mut self, scoped: &ScopedEntity) -> &mut EntityTabState {
        let batch = self.config.ui.clamped_peek_batch();
        let endpoint = self.session_endpoints.get(&scoped.ns).map(String::as_str);
        self.open_entities.entry(scoped.clone()).or_insert_with(|| {
            let mut tab = EntityTabState::new(batch);
            tab.sessions.bind_state_endpoint(endpoint);
            tab
        })
    }

    fn refresh_open_entities(&mut self, ns: NamespaceId) {
        let affected: Vec<_> = self
            .open_entities
            .keys()
            .filter(|entity| entity.ns == ns)
            .cloned()
            .collect();
        for entity in affected {
            self.run_action(AppAction::RefreshEntity(entity));
        }
    }

    fn apply_mutation_event(
        &mut self,
        ns: NamespaceId,
        op: MutationOp,
        path: EntityPath,
        result: Result<Option<EntityInfo>, sift_backend::BackendError>,
        now: f64,
    ) {
        match result {
            Ok(info) => {
                let verb = match op {
                    MutationOp::Created => "Created",
                    MutationOp::Updated => "Updated",
                    MutationOp::Deleted => "Deleted",
                };
                self.toast(
                    ToastKind::Success,
                    format!("{verb} {} '{path}'", path.kind()),
                );

                let scoped = ScopedEntity::new(ns, path.clone());
                match op {
                    MutationOp::Deleted => {
                        self.run_action(AppAction::ReleaseSession {
                            ns,
                            source: MessageSource::main(path.clone()),
                        });
                        self.open_entities.remove(&scoped);
                        self.popped_out.retain(|entity| entity != &scoped);
                        self.command_palette.remove_entity(&scoped);
                        if let Some(location) = self.dock.find_tab(&TabId::Entity(scoped)) {
                            self.dock.remove_tab(location);
                        }
                    }
                    MutationOp::Created | MutationOp::Updated => {
                        if let Some(info) = info {
                            let sample = freshness::CountSample::from_entity_info(&info);
                            let tab = self.tab_state(&scoped);
                            tab.pending_info = None;
                            tab.freshness.record_success(sample, now);
                            tab.info = Loadable::Loaded(info);
                        }
                    }
                }
                // Reload the list that contains the entity so the tree agrees.
                if let Some(tree) = self.tree_mut(ns) {
                    tree.invalidate_list_for(&path);
                }
                self.reload_list_for(ns, &path);
            }
            Err(e) => {
                if let Some(detail) = &e.detail {
                    tracing::debug!("mutation failure detail: {detail}");
                }
                self.toast(ToastKind::Error, e.message);
                // The service state is unknown; refresh an open detail tab.
                let scoped = ScopedEntity::new(ns, path);
                if self.open_entities.contains_key(&scoped) {
                    self.run_action(AppAction::RefreshEntity(scoped));
                }
            }
        }
    }

    fn reload_list_for(&mut self, ns: NamespaceId, path: &EntityPath) {
        let action = match path {
            EntityPath::Queue(_) => AppAction::LoadQueues(ns),
            EntityPath::Topic(_) => AppAction::LoadTopics(ns),
            EntityPath::Subscription { topic, .. } => AppAction::LoadSubscriptions {
                ns,
                topic: topic.clone(),
            },
            EntityPath::Rule {
                topic,
                subscription,
                ..
            } => AppAction::LoadRules {
                ns,
                topic: topic.clone(),
                subscription: subscription.clone(),
            },
        };
        self.run_action(action);
    }

    fn close_entity_tabs_for(&mut self, ns: NamespaceId) {
        let entity_tabs: Vec<TabId> = self
            .dock
            .iter_all_tabs()
            .map(|(_, tab)| tab.clone())
            .filter(|tab| matches!(tab, TabId::Entity(s) if s.ns == ns))
            .collect();
        for tab in entity_tabs {
            if let Some(location) = self.dock.find_tab(&tab) {
                self.dock.remove_tab(location);
            }
        }
    }

    // ---- actions ---------------------------------------------------------

    #[allow(clippy::too_many_lines)] // one arm per action variant
    fn run_action(&mut self, action: AppAction) {
        match action {
            AppAction::OpenConnectDialog => {
                if self.connect_dialog.is_none() {
                    self.connect_dialog = Some(
                        self.config
                            .profiles
                            .first()
                            .map(ConnectDialog::from_profile)
                            .unwrap_or_default(),
                    );
                }
            }
            AppAction::OpenProfileEditor(id) => {
                if self.connect_dialog.is_none() {
                    self.connect_dialog = Some(
                        id.and_then(|id| self.config.profile(id))
                            .map_or_else(ConnectDialog::default, ConnectDialog::from_profile),
                    );
                }
            }
            AppAction::OrderConnections(order) => self.save_connection_order(&order),
            AppAction::Disconnect(ns) => {
                self.backend.send(Command::Disconnect { ns });
            }
            AppAction::ImportLegacyProfiles => self.import_legacy_profiles(),
            AppAction::EditTriageView { ns, source, edit } => {
                self.edit_triage_view(ns, source, edit);
            }
            AppAction::LoadQueues(ns) => {
                let req = self.backend.next_request();
                if let Some((tree, samples)) = self.observed_tree_mut(ns) {
                    samples.queues.begin(&mut tree.queues, req);
                    self.backend.send(Command::ListQueues { req, ns });
                }
            }
            AppAction::LoadTopics(ns) => {
                let req = self.backend.next_request();
                if let Some((tree, samples)) = self.observed_tree_mut(ns) {
                    samples.topics.begin(&mut tree.topics, req);
                    self.backend.send(Command::ListTopics { req, ns });
                }
            }
            AppAction::LoadSubscriptions { ns, topic } => {
                let req = self.backend.next_request();
                if let Some((tree, samples)) = self.observed_tree_mut(ns) {
                    samples
                        .subscriptions
                        .entry(topic.clone())
                        .or_default()
                        .begin(tree.subscriptions.entry(topic.clone()).or_default(), req);
                    self.backend
                        .send(Command::ListSubscriptions { req, ns, topic });
                }
            }
            AppAction::LoadRules {
                ns,
                topic,
                subscription,
            } => {
                let exists = if let Some(tree) = self.tree_mut(ns) {
                    tree.rules
                        .insert((topic.clone(), subscription.clone()), Loadable::Loading);
                    true
                } else {
                    false
                };
                if exists {
                    let req = self.backend.next_request();
                    self.backend.send(Command::ListRules {
                        req,
                        ns,
                        topic,
                        subscription,
                    });
                }
            }
            AppAction::RefreshTree(ns) => {
                if let Some(tree) = self.tree_mut(ns) {
                    tree.clear();
                }
                self.dashboard.count_samples.remove(&ns);
                self.dashboard.wants_subscriptions.remove(&ns);
            }
            // Docking a popped-out entity is the same as opening it.
            AppAction::OpenEntity(scoped) | AppAction::DockEntity(scoped) => {
                self.open_entity_tab(&scoped);
            }
            AppAction::OpenEntityPage { scoped, page } => {
                self.set_entity_page(&scoped, page);
                self.open_entity_tab(&scoped);
            }
            AppAction::ReopenReplayReport(scoped) => {
                self.replay_report = self
                    .open_entities
                    .get(&scoped)
                    .and_then(|tab| tab.dead_letter.last_replay_report.clone());
            }
            AppAction::RefreshEntity(scoped) => {
                if self.can_manage(scoped.ns) {
                    let ns = scoped.ns;
                    let path = scoped.path.clone();
                    let req = self.backend.next_request();
                    let tab = self.tab_state(&scoped);
                    if !matches!(tab.info, Loadable::Loaded(_)) {
                        tab.info = Loadable::Loading;
                    }
                    tab.freshness.begin_refresh();
                    tab.pending_info = Some(req);
                    self.backend.send(Command::GetEntity { req, ns, path });
                }
            }
            AppAction::UpdateEntity { ns, info } => {
                let desc = description_of(&info);
                if let Some(status) = desc.status() {
                    self.request_confirmation(PendingConfirm::ChangeStatus {
                        ns,
                        description: Box::new(desc),
                        status,
                        from_editor: false,
                    });
                }
            }
            AppAction::OpenEditDialog { ns, info } => {
                let confirming_edit = self.confirm.as_ref().is_some_and(|dialog| {
                    matches!(
                        dialog.action,
                        PendingConfirm::ChangeStatus {
                            from_editor: true,
                            ..
                        }
                    )
                });
                if self.pending_overwrite_imports.contains_key(&ns) {
                    self.toast(
                        ToastKind::Info,
                        "Wait for the pending Production overwrite import before editing.",
                    );
                } else if self.is_connected(ns) && !confirming_edit {
                    let sku = self
                        .connection(ns)
                        .and_then(|c| c.info.as_ref())
                        .and_then(|i| i.messaging_sku.as_deref());
                    self.edit_dialog = Some(EditDialog::new(ns, &info, sku));
                }
            }
            AppAction::OpenCreateDialog { ns, kind } => {
                self.create_dialog = Some(CreateDialog::new(ns, kind));
            }
            AppAction::RequestDelete(scoped) => {
                self.request_confirmation(PendingConfirm::Delete(scoped));
            }
            AppAction::RequestPurge { ns, source } => {
                self.request_confirmation(PendingConfirm::Purge { ns, source });
            }
            AppAction::ResubmitAll { ns, source, target } => {
                self.request_confirmation(PendingConfirm::ResubmitAll { ns, source, target });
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
                    if self.pending_replay.is_some()
                        || self.peeklocks_pending(ns, &source)
                        || self
                            .bulk_targets
                            .values()
                            .any(|scoped| scoped.ns == ns && scoped.path == source.entity)
                    {
                        self.toast(
                            ToastKind::Info,
                            "Wait for the current replay or bulk operation to finish.",
                        );
                    } else {
                        self.request_confirmation(PendingConfirm::ReplaySelected {
                            ns,
                            source,
                            destination,
                            preview,
                        });
                    }
                }
            }
            AppAction::OpenRoutedReplay {
                ns,
                source,
                preview,
            } => {
                self.open_replay_route(ns, source, preview);
            }
            AppAction::CancelReplay { ns, source } => {
                if let Some(pending) = &self.pending_replay
                    && pending.scoped.ns == ns
                    && pending.scoped.path == source.entity
                    && source.is_dead_letter()
                {
                    self.backend.send(Command::CancelOp(pending.op));
                }
            }
            AppAction::CancelOp(op) => {
                self.backend.send(Command::CancelOp(op));
            }
            AppAction::OpenDashboard => {
                if !self.connections.iter().any(Connection::can_manage) {
                    return;
                }
                self.show_dashboard_tab();
                self.run_action(AppAction::RefreshDashboard);
            }
            AppAction::InvestigateDeadLetters => self.open_investigation(),
            AppAction::RefreshDashboard => {
                // Load queues + topics for every connection now; subscriptions
                // follow once each namespace's topics arrive (see Topics).
                let nss: Vec<NamespaceId> = self
                    .connections
                    .iter()
                    .filter(|c| c.can_manage())
                    .map(|c| c.profile_id)
                    .collect();
                for ns in nss {
                    self.dashboard.wants_subscriptions.insert(ns);
                    self.run_action(AppAction::LoadQueues(ns));
                    self.run_action(AppAction::LoadTopics(ns));
                }
                self.schedule_dashboard_refresh();
            }
            AppAction::SetDashboardAutoRefresh(mode) => {
                self.dashboard.auto_refresh = mode;
                self.schedule_dashboard_refresh();
            }
            AppAction::CancelScheduled {
                ns,
                target,
                sequence_number,
            } => {
                let req = self.backend.next_request();
                self.backend.send(Command::CancelScheduled {
                    req,
                    ns,
                    target,
                    sequence_number,
                });
            }
            AppAction::ReceiveDeferred {
                ns,
                source,
                sequence_numbers,
            } => self.retrieve_deferred(
                ns,
                source,
                MessageFetch::TrackedDeferred(sequence_numbers.clone()),
                sequence_numbers,
            ),
            AppAction::RetrieveDeferredSequence {
                ns,
                source,
                sequence,
            } => {
                self.retrieve_deferred(
                    ns,
                    source,
                    MessageFetch::Deferred(sequence),
                    vec![sequence],
                );
            }
            AppAction::OpenSessionLookup { scoped, sequence } => {
                let scoped_session = self.connection(scoped.ns).is_some_and(|connection| {
                    connection.scoped_session_required && connection.allows_entity(&scoped.path)
                });
                if let Some(tab) = self.open_entities.get_mut(&scoped) {
                    tab.open_session_lookup(sequence, scoped_session);
                }
            }
            AppAction::ExportNamespace(ns) => self.export_namespace(ns),
            AppAction::ImportNamespace { ns, overwrite } => {
                self.import_namespace(ns, overwrite);
            }
            AppAction::BrowseSession {
                ns,
                source,
                session_id,
                count,
            } => {
                let scoped = ScopedEntity::new(ns, source.entity.clone());
                let req = self.backend.next_request();
                {
                    let view = &mut self.tab_state(&scoped).sessions;
                    view.release();
                    view.begin(req, None);
                }
                self.backend.send(Command::BrowseSession {
                    req,
                    ns,
                    source,
                    session_id,
                    count,
                });
            }
            AppAction::ReceiveSession {
                ns,
                source,
                lease_id,
                count,
                sequence_numbers,
            } => {
                let scoped = ScopedEntity::new(ns, source.entity.clone());
                let req = self.backend.next_request();
                let view = &mut self.tab_state(&scoped).sessions;
                if view.loading
                    || view.snapshot.as_ref().is_none_or(|snapshot| {
                        snapshot.lease_id != lease_id
                            || snapshot.lock_expired(time::OffsetDateTime::now_utc())
                    })
                {
                    return;
                }
                view.begin(req, None);
                self.backend.send(Command::ReceiveSession {
                    req,
                    ns,
                    source,
                    lease_id,
                    count,
                    sequence_numbers,
                });
            }
            AppAction::RenewSession {
                ns,
                source,
                lease_id,
                lock_token,
            } => {
                let scoped = ScopedEntity::new(ns, source.entity.clone());
                let req = self.backend.next_request();
                self.tab_state(&scoped)
                    .sessions
                    .begin(req, lock_token.clone());
                self.backend.send(Command::RenewSession {
                    req,
                    ns,
                    source,
                    lease_id,
                    lock_token,
                });
            }
            AppAction::ReadSessionState(target) => self.submit_session_state(target, None),
            AppAction::ChangeSessionState { target, change } => {
                self.request_confirmation(PendingConfirm::SessionState { target, change });
            }
            AppAction::SettleSessionMessage {
                ns,
                source,
                lease_id,
                lock_token,
                disposition,
            } => {
                let scoped = ScopedEntity::new(ns, source.entity.clone());
                let req = self.backend.next_request();
                if let Some(tab) = self.open_entities.get_mut(&scoped)
                    && source.sub_queue == sift_backend::MessageSubQueue::Main
                    && tab.sessions.begin_settlement(
                        req,
                        lease_id,
                        &lock_token,
                        &disposition,
                        time::OffsetDateTime::now_utc(),
                    )
                {
                    self.backend.send(Command::SettleSessionMessage {
                        req,
                        ns,
                        source,
                        lease_id,
                        lock_token,
                        disposition,
                    });
                }
            }
            AppAction::ReleaseSession { ns, source } => {
                let scoped = ScopedEntity::new(ns, source.entity.clone());
                if let Some(tab) = self.open_entities.get_mut(&scoped)
                    && let Some(lease_id) = tab.sessions.release()
                {
                    self.backend.send(Command::ReleaseSession {
                        ns,
                        source,
                        lease_id,
                    });
                }
            }
            AppAction::RetryPeek { ns, source } => {
                let target = ScopedEntity::new(ns, source.entity.clone());
                if self.is_connected(ns)
                    && let Some(tab) = self.open_entities.get_mut(&target)
                    && let Some(read) = tab
                        .view_mut(source.sub_queue)
                        .fetch_error
                        .as_ref()
                        .and_then(|error| error.retry)
                {
                    self.peek_messages(ns, source, read.from_seq, read.count, read.append);
                }
            }
            AppAction::PeekMessages {
                ns,
                source,
                from_seq,
                count,
            } => self.peek_messages(ns, source, from_seq, count, from_seq.is_some()),
            AppAction::PeekFromSequence {
                ns,
                source,
                sequence,
                count,
            } => self.peek_messages(ns, source, Some(sequence), count, false),
            AppAction::ReceiveMessages {
                ns,
                source,
                mode,
                count,
            } => match mode {
                ReceiveMode::ReceiveAndDelete => self
                    .request_confirmation(PendingConfirm::ReceiveAndDelete { ns, source, count }),
                ReceiveMode::PeekLock => self.receive_messages(ns, source, mode, count),
            },
            AppAction::ActOnLocks {
                ns,
                source,
                action,
                selected,
            } => match action {
                LockAction::Renew => self.start_lock_action(ns, source, selected, action),
                LockAction::Settle(disposition) => {
                    let scoped = ScopedEntity::new(ns, source.entity.clone());
                    let review = self.open_entities.get_mut(&scoped).and_then(|tab| {
                        crate::ui::checked_rows::HiddenLockReview::for_settlement(
                            tab.view_mut(source.sub_queue),
                            &selected,
                            time::OffsetDateTime::now_utc(),
                        )
                    });
                    let selected = review.as_ref().map_or(
                        selected,
                        crate::ui::checked_rows::HiddenLockReview::eligible,
                    );
                    self.request_confirmation(PendingConfirm::SettleLocks {
                        ns,
                        source,
                        selected,
                        disposition,
                        review,
                    });
                }
            },
            AppAction::OpenSendDialog {
                ns,
                target,
                prefill,
            } => {
                if self
                    .connection(ns)
                    .is_some_and(|c| c.scope.is_some() && !c.allows_entity(&target))
                {
                    return;
                }
                if self.pending_send.is_some() || self.batch_messages.blocks_close() {
                    self.toast(ToastKind::Info, "Waiting for the previous send result.");
                } else if self.parked_send_draft.is_some() {
                    if prefill.is_some() {
                        self.toast(ToastKind::Info, "Reopen the existing send draft first.");
                    } else {
                        self.send_dialog = Some(SendDialog::batch_only(ns, target));
                    }
                } else {
                    self.send_dialog = Some(match prefill {
                        Some(outbound) => SendDialog::prefilled(ns, target, *outbound),
                        None => SendDialog::new(ns, target),
                    });
                }
            }
            AppAction::SaveMessageBody(message) => match message_files::save_body(&message) {
                Ok(true) => self.toast(ToastKind::Success, "Saved message body"),
                Ok(false) => {}
                Err(error) => self.toast(ToastKind::Error, error),
            },
            AppAction::SaveMessageTemplate(message) => {
                match message_files::save_template(&message) {
                    Ok(true) => self.toast(ToastKind::Success, "Saved message template"),
                    Ok(false) => {}
                    Err(error) => self.toast(ToastKind::Error, error),
                }
            }
            AppAction::ArchiveMessages { ns, source } => self.open_archive(ns, source),
            AppAction::ExportMessageRows { format, rows } => self.queue_batch_export(format, rows),
            AppAction::PopOutEntity(scoped) => {
                if let Some(location) = self.dock.find_tab(&TabId::Entity(scoped.clone())) {
                    self.dock.remove_tab(location);
                }
                if !self.popped_out.contains(&scoped) {
                    self.popped_out.push(scoped.clone());
                }
                let page = self.tab_state(&scoped).page;
                self.command_palette.record_popped_focus(&scoped, page);
            }
        }
    }

    fn show_dashboard_tab(&mut self) {
        self.dashboard_landing_pending = false;
        let tab = TabId::Dashboard;
        if let Some(location) = self.dock.find_tab(&tab) {
            if self.dock.set_active_tab(location).is_ok() {
                self.dock.set_focused_node_and_surface(location.node_path());
            }
        } else {
            self.dock.push_to_focused_leaf(tab.clone());
            if let Some(location) = self.dock.find_tab(&tab) {
                self.dock.set_focused_node_and_surface(location.node_path());
            }
        }
        self.command_palette.record_tab_visit(&tab, None);
    }

    fn open_entity_tab(&mut self, scoped: &ScopedEntity) {
        if self
            .connection(scoped.ns)
            .is_some_and(|c| c.scope.is_some() && !c.allows_entity(&scoped.path))
        {
            return;
        }
        self.dashboard_landing_pending = false;
        // If it's currently a separate window, reattaching brings it back.
        self.popped_out.retain(|s| s != scoped);
        let tab = TabId::Entity(scoped.clone());
        if let Some(location) = self.dock.find_tab(&tab) {
            if let Err(e) = self.dock.set_active_tab(location) {
                tracing::debug!("could not focus tab: {e:?}");
            } else {
                self.dock.set_focused_node_and_surface(location.node_path());
            }
        } else {
            self.tab_state(scoped);
            self.dock.push_to_focused_leaf(tab.clone());
            if let Some(location) = self.dock.find_tab(&tab) {
                self.dock.set_focused_node_and_surface(location.node_path());
            }
        }
        let page = self.tab_state(scoped).page;
        self.command_palette.record_entity_visit(scoped, page);
    }

    fn track_bulk_target(&mut self, ns: NamespaceId, source: &MessageSource) -> OpId {
        let op = self.backend.next_op();
        self.bulk_targets
            .insert(op, ScopedEntity::new(ns, source.entity.clone()));
        op
    }

    // ---- dialogs -----------------------------------------------------------

    fn submit_session_state(
        &mut self,
        target: SessionStateTarget,
        change: Option<SessionStateChange>,
    ) {
        let Some(connection) = self
            .connection(target.ns)
            .filter(|conn| conn.is_connected())
        else {
            return;
        };
        let namespace = change.as_ref().map(|_| {
            let service = connection
                .info
                .as_ref()
                .map_or("", |info| info.name.as_str());
            if service.is_empty() || service == connection.name {
                connection.name.clone()
            } else {
                format!("{} ({service})", connection.name)
            }
        });
        let scoped = ScopedEntity::new(target.ns, target.source.entity.clone());
        let Some(tab) = self.open_entities.get_mut(&scoped) else {
            return;
        };
        let view = &mut tab.sessions;
        let valid = tab.page == EntityPage::Sessions
            && !view.loading
            && view.state_target_is_current(&target, time::OffsetDateTime::now_utc())
            && change
                .as_ref()
                .is_none_or(|change| view.state_change_reviewed(&target, change));
        if !valid {
            self.toast(
                ToastKind::Error,
                "The reviewed session is no longer ready. Read and review its state again.",
            );
            return;
        }
        let req = self.backend.next_request();
        view.begin_state(req, target.clone(), change.clone());
        if let Some(namespace) = namespace {
            self.pending_session_writes
                .insert(req, (target.clone(), namespace));
        }
        self.backend.send(Command::SessionState {
            req,
            target,
            change,
        });
    }

    fn request_confirmation(&mut self, action: PendingConfirm) {
        if let PendingConfirm::Purge { ns, source }
        | PendingConfirm::ResubmitAll { ns, source, .. }
        | PendingConfirm::SettleLocks { ns, source, .. } = &action
            && self.peeklocks_pending(*ns, source)
        {
            return;
        }
        let Some(connection) = self
            .connection(action.namespace())
            .filter(|c| c.is_connected())
        else {
            return;
        };
        let environment = connection.environment;
        if environment == Some(ProfileEnvironment::Prod) {
            let ns = connection.profile_id;
            let busy = match &action {
                PendingConfirm::ChangeStatus { description, .. } => {
                    self.production_write_pending(ns, Some(description.path()))
                }
                PendingConfirm::OverwriteImport(_) => self.production_write_pending(ns, None),
                _ => false,
            };
            if busy {
                self.toast(
                    ToastKind::Info,
                    "Wait for the pending Production write before starting another.",
                );
                return;
            }
        }
        let Some(require_typed_name) =
            action.confirmation_policy(environment, self.config.ui.confirm_delete_typed_name)
        else {
            self.execute_confirmed_action(action);
            return;
        };
        if self.confirm.is_none() {
            let profile = connection.name.trim();
            let service = connection.info.as_ref().map_or("", |info| info.name.trim());
            let namespace = match (profile, service) {
                ("", service) => service.to_owned(),
                (profile, service) if service.is_empty() || service == profile => {
                    profile.to_owned()
                }
                (profile, service) => format!("{profile} ({service})"),
            };
            self.confirm = Some(ConfirmDialog::new(
                action,
                environment,
                profile,
                namespace,
                require_typed_name,
            ));
        }
    }

    fn invalidate_connection_mutation_targets(&mut self, ns: NamespaceId) {
        if self
            .confirm
            .as_ref()
            .is_some_and(|dialog| dialog.action.namespace() == ns)
        {
            self.confirm = None;
        }
        if let Some(dialog) = self.edit_dialog.as_mut().filter(|dialog| dialog.ns == ns) {
            if dialog.saved_rule().is_some() {
                dialog.invalidate_rule_target();
            } else {
                self.edit_dialog = None;
            }
        }
        for (entity, update) in &mut self.pending_entity_updates {
            if entity.ns == ns {
                // The old management request may still be writing. Reserve
                // the target until its reply, but don't apply its snapshot.
                update.connection_changed = true;
            }
        }
    }

    fn execute_confirmed_action(&mut self, action: PendingConfirm) {
        if !self.is_connected(action.namespace()) {
            return;
        }
        match action {
            PendingConfirm::SendImportedBatch { ns, target, count } => {
                self.send_imported_batch(ns, &target, count);
            }
            PendingConfirm::Delete(scoped) => {
                let req = self.backend.next_request();
                self.backend.send(Command::DeleteEntity {
                    req,
                    ns: scoped.ns,
                    path: scoped.path,
                });
            }
            PendingConfirm::Purge { ns, source } => {
                let op = self.track_bulk_target(ns, &source);
                self.backend.send(Command::StartPurge { op, ns, source });
            }
            PendingConfirm::ReceiveAndDelete { ns, source, count } => {
                self.receive_messages(ns, source, ReceiveMode::ReceiveAndDelete, count);
            }
            PendingConfirm::SettleLocks {
                ns,
                source,
                selected,
                disposition,
                review,
            } => self.confirm_lock_settlement(ns, source, selected, disposition, review.as_ref()),
            PendingConfirm::ResubmitAll { ns, source, target } => {
                let op = self.track_bulk_target(ns, &source);
                self.backend.send(Command::StartResubmit {
                    op,
                    ns,
                    source,
                    target,
                });
            }
            PendingConfirm::ReplaySelected {
                ns,
                source,
                preview,
                ..
            } => self.dispatch_selected_replay(ns, source, preview.selected),
            PendingConfirm::OverwriteImport(ns) => self.import_namespace(ns, true),
            PendingConfirm::SessionState { target, change } => {
                self.submit_session_state(target, Some(change));
            }
            PendingConfirm::ChangeStatus {
                ns,
                description,
                from_editor,
                ..
            } => {
                let update = if from_editor {
                    EntityUpdate::EditorStatus
                } else {
                    EntityUpdate::OverviewStatus
                };
                self.update_entity(ns, *description, update);
            }
        }
    }

    fn peek_messages(
        &mut self,
        ns: NamespaceId,
        source: MessageSource,
        from_seq: Option<i64>,
        count: u32,
        append: bool,
    ) {
        let fetch = MessageFetch::Peek(crate::state::PeekRead {
            from_seq,
            count,
            append,
        });
        let req = self.backend.next_request();
        let scoped = ScopedEntity::new(ns, source.entity.clone());
        if self
            .tab_state(&scoped)
            .view_mut(source.sub_queue)
            .begin_fetch(req, fetch)
        {
            self.backend.send(Command::PeekMessages {
                req,
                ns,
                source,
                from_seq,
                count,
            });
        }
    }

    fn retrieve_deferred(
        &mut self,
        ns: NamespaceId,
        source: MessageSource,
        fetch: MessageFetch,
        sequence_numbers: Vec<i64>,
    ) {
        let req = self.backend.next_request();
        let scoped = ScopedEntity::new(ns, source.entity.clone());
        let view = self.tab_state(&scoped).view_mut(source.sub_queue);
        let tracked = matches!(fetch, MessageFetch::TrackedDeferred(_));
        if view.begin_fetch(req, fetch) {
            if tracked {
                view.deferred_seqs
                    .retain(|seq| !sequence_numbers.contains(seq));
            }
            self.backend.send(Command::ReceiveDeferred {
                req,
                ns,
                source,
                sequence_numbers,
            });
        }
    }

    fn receive_messages(
        &mut self,
        ns: NamespaceId,
        source: MessageSource,
        mode: ReceiveMode,
        count: u32,
    ) {
        let scoped = ScopedEntity::new(ns, source.entity.clone());
        let req = self.backend.next_request();
        let view = self.tab_state(&scoped).view_mut(source.sub_queue);
        if !view.begin_fetch(req, MessageFetch::Receive(mode)) {
            return;
        }
        self.backend.send(Command::ReceiveMessages {
            req,
            ns,
            source,
            mode,
            count,
        });
    }

    fn update_entity(&mut self, ns: NamespaceId, desc: EntityDescription, update: EntityUpdate) {
        let status_bearing_prod =
            self.environment(ns) == Some(ProfileEnvironment::Prod) && desc.status().is_some();
        if status_bearing_prod && self.production_write_pending(ns, Some(desc.path())) {
            let message = "Wait for the pending update to this Production entity before saving.";
            if matches!(update, EntityUpdate::OverviewStatus) {
                self.toast(ToastKind::Info, message);
            } else if let Some(dialog) = &mut self.edit_dialog {
                dialog.error = Some(message.into());
            }
            return;
        }
        let req = self.backend.next_request();
        if !matches!(update, EntityUpdate::OverviewStatus) {
            let Some(dialog) = &mut self.edit_dialog else {
                return;
            };
            dialog.saving = Some(req);
        }
        if status_bearing_prod {
            self.pending_entity_updates.insert(
                ScopedEntity::new(ns, desc.path()),
                PendingEntityUpdate {
                    req,
                    connection_changed: false,
                },
            );
        }
        let command = if status_bearing_prod && matches!(update, EntityUpdate::EditorProperties) {
            Command::UpdateEntityIfStatusUnchanged { req, ns, desc }
        } else {
            Command::UpdateEntity { req, ns, desc }
        };
        self.backend.send(command);
    }

    /// Overwrites can touch any entity in the namespace; otherwise only
    /// writes to the same entity need to wait for each other.
    fn production_write_pending(&self, ns: NamespaceId, path: Option<EntityPath>) -> bool {
        self.pending_overwrite_imports.contains_key(&ns)
            || match path {
                Some(path) => self
                    .pending_entity_updates
                    .contains_key(&ScopedEntity::new(ns, path)),
                None => self
                    .pending_entity_updates
                    .keys()
                    .any(|entity| entity.ns == ns),
            }
    }

    fn save_entity_edit(&mut self, mut dialog: EditDialog) {
        let description = dialog.build();
        let status = description
            .as_ref()
            .and_then(|desc| dialog.changed_status(desc));
        let ns = dialog.ns;
        self.edit_dialog = Some(dialog);
        if let Some(desc) = description {
            if let EntityDescription::Rule(draft) = desc {
                self.replace_reviewed_rule(ns, draft);
                return;
            }
            if let Some(status) = status {
                self.request_confirmation(PendingConfirm::ChangeStatus {
                    ns,
                    description: Box::new(desc),
                    status,
                    from_editor: true,
                });
            } else {
                self.update_entity(ns, desc, EntityUpdate::EditorProperties);
            }
        }
    }

    fn replace_reviewed_rule(&mut self, ns: NamespaceId, draft: sift_mgmt::RuleProperties) {
        let connected = self.can_manage(ns);
        let path = EntityPath::Rule {
            topic: draft.topic.clone(),
            subscription: draft.subscription.clone(),
            name: draft.name.clone(),
        };
        let pending = self.production_write_pending(ns, Some(path.clone()));
        let Some(dialog) = &mut self.edit_dialog else {
            return;
        };
        if !connected || pending {
            let message = if connected {
                "Wait for the pending write before replacing this rule."
            } else {
                "Connect with a profile that can manage this subscription to replace its rule."
            };
            dialog.error = Some(message.into());
            return;
        }
        let Some(original) = dialog.saved_rule().cloned() else {
            return;
        };
        let req = self.backend.next_request();
        if self.backend.try_send(Command::ReplaceReviewedRule {
            req,
            ns,
            original: Box::new(original),
            draft: Box::new(draft),
        }) {
            dialog.saving = Some(req);
            self.pending_entity_updates.insert(
                ScopedEntity::new(ns, path),
                PendingEntityUpdate {
                    req,
                    connection_changed: false,
                },
            );
        } else {
            dialog.error = Some("The backend stopped before it could replace the rule.".into());
        }
    }

    fn refresh_edited_rule(&mut self, mut dialog: EditDialog) {
        let ns = dialog.ns;
        let path = dialog.description.path();
        let req = self.backend.next_request();
        if self.backend.try_send(Command::GetEntity {
            req,
            ns,
            path: path.clone(),
        }) {
            dialog.begin_rule_refresh(req);
            self.reload_list_for(ns, &path);
            self.tab_state(&ScopedEntity::new(ns, path)).pending_info = Some(req);
        } else {
            dialog.refresh_rule(Err("The backend stopped before it could refresh the rule."));
        }
        self.edit_dialog = Some(dialog);
    }

    fn run_dialog_action(&mut self, action: DialogAction) {
        match action {
            DialogAction::Close => self.connect_dialog = None,
            DialogAction::Save => {
                self.save_profile();
            }
            DialogAction::Connect => {
                if let Some((profile, secret)) = self.save_profile() {
                    self.connect_dialog = None;
                    self.start_connect(profile, secret);
                }
            }
            DialogAction::SignIn => {
                if let Some((profile, secret)) = self.save_profile() {
                    self.connect_dialog = None;
                    self.start_connect_with_sign_in(profile, secret, true);
                }
            }
            DialogAction::Delete(id) => {
                let removed = self.update_config::<_, ConfigError>(|config, _| {
                    let credential = config.profile(id).and_then(NamespaceProfile::secret_ref);
                    config.remove_profile(id);
                    Ok(credential.filter(|reference| reference.kind == SecretKind::ClientSecret))
                });
                let reference = match removed {
                    Ok(reference) => reference,
                    Err(error) => {
                        self.report_config_error(&error);
                        return;
                    }
                };
                self.credentials.remove(id);
                for reference in std::iter::once(SecretRef::new(id, SecretKind::ConnectionString))
                    .chain(reference)
                {
                    if self.secrets.delete(&reference).is_err() {
                        tracing::warn!("failed to delete a saved profile credential");
                    }
                }
                if let Some(dialog) = &mut self.connect_dialog {
                    *dialog = ConnectDialog::default();
                }
            }
        }
    }

    /// Validate the dialog input, persist the profile + secret, and return
    /// them. On failure the error is shown inside the dialog.
    fn save_profile(&mut self) -> Option<(NamespaceProfile, SecretString)> {
        let dialog = self.connect_dialog.as_ref()?;
        let previous = dialog.profile_snapshot.clone();
        let needs_saved_secret = match dialog.authentication {
            Authentication::Sas => dialog.connection_string.trim().is_empty(),
            Authentication::ServicePrincipal => dialog.client_secret.is_empty(),
            Authentication::Cli => false,
        };
        if needs_saved_secret
            && let Some(previous) = &previous
            && !self.check_saved_profile(previous)
        {
            return None;
        }
        let dialog = self.connect_dialog.as_ref()?;
        let profile_connection::PreparedProfile {
            profile,
            secret,
            newly_typed,
            sas_scope,
        } = match prepare_connection_profile(
            dialog,
            previous.as_ref(),
            self.secrets.as_ref(),
            &mut self.credentials,
        ) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.connect_dialog.as_mut()?.error = Some(error);
                return None;
            }
        };
        if !self.persist_profile(&profile, previous.as_ref(), newly_typed.then_some(&secret)) {
            return None;
        }
        let saved = self.config.profile(profile.id)?.clone();
        if saved.auth.secret_kind().is_some() {
            self.credentials.record(
                &saved,
                CredentialReadiness::available(&self.secrets.status()),
                sas_scope,
            );
        } else {
            self.credentials.remove(saved.id);
        }
        Some((saved, secret))
    }

    fn start_connect(&mut self, profile: NamespaceProfile, secret: SecretString) {
        self.start_connect_with_sign_in(profile, secret, false);
    }

    fn start_connect_with_sign_in(
        &mut self,
        profile: NamespaceProfile,
        secret: SecretString,
        sign_in: bool,
    ) {
        if self.open_entities.iter().any(|(target, tab)| {
            target.ns == profile.id
                && [&tab.main, &tab.dead_letter, &tab.transfer_dead_letter]
                    .into_iter()
                    .any(crate::state::MessagesView::blocks_reconnect)
        }) {
            self.toast(ToastKind::Error, "Wait for pending message operations and review any Receive and Delete warning before reconnecting.");
            return;
        }
        if sign_in {
            self.toast(ToastKind::Info, "Finish signing in in your browser.");
        }
        self.dashboard.count_samples.remove(&profile.id);
        self.dashboard.wants_subscriptions.remove(&profile.id);
        self.invalidate_connection_mutation_targets(profile.id);
        let endpoint = profile.endpoint.as_ref().map(AsRef::as_ref);
        for (entity, tab) in &mut self.open_entities {
            if entity.ns == profile.id {
                tab.sessions.release();
                tab.sessions.bind_state_endpoint(endpoint);
                tab.pending_info = None;
                tab.info = Loadable::NotLoaded;
                tab.freshness.on_reconnect();
                for view in [
                    &mut tab.main,
                    &mut tab.dead_letter,
                    &mut tab.transfer_dead_letter,
                ] {
                    view.reset_connection();
                }
            }
        }
        if let Some(endpoint) = endpoint {
            self.session_endpoints
                .insert(profile.id, endpoint.to_owned());
        } else {
            self.session_endpoints.remove(&profile.id);
        }
        let req = self.backend.next_request();
        // Replace any earlier attempt for this profile.
        self.pending_connect.retain(|p| p.profile_id != profile.id);
        self.pending_connect.push(PendingConnect {
            req,
            profile_id: profile.id,
            name: profile.name.clone(),
            environment: profile.environment,
        });
        // Show it as connecting in the tree immediately.
        if let Some(conn) = self.connection_mut(profile.id) {
            conn.name.clone_from(&profile.name);
            conn.environment = profile.environment;
            conn.info = None;
            conn.tree.clear();
        } else {
            self.connections.push(Connection::connecting(
                profile.id,
                profile.name.clone(),
                profile.environment,
            ));
        }
        self.apply_connection_order();
        tracing::info!("connecting to {}…", profile.name);
        self.log.observe_connection_mode(&profile);
        self.backend.send(if sign_in {
            Command::SignIn { req, profile }
        } else {
            Command::Connect {
                req,
                profile,
                secret,
            }
        });
    }

    fn import_legacy_profiles(&mut self) {
        let mut picker = rfd::FileDialog::new()
            .set_title("Select a namespaces config file")
            .add_filter("Config files", &["config", "xml"]);
        if let Some(appdata) = std::env::var_os("APPDATA") {
            picker = picker.set_directory(appdata);
        }
        let Some(path) = picker.pick_file() else {
            return;
        };

        let result = self.update_config(|config, secrets| {
            sift_core::legacy_import::import_from_file(&path, config, secrets)
        });
        match result {
            Ok(report) => {
                // The importer skips ambiguous names and stages the typed scope
                // before reporting a successful credential write.
                for name in report.imported.iter().chain(&report.updated) {
                    if let Some(profile) = self.config.profiles.iter().find(|p| &p.name == name) {
                        self.credentials.record(
                            profile,
                            CredentialReadiness::available(&self.secrets.status()),
                            profile.sas_credential_scope.clone(),
                        );
                    }
                }
                for warning in &report.warnings {
                    tracing::warn!("{warning}");
                }
                for (name, reason) in &report.skipped {
                    tracing::warn!("skipped '{name}': {reason}");
                }
                tracing::info!("imported legacy profiles: {report}");
                self.toast(ToastKind::Success, format!("Import finished: {report}"));
            }
            Err(e) => {
                tracing::error!("import failed: {e}");
                self.toast(ToastKind::Error, e.to_string());
            }
        }
    }

    fn export_namespace(&mut self, ns: NamespaceId) {
        if !self.connection(ns).is_some_and(Connection::can_manage) {
            self.explain_namespace_transfer_scope();
            return;
        }
        let default_name = self
            .connection(ns)
            .and_then(|c| c.info.as_ref())
            .map_or_else(
                || "sift-export.json".to_owned(),
                |info| format!("{}-export.json", info.name),
            );
        let Some(path) = rfd::FileDialog::new()
            .set_title("Export namespace entities")
            .add_filter("JSON", &["json"])
            .set_file_name(default_name)
            .save_file()
        else {
            return;
        };
        let req = self.backend.next_request();
        self.backend
            .send(Command::ExportNamespace { req, ns, path });
        self.toast(ToastKind::Info, "Exporting…");
    }

    fn import_namespace(&mut self, ns: NamespaceId, overwrite: bool) {
        self.open_namespace_import(ns, overwrite);
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))] // Test port supplies the file-picking result.
    fn pick_namespace_import_file(&self) -> Option<std::path::PathBuf> {
        #[cfg(test)]
        if let CommandPort::Fixture(fixture) = &self.backend {
            return fixture.pick_import_file();
        }
        rfd::FileDialog::new()
            .set_title("Import namespace entities")
            .add_filter("JSON", &["json"])
            .pick_file()
    }

    fn edit_triage_view(&mut self, ns: NamespaceId, source: MessageSource, edit: TriageViewEdit) {
        let active = match self.update_config::<_, ConfigError>(|config, _| {
            let profile = config
                .profile_mut(ns)
                .ok_or(TriageViewError::MissingProfile)?;
            Ok(profile.edit_triage_view(edit)?)
        }) {
            Ok(active) => active,
            Err(ConfigError::TriageView(error)) => {
                self.toast(ToastKind::Error, error.to_string());
                return;
            }
            Err(error) => {
                self.report_config_error(&error);
                return;
            }
        };
        if let Some(tab) = self
            .open_entities
            .get_mut(&ScopedEntity::new(ns, source.entity))
        {
            tab.view_mut(source.sub_queue).active_triage_view = active;
        }
    }

    fn update_config<T, E: From<ConfigError>>(
        &mut self,
        edit: impl FnOnce(&mut AppConfig, &dyn SecretStore) -> Result<T, E>,
    ) -> Result<T, E> {
        let journal = sift_core::secrets::CredentialJournal::new(self.secrets.as_ref());
        #[cfg(test)]
        if let CommandPort::Fixture(fixture) = &self.backend {
            if let Some(path) = fixture.config_path() {
                let (config, result) = journal.update_at(path, edit)?;
                self.config = config;
                return Ok(result);
            }
            let mut config = self.config.clone();
            let (result, proofs) = journal
                .edit(&mut config, |config, store| edit(config, store))
                .inspect_err(|_| assert!(journal.restore()))?;
            for proof in proofs {
                self.secrets.delete(&proof).expect("retire fixture proof");
            }
            self.config = config;
            return Ok(result);
        }
        let (config, result) = journal.update(edit)?;
        self.config = config;
        Ok(result)
    }

    fn open_settings_dialog(&mut self) {
        self.settings_dialog = Some(SettingsDialog::from_config(&self.config));
    }

    fn preview_appearance(&mut self, preference: ThemePreference) {
        let mut dialog = SettingsDialog::from_config(&self.config);
        dialog.appearance.set_preference(preference);
        self.settings_dialog = Some(dialog);
    }

    fn sync_theme(&mut self, ctx: &egui::Context) {
        let changed = if let Some(dialog) = &self.settings_dialog {
            dialog
                .appearance
                .sync(ctx, &mut self.theme_cache, &dialog.custom_themes)
        } else {
            let config = &self.config;
            self.theme_cache
                .sync(
                    ctx,
                    config.ui.theme,
                    &config.ui.dark_theme,
                    &config.ui.light_theme,
                    &config.custom_themes,
                    None,
                )
                .1
        };
        if changed {
            for scoped in &self.popped_out {
                ctx.request_repaint_of(Self::entity_viewport_id(scoped));
            }
        }
    }

    fn save_settings_dialog(&mut self, mut dialog: SettingsDialog) {
        let Some(validated) = dialog.build() else {
            self.settings_dialog = Some(dialog);
            return;
        };
        let old_peek_batch = self.config.ui.clamped_peek_batch();
        let old_retry = self.config.retry;
        let result = self.update_config::<_, ConfigError>(|config, _| {
            for theme in &dialog.pending_imports {
                upsert_custom_theme(&mut config.custom_themes, theme.clone())?;
            }
            config.ui = validated.ui;
            config.retry = validated.retry;
            Ok(())
        });
        match result {
            Ok(()) => {
                self.sync_default_peek_batch(old_peek_batch, self.config.ui.clamped_peek_batch());
                if self.config.retry != old_retry {
                    self.backend
                        .send(Command::UpdateRetryConfig(self.config.retry));
                }
                self.toast(ToastKind::Success, "Saved settings");
            }
            Err(error) => {
                dialog.error = Some(error.to_string());
                self.report_config_error(&error);
                self.settings_dialog = Some(dialog);
            }
        }
    }

    /// Update open entity views that still carry the previous default batch
    /// size without clobbering per-tab overrides or active saved triage views.
    fn sync_default_peek_batch(&mut self, old_batch: u32, new_batch: u32) {
        if old_batch == new_batch {
            return;
        }
        for tab in self.open_entities.values_mut() {
            if tab.main.fetch_count == old_batch && tab.main.active_triage_view.is_none() {
                tab.main.fetch_count = new_batch;
            }
            if tab.dead_letter.fetch_count == old_batch
                && tab.dead_letter.active_triage_view.is_none()
            {
                tab.dead_letter.fetch_count = new_batch;
            }
            if tab.sessions.fetch_count == old_batch {
                tab.sessions.fetch_count = new_batch;
            }
        }
    }

    fn persist_profile(
        &mut self,
        profile: &NamespaceProfile,
        previous: Option<&NamespaceProfile>,
        secret: Option<&SecretString>,
    ) -> bool {
        let mut saved = profile.clone();
        let old_reference = previous.and_then(NamespaceProfile::secret_ref);
        let replacing_principal_in_memory = secret.is_some()
            && matches!(saved.auth, AuthMethod::ServicePrincipal { .. })
            && old_reference.is_some_and(|reference| reference.kind == SecretKind::ClientSecret)
            && !self.secrets.status().is_persistent();
        if replacing_principal_in_memory
            && previous.is_some_and(|old| old.auth != saved.auth || old.cloud != saved.cloud)
        {
            if let Some(dialog) = &mut self.connect_dialog {
                dialog.error = Some("Restore the OS credential store before changing the identity of this saved service principal.".into());
            }
            return false;
        }
        // A temporary secret for the same principal can shadow its OS entry
        // in memory without losing the reference needed after restart.
        if saved.auth != AuthMethod::ConnectionString
            || previous.is_some_and(|old| old.sas_entity_is_topic != saved.sas_entity_is_topic)
        {
            saved.sas_credential_scope = None;
        }
        if secret.is_some()
            && !replacing_principal_in_memory
            && saved.auth != AuthMethod::ConnectionString
        {
            saved.mark_credential_changed();
        }
        let new_reference = saved.secret_ref();
        let result = self.update_config::<_, ConfigError>(|config, secrets| {
            if let Some(secret) = secret
                && saved.auth == AuthMethod::ConnectionString
            {
                config.check_profile_connection(saved.id, previous)?;
                let connection = sift_core::connection::NamespaceConnection::parse(secret.expose())
                    .map_err(|_| {
                        sift_core::secrets::SecretError::Store("Invalid SAS credential.".into())
                    })?;
                sift_core::secrets::stage_sas_credential_binding(&mut saved, &connection, secrets)?;
            }
            config.save_profile_connection(saved, previous)?;
            if let (Some(secret), Some(reference)) = (secret, new_reference) {
                secrets.set(&reference, secret).map_err(|error| {
                    if reference.kind == SecretKind::ClientSecret {
                        sift_core::secrets::SecretError::Store(
                            "The active secure store rejected the client secret.".into(),
                        )
                    } else {
                        error
                    }
                })?;
            }
            Ok(())
        });
        if let Err(error) = result {
            if matches!(error, ConfigError::ProfileChanged)
                && let Ok(config) = self.read_latest_config()
            {
                self.reload_profile_dialog(config, profile.id);
            }
            if let Some(dialog) = &mut self.connect_dialog {
                dialog.error = Some(error.to_string());
            }
            return false;
        }
        if let Some(old) = old_reference
            && old.kind == SecretKind::ClientSecret
            && Some(old) != new_reference
            && self.secrets.delete(&old).is_err()
        {
            tracing::warn!("failed to delete a prior service principal credential");
        }
        if let Some(dialog) = &mut self.connect_dialog {
            dialog.selected = Some(profile.id);
            dialog.profile_snapshot = self.config.profile(profile.id).cloned();
            profile.name.clone_into(&mut dialog.name);
            dialog.connection_string.clear();
            dialog.client_secret.clear();
            dialog.error = None;
        }
        true
    }

    fn check_saved_profile(&mut self, previous: &NamespaceProfile) -> bool {
        let result = match self.read_latest_config() {
            Ok(config) => match config.check_profile_connection(previous.id, Some(previous)) {
                Ok(()) => return true,
                Err(error) => {
                    self.reload_profile_dialog(config, previous.id);
                    error
                }
            },
            Err(error) => error,
        };
        if let Some(dialog) = &mut self.connect_dialog {
            dialog.error = Some(result.to_string());
        }
        false
    }

    #[cfg_attr(not(test), allow(clippy::unused_self))] // UI tests read from the in-memory fixture.
    fn read_latest_config(&self) -> Result<AppConfig, ConfigError> {
        #[cfg(test)]
        if let CommandPort::Fixture(fixture) = &self.backend {
            if let Some(path) = fixture.config_path() {
                return AppConfig::load_from(path);
            }
            return Ok(self.config.clone());
        }
        AppConfig::load()
    }

    fn reload_profile_dialog(&mut self, config: AppConfig, id: NamespaceId) {
        // Stale inputs must not be used on a subsequent Connect click.
        self.connect_dialog = Some(
            config
                .profile(id)
                .map_or_else(ConnectDialog::default, ConnectDialog::from_profile),
        );
        self.config = config;
    }

    fn report_config_error(&mut self, error: &ConfigError) {
        self.log.record_error(ErrorCategory::Configuration, None);
        tracing::error!("failed to save config: {error}");
        self.toast(ToastKind::Error, format!("Failed to save config: {error}"));
    }

    fn toast(&mut self, kind: ToastKind, text: impl Into<egui::WidgetText>) {
        self.toasts.add(Toast {
            kind,
            text: text.into(),
            options: ToastOptions::default()
                .duration_in_seconds(4.0)
                .show_progress(true),
            ..Default::default()
        });
    }

    // ---- layout ----------------------------------------------------------

    fn menu_bar(&mut self, ui: &mut egui::Ui, actions: &mut Vec<AppAction>) {
        // Snapshot connected namespaces so the menu closures don't borrow
        // `self.connections` while we also touch other `self` fields.
        let conns: Vec<(NamespaceId, String)> = self
            .connections
            .iter()
            .filter(|c| c.is_connected())
            .map(|c| (c.profile_id, c.name.clone()))
            .collect();
        let manageable: Vec<_> = conns
            .iter()
            .filter(|(ns, _)| self.can_manage(*ns))
            .collect();
        let any_connected = !manageable.is_empty();

        egui::MenuBar::new().ui(ui, |ui| {
            self.file_menu(ui, &conns, &manageable, actions);
            let palette_shortcut = ui.ctx().format_shortcut(&COMMAND_PALETTE_SHORTCUT);
            let palette_enabled = !self.has_blocking_modal();
            self.view_menu(
                ui,
                any_connected,
                &palette_shortcut,
                palette_enabled,
                actions,
            );
            ui.menu_button("Help", |ui| {
                if ui.button("About sift").clicked() {
                    self.about_open = true;
                    ui.close();
                }
            });
            if self.send_dialog.is_none()
                && self.parked_send_draft.is_some()
                && ui.button("Reopen send draft").clicked()
            {
                self.send_dialog = self.parked_send_draft.take();
            }
            self.palette_menu_trigger(ui, &palette_shortcut, palette_enabled);
        });
    }

    fn file_menu(
        &mut self,
        ui: &mut egui::Ui,
        conns: &[(NamespaceId, String)],
        manageable: &[&(NamespaceId, String)],
        actions: &mut Vec<AppAction>,
    ) {
        ui.menu_button("File", |ui| {
            if ui.button("Connect…").clicked() {
                actions.push(AppAction::OpenConnectDialog);
                ui.close();
            }
            ui.menu_button("Disconnect", |ui| {
                if conns.is_empty() {
                    ui.label(egui::RichText::new("no connections").weak());
                }
                for (ns, name) in conns {
                    if ui.button(name).clicked() {
                        actions.push(AppAction::Disconnect(*ns));
                        ui.close();
                    }
                }
            });
            ui.separator();
            ui.menu_button("Advanced bulk job", |ui| {
                if conns.is_empty() {
                    ui.weak("Connect a saved profile first");
                }
                for (ns, name) in conns {
                    if ui.button(name).clicked() {
                        self.open_bulk(*ns);
                        ui.close();
                    }
                }
            });
            ui.menu_button("Export entities", |ui| {
                if manageable.is_empty() {
                    ui.weak("No connections with management access");
                }
                for (ns, name) in manageable {
                    if ui.button(name).clicked() {
                        actions.push(AppAction::ExportNamespace(*ns));
                        ui.close();
                    }
                }
            });
            ui.menu_button("Import entities", |ui| {
                if manageable.is_empty() {
                    ui.weak("No connections with management access");
                }
                for (ns, name) in manageable {
                    ui.menu_button(name, |ui| {
                        if ui.button("Create missing only").clicked() {
                            actions.push(AppAction::ImportNamespace {
                                ns: *ns,
                                overwrite: false,
                            });
                            ui.close();
                        }
                        if ui.button("Create and overwrite").clicked() {
                            actions.push(AppAction::ImportNamespace {
                                ns: *ns,
                                overwrite: true,
                            });
                            ui.close();
                        }
                    });
                }
            });
            ui.separator();
            if ui.button("Import legacy profiles…").clicked() {
                actions.push(AppAction::ImportLegacyProfiles);
                ui.close();
            }
            ui.separator();
            let settings_shortcut = ui.ctx().format_shortcut(&SETTINGS_SHORTCUT);
            if ui
                .add_enabled(
                    !self.has_blocking_modal(),
                    egui::Button::new("Settings…").shortcut_text(settings_shortcut),
                )
                .clicked()
            {
                self.open_settings_dialog();
                ui.close();
            }
            ui.separator();
            if ui.button("Exit").clicked() {
                if !self.defer_close_for_replay() {
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
                ui.close();
            }
        });
    }

    fn view_menu(
        &mut self,
        ui: &mut egui::Ui,
        any_connected: bool,
        palette_shortcut: &str,
        palette_enabled: bool,
        actions: &mut Vec<AppAction>,
    ) {
        ui.menu_button("View", |ui| {
            if ui
                .add_enabled(
                    palette_enabled,
                    egui::Button::new("Command palette…").shortcut_text(palette_shortcut),
                )
                .clicked()
            {
                self.open_command_palette(ui.ctx());
                ui.close();
            }
            ui.separator();
            if ui
                .add_enabled(any_connected, egui::Button::new("Dashboard"))
                .clicked()
            {
                actions.push(AppAction::OpenDashboard);
                ui.close();
            }
            self.search_menu(ui);
            if ui.button("Open saved investigation…").clicked() {
                self.open_saved();
                ui.close();
            }
            if ui.button("Investigate dead letters…").clicked() {
                actions.push(AppAction::InvestigateDeadLetters);
                ui.close();
            }
            if ui.checkbox(&mut self.log_visible, "Log panel").clicked() {
                ui.close();
            }
            ui.separator();
            ui.menu_button("Theme", |ui| {
                let current = self.config.ui.theme;
                for pref in ThemePreference::ALL {
                    let label = format!("{} {}", icon(theme_icon(pref)), pref.label());
                    if ui.radio(current == pref, label).clicked() {
                        self.preview_appearance(pref);
                        ui.close();
                    }
                }
            });
        });
    }

    fn palette_menu_trigger(
        &mut self,
        ui: &mut egui::Ui,
        palette_shortcut: &str,
        palette_enabled: bool,
    ) {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let button = egui::Button::new(
                egui::RichText::new(format!("{} Command palette", icon(Icon::Search))).weak(),
            )
            .shortcut_text(palette_shortcut)
            .frame(false);
            if ui
                .add_enabled(palette_enabled, button)
                .on_hover_text(format!(
                    "Jump to tab, entity, view, or action ({palette_shortcut})"
                ))
                .clicked()
            {
                self.open_command_palette(ui.ctx());
            }
        });
    }

    fn status_bar(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let connected: Vec<&str> = self
                .connections
                .iter()
                .filter(|c| c.is_connected())
                .map(|c| c.name.as_str())
                .collect();
            let connecting = self.connections.iter().any(|c| !c.is_connected());
            let status = if connected.is_empty() {
                if connecting {
                    "Connecting…".to_owned()
                } else {
                    "Disconnected".to_owned()
                }
            } else {
                format!("Connected: {}", connected.join(", "))
            };
            ui.label(status);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "secrets: {} · v{}",
                        self.secrets.backend_name(),
                        env!("CARGO_PKG_VERSION")
                    ))
                    .weak(),
                );
            });
        });
    }

    /// Validate and dispatch a send/schedule from the dialog. Returns the
    /// dialog to keep it open when validation fails, or `None` when it should
    /// close after a successful submit.
    fn submit_send_dialog(&mut self, mut dialog: SendDialog) -> SendDialog {
        if !self.is_connected(dialog.ns) {
            dialog.error = Some("Reconnect to the draft’s namespace before sending.".into());
            return dialog;
        }
        dialog.sync_profile(self.connection(dialog.ns));
        let target = dialog.send_target();
        if !self
            .connection(dialog.ns)
            .is_some_and(|conn| conn.allows_entity(&target))
        {
            dialog.error = Some(
                "The draft targets an entity outside this connection’s messaging scope.".into(),
            );
            return dialog;
        }
        let schedule = match dialog.schedule_minutes() {
            Ok(schedule) => schedule,
            Err(e) => {
                dialog.error = Some(e);
                return dialog;
            }
        };
        let Some(messages) = dialog.build() else {
            return dialog; // validation error shown inline
        };
        let ns = dialog.ns;
        let req = self.backend.next_request();
        let command = match schedule {
            Some(minutes) => {
                let Some(enqueue_at) = minutes.checked_mul(60).and_then(|seconds| {
                    time::OffsetDateTime::now_utc().checked_add(time::Duration::seconds(seconds))
                }) else {
                    dialog.error = Some("Schedule delay is out of range.".into());
                    return dialog;
                };
                Command::ScheduleMessages {
                    req,
                    ns,
                    target,
                    messages,
                    enqueue_at,
                }
            }
            None => Command::SendMessages {
                req,
                ns,
                target,
                messages,
            },
        };
        if self.backend.try_send(command) {
            self.pending_send = Some(req);
        } else {
            dialog.error =
                Some("The backend is unavailable; the message was not submitted.".into());
        }
        dialog
    }

    /// Arm the next auto-refresh tick from the current cadence.
    fn schedule_dashboard_refresh(&mut self) {
        self.dashboard.next_refresh = self
            .dashboard
            .auto_refresh
            .interval()
            .map(|d| std::time::Instant::now() + d);
    }

    /// Handle keyboard shortcuts and time-based work (filter debounce,
    /// dashboard auto-refresh) at the top of each frame.
    fn tick(&mut self, ctx: &egui::Context, actions: &mut Vec<AppAction>) {
        if self.has_blocking_modal() {
            if self.command_palette.is_open() {
                self.command_palette.close();
            }
        } else if command_palette::consume_shortcut(ctx) {
            if self.command_palette.is_open() {
                self.command_palette.dismiss(ctx);
            } else {
                self.open_command_palette(ctx);
            }
        } else if ctx.input_mut(|i| i.consume_shortcut(&SETTINGS_SHORTCUT)) {
            self.command_palette.close();
            self.open_settings_dialog();
        } else if !self.command_palette.is_open()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F))
        {
            self.filter.focus_requested = true;
        }
        let dashboard_open = self.dock.find_tab(&TabId::Dashboard).is_some();
        if dashboard_open && self.dashboard.auto_refresh != AutoRefresh::Off {
            let now = std::time::Instant::now();
            match self.dashboard.next_refresh {
                Some(at) if now >= at => actions.push(AppAction::RefreshDashboard),
                Some(at) => ctx.request_repaint_after(at.saturating_duration_since(now)),
                None => self.schedule_dashboard_refresh(),
            }
        }

        self.tick_entity_freshness(ctx, actions);
    }

    fn visible_entities(&self) -> Vec<ScopedEntity> {
        let mut visible = Vec::new();
        for surface in self.dock.iter_surfaces() {
            for node in surface.iter_nodes() {
                if let egui_dock::Node::Leaf(leaf) = node
                    && let Some(TabId::Entity(scoped)) = leaf.tabs.get(leaf.active.0)
                    && !visible.contains(scoped)
                {
                    visible.push(scoped.clone());
                }
            }
        }
        for scoped in &self.popped_out {
            if !visible.contains(scoped) {
                visible.push(scoped.clone());
            }
        }
        visible
    }

    fn tick_entity_freshness(&mut self, ctx: &egui::Context, actions: &mut Vec<AppAction>) {
        let now = ctx.input(|input| input.time);
        let mut soonest_repaint: Option<std::time::Duration> = None;
        for scoped in self.visible_entities() {
            if !freshness::supports_count_freshness(&scoped.path) || !self.is_connected(scoped.ns) {
                continue;
            }
            let Some(tab) = self.open_entities.get_mut(&scoped) else {
                continue;
            };
            match tab.freshness.tick(now, tab.pending_info.is_some()) {
                freshness::TickOutcome::RefreshNow => {
                    actions.push(AppAction::RefreshEntity(scoped));
                    ctx.request_repaint();
                }
                freshness::TickOutcome::Wait(delay) => {
                    soonest_repaint = Some(soonest_repaint.map_or(delay, |best| best.min(delay)));
                }
                freshness::TickOutcome::Idle => {}
            }
        }
        if let Some(delay) = soonest_repaint {
            ctx.request_repaint_after(delay);
        }
    }

    fn operations_strip(&self, ui: &mut egui::Ui, actions: &mut Vec<AppAction>) {
        for running in &self.running_ops {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!(
                    "{} '{}' — {} message(s)",
                    running.kind.verb(),
                    running.target,
                    running.done
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Cancel").clicked() {
                        actions.push(AppAction::CancelOp(running.op));
                    }
                });
            });
        }
    }

    fn about_window(&mut self, ctx: &egui::Context) {
        let mut open = self.about_open;
        egui::Window::new("About sift")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(format!("sift v{}", env!("CARGO_PKG_VERSION")));
                ui.label("A cross-platform Azure Service Bus explorer.");
                ui.label(egui::RichText::new("Built with Rust and egui.").weak());
            });
        self.about_open = open;
    }

    fn show_dialogs(&mut self, ctx: &egui::Context) {
        self.show_archive(ctx);
        self.show_investigation(ctx);
        self.show_search(ctx);
        self.show_saved(ctx);
        self.update_batch_files(ctx);
        if let Some(mut dialog) = self.connect_dialog.take() {
            let action = connect_dialog::show(
                ctx,
                &mut dialog,
                &self.config,
                &self.connections,
                &self.credentials,
                &self.secrets.status(),
            );
            self.connect_dialog = Some(dialog);
            if let Some(action) = action {
                self.run_dialog_action(action);
            }
        }

        if let Some(mut dialog) = self.create_dialog.take() {
            match dialogs::show_create(ctx, &mut dialog) {
                Some(CreateAction::Create) => match dialog.build() {
                    Some(desc) => {
                        let req = self.backend.next_request();
                        self.backend.send(Command::CreateEntity {
                            req,
                            ns: dialog.ns,
                            desc,
                        });
                    }
                    None => self.create_dialog = Some(dialog), // validation error shown inline
                },
                Some(CreateAction::Close) => {}
                None => self.create_dialog = Some(dialog),
            }
        }

        if self.confirm.is_none()
            && let Some(mut dialog) = self.edit_dialog.take()
        {
            let environment = self.environment(dialog.ns);
            let target = self
                .connection(dialog.ns)
                .filter(|c| c.can_manage())
                .and_then(|connection| {
                    connection
                        .info
                        .as_ref()
                        .map(|info| format!("{} ({})", connection.name, info.name))
                });
            match edit_dialog::show(ctx, &mut dialog, environment, target.as_deref()) {
                Some(EditAction::Save) => self.save_entity_edit(dialog),
                Some(EditAction::RefreshRule) => self.refresh_edited_rule(dialog),
                Some(EditAction::Close) => {}
                None => self.edit_dialog = Some(dialog),
            }
        }

        self.show_send_composer(ctx);
        self.show_bulk(ctx);

        if let Some(mut dialog) = self.confirm.take() {
            match dialogs::show_confirm(ctx, &mut dialog) {
                Some(ConfirmAction::Confirm) => self.execute_confirmed_action(dialog.action),
                Some(ConfirmAction::Close) => {}
                None => self.confirm = Some(dialog),
            }
        }
        self.show_replay_route(ctx);
        self.show_replay_report(ctx);
        self.show_batch_send(ctx);
        self.show_namespace_import(ctx);

        self.show_settings(ctx);
        if self.about_open {
            self.about_window(ctx);
        }
    }

    fn show_settings(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.settings_dialog.take() else {
            return;
        };
        match settings_dialog::show(
            ctx,
            &mut dialog,
            &self.secrets.status(),
            &self.config.custom_themes,
        ) {
            Some(SettingsAction::Save) => {
                self.save_settings_dialog(dialog);
                return;
            }
            Some(SettingsAction::Close) => return,
            Some(SettingsAction::ResetDefaults) => {
                dialog.reset_defaults();
                dialog.custom_themes.clone_from(&self.config.custom_themes);
                dialog.pending_imports.clear();
            }
            Some(SettingsAction::ImportTheme) => {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Sift theme JSON", &["json"])
                    .pick_file()
                    && let Err(error) =
                        load_custom_theme_file(&path).and_then(|theme| dialog.stage_import(theme))
                {
                    dialog.error = Some(error.to_string());
                }
            }
            Some(SettingsAction::ExportTheme) => {
                let mode = dialog.appearance.mode(ctx);
                let theme = resolve_theme_for_mode(
                    mode,
                    dialog.appearance.choices.theme_id_for(mode),
                    &dialog.custom_themes,
                )
                .theme;
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Sift theme JSON", &["json"])
                    .set_file_name(format!("{}.json", theme.id))
                    .save_file()
                {
                    dialog.error = save_theme_export_file(&path, &theme)
                        .err()
                        .map(|e| e.to_string());
                }
            }
            None => {}
        }
        self.settings_dialog = Some(dialog);
    }

    fn show_send_composer(&mut self, ctx: &egui::Context) {
        if self.pending_send.is_some() || self.confirm.is_some() {
            return;
        }
        let Some(mut dialog) = self.send_dialog.take() else {
            return;
        };
        let environment = self.environment(dialog.ns);
        dialog.sync_profile(self.connection(dialog.ns));
        match send_dialog::show(ctx, &mut dialog, environment) {
            Some(SendAction::Send) => dialog = self.submit_send_dialog(dialog),
            Some(SendAction::LoadBatch) => self.open_batch_file(ctx, &mut dialog),
            Some(SendAction::ReviewBatch) => {
                if let Some(action) = batch_messages::review_batch(&dialog) {
                    self.request_confirmation(action);
                }
            }
            Some(SendAction::LoadPayload) => message_files::load_payload(&mut dialog),
            Some(SendAction::LoadTemplate) => message_files::load_template(&mut dialog),
            Some(SendAction::SaveTemplate) => {
                match message_files::save_composed_template(&mut dialog) {
                    Ok(true) => self.toast(ToastKind::Success, "Saved message template"),
                    Ok(false) => {}
                    Err(error) => dialog.error = Some(error),
                }
            }
            Some(SendAction::SetAside) => {
                self.parked_send_draft = Some(dialog);
                return;
            }
            Some(SendAction::ReopenDraft) => {
                self.send_dialog = self.parked_send_draft.take();
                return;
            }
            Some(SendAction::Close) => return,
            None => {}
        }
        self.send_dialog = Some(dialog);
    }

    /// Render each detached entity as its own OS window via an immediate
    /// viewport, so it can borrow app state directly. A native close removes
    /// the window (the entity stays cached and can be reopened from the tree).
    fn show_popped_out(&mut self, ctx: &egui::Context, actions: &mut Vec<AppAction>) {
        let popped = std::mem::take(&mut self.popped_out);
        let connections = &self.connections;
        let entities = &mut self.open_entities;
        let config = &self.config;
        let confirming_namespace = self
            .confirm
            .as_ref()
            .map(|dialog| dialog.action.namespace());
        let mut still_open = Vec::with_capacity(popped.len());

        for scoped in popped {
            let viewport_id = Self::entity_viewport_id(&scoped);
            let builder = egui::ViewportBuilder::default()
                .with_title(format!("sift — {}", scoped.path.name()))
                .with_inner_size([900.0, 640.0]);

            let closed = ctx.show_viewport_immediate(viewport_id, builder, |ui, _class| {
                let confirmation_pending = confirming_namespace == Some(scoped.ns);
                // eframe clears immediate viewports without calling App::clear_color.
                egui::CentralPanel::no_frame()
                    .frame(egui::Frame::NONE.fill(ui.visuals().panel_fill))
                    .show(ui, |ui| {
                        if confirmation_pending {
                            ui.colored_label(
                                ui.visuals().warn_fg_color,
                                "Confirm or cancel this action in the main Sift window.",
                            );
                        }
                        ui.add_enabled_ui(!confirmation_pending, |ui| {
                            tabs::render_entity(
                                ui,
                                connections,
                                entities,
                                config,
                                &scoped,
                                true,
                                actions,
                            );
                        });
                    });
                ui.input(|i| i.viewport().close_requested())
            });
            if closed {
                if let Some(tab) = entities.get_mut(&scoped) {
                    tab.freshness.disable_auto_refresh();
                }
                actions.push(AppAction::ReleaseSession {
                    ns: scoped.ns,
                    source: MessageSource::main(scoped.path),
                });
            } else {
                still_open.push(scoped);
            }
        }
        self.popped_out = still_open;
    }
}

/// Mirror a freshly polled entity's counts back into the loaded namespace tree
/// so the tree sidebar and dashboard stay consistent with the focused entity.
fn sync_tree_entity_info(connections: &mut [Connection], ns: NamespaceId, info: &EntityInfo) {
    let Some(connection) = connections.iter_mut().find(|conn| conn.profile_id == ns) else {
        return;
    };
    match info {
        EntityInfo::Queue(updated) => {
            if let Loadable::Loaded(queues) = &mut connection.tree.queues
                && let Some(existing) = queues
                    .iter_mut()
                    .find(|queue| queue.properties.name == updated.properties.name)
            {
                *existing = updated.clone();
            }
        }
        EntityInfo::Subscription(updated) => {
            if let Some(Loadable::Loaded(subs)) = connection
                .tree
                .subscriptions
                .get_mut(&updated.properties.topic)
                && let Some(existing) = subs
                    .iter_mut()
                    .find(|sub| sub.properties.name == updated.properties.name)
            {
                *existing = updated.clone();
            }
        }
        EntityInfo::Topic(_) | EntityInfo::Rule(_) => {}
    }
}

/// Extract the user-settable description from a full entity snapshot.
fn description_of(info: &EntityInfo) -> EntityDescription {
    match info {
        EntityInfo::Queue(q) => EntityDescription::Queue(q.properties.clone()),
        EntityInfo::Topic(t) => EntityDescription::Topic(t.properties.clone()),
        EntityInfo::Subscription(s) => EntityDescription::Subscription(s.properties.clone()),
        EntityInfo::Rule(r) => EntityDescription::Rule(r.properties.clone()),
    }
}

fn load_result<T>(
    result: Result<T, sift_backend::BackendError>,
    toasts: &mut Toasts,
) -> Loadable<T> {
    match result {
        Ok(value) => Loadable::Loaded(value),
        Err(e) => {
            toasts.add(Toast {
                kind: ToastKind::Error,
                text: e.message.clone().into(),
                options: ToastOptions::default()
                    .duration_in_seconds(4.0)
                    .show_progress(true),
                ..Default::default()
            });
            Loadable::Failed(e.message)
        }
    }
}

impl Drop for SiftApp {
    fn drop(&mut self) {
        self.backend.send(Command::Shutdown);
        // The window is already closing. Give receiver detach/lock release
        // time to finish before the process exits, with a bounded wait if a
        // broker operation is unresponsive.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
            match self.evt_rx.recv_timeout(remaining) {
                Ok(_) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => break,
            }
        }
        tracing::warn!("backend cleanup did not finish before the shutdown deadline");
    }
}

impl eframe::App for SiftApp {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.run_logic(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.render_frame(ui);
    }
}

impl SiftApp {
    fn defer_close_for_replay(&mut self) -> bool {
        if let Some(pending) = &self.pending_replay {
            self.backend.send(Command::CancelOp(pending.op));
            self.toast(
                ToastKind::Info,
                "Stopping after the current delivery. Review the replay report before closing.",
            );
            true
        } else {
            self.replay_report.is_some()
        }
    }

    fn run_logic(&mut self, ctx: &egui::Context) {
        self.sync_theme(ctx);
        let now = ctx.input(|input| input.time);
        self.drain_events(now);
        if self.dashboard_landing_pending
            && self.connections.iter().any(Connection::can_manage)
            && !self.has_blocking_modal()
            && !self.command_palette.is_open()
        {
            self.dashboard_landing_pending = false;
            if self.active_dock_tab() == Some(TabId::Welcome) {
                // Landing only changes the view. Explicit Refresh loads counts
                // that are not already in the namespace tree.
                self.show_dashboard_tab();
            }
        }
        if ctx.input(|input| input.viewport().close_requested()) {
            let batch_pending = self.defer_close_for_batch_send();
            let replay_pending = self.defer_close_for_replay();
            let archive_pending = self.archive.as_ref().is_some_and(archive::Dialog::cancel);
            let scan_pending = self
                .investigation
                .as_ref()
                .is_some_and(investigation::Dialog::cancel);
            let search_pending = self.search.as_ref().is_some_and(search::Dialog::cancel);
            let jobs_pending =
                archive_pending || scan_pending || search_pending || self.bulk.is_some();
            if batch_pending || replay_pending || jobs_pending {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }
    }

    fn render_frame(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let mut actions: Vec<AppAction> = Vec::new();
        self.tick(&ctx, &mut actions);

        egui::Panel::top("menubar").show(ui, |ui| {
            self.menu_bar(ui, &mut actions);
        });
        egui::Panel::bottom("statusbar").show(ui, |ui| {
            self.status_bar(ui);
        });
        if !self.running_ops.is_empty() {
            egui::Panel::bottom("operations").show(ui, |ui| {
                self.operations_strip(ui, &mut actions);
            });
        }
        if self.log_visible {
            egui::Panel::bottom("log")
                .resizable(true)
                .default_size(140.0)
                .min_size(60.0)
                .show(ui, |ui| {
                    self.log_panel.show(ui, &self.log);
                });
        }
        egui::Panel::left("tree")
            .resizable(true)
            .default_size(280.0)
            .size_range(180.0..=600.0)
            .show(ui, |ui| {
                tree_panel::show(ui, &self.connections, &mut self.filter, &mut actions);
            });

        // The dock fills the remaining central space.
        let active_theme = theme::current(&ctx);
        let mut viewer = TabViewerCtx {
            connections: &self.connections,
            palette: active_theme.palette(),
            dashboard: &mut self.dashboard,
            entities: &mut self.open_entities,
            config: &self.config,
            credentials: Some(&self.credentials),
            actions: &mut actions,
        };
        DockArea::new(&mut self.dock)
            .style(active_theme.dock_style.clone())
            .show_inside(ui, &mut viewer);
        let active_tab = self.active_dock_tab();
        self.command_palette
            .sync_active_tab(active_tab.as_ref(), &self.open_entities);

        self.show_popped_out(&ctx, &mut actions);
        let already_confirming = self.confirm.is_some() || self.route_dialog.is_some();
        self.show_dialogs(&ctx);

        for action in actions {
            match action {
                AppAction::OpenEntityPage { scoped, page } => {
                    self.open_or_focus_entity(&ctx, &scoped, Some(page));
                }
                other => self.run_action(other),
            }
        }
        self.show_command_palette(&ctx);
        self.log_panel.show_dialog(&ctx, &self.log);
        if !already_confirming && (self.confirm.is_some() || self.route_dialog.is_some()) {
            // The shared modal lives in the main window even when a mutation
            // was requested from a detached entity window.
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        self.toasts.show(ui);
        self.sync_theme(&ctx);
    }

    fn open_command_palette(&mut self, ctx: &egui::Context) {
        self.command_palette.open_from(ctx);
    }

    fn has_blocking_modal(&self) -> bool {
        self.confirm.is_some()
            || self.log_panel.has_dialog()
            || self.namespace_import.is_some()
            || self.connect_dialog.is_some()
            || self.create_dialog.is_some()
            || self.edit_dialog.is_some()
            || self.send_dialog.is_some()
            || self.bulk.is_some()
            || self.batch_messages.blocks_close()
            || self.replay_report.is_some()
            || self.route_dialog.is_some()
            || self.settings_dialog.is_some()
    }

    fn entity_viewport_id(scoped: &ScopedEntity) -> egui::ViewportId {
        egui::ViewportId::from_hash_of(("sift-entity-window", scoped))
    }

    fn set_entity_page(&mut self, scoped: &ScopedEntity, page: EntityPage) {
        let effective = if matches!(
            scoped.path,
            EntityPath::Queue(_) | EntityPath::Subscription { .. }
        ) {
            page
        } else {
            EntityPage::Overview
        };
        let previous = {
            let tab = self.tab_state(scoped);
            let prev = tab.page;
            tab.page = effective;
            prev
        };
        if previous == EntityPage::Sessions && effective != EntityPage::Sessions {
            self.run_action(AppAction::ReleaseSession {
                ns: scoped.ns,
                source: MessageSource::main(scoped.path.clone()),
            });
        }
    }

    fn focus_popped_entity(&mut self, ctx: &egui::Context, scoped: &ScopedEntity) {
        let viewport_id = Self::entity_viewport_id(scoped);
        ctx.send_viewport_cmd_to(viewport_id, egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd_to(viewport_id, egui::ViewportCommand::Focus);
        ctx.move_to_top(egui::LayerId::new(
            egui::Order::Middle,
            egui::Id::new(viewport_id),
        ));
        let page = self.tab_state(scoped).page;
        self.command_palette.record_popped_focus(scoped, page);
    }

    fn active_dock_tab(&mut self) -> Option<TabId> {
        if let Some((_, tab)) = self.dock.find_active_focused() {
            return Some(tab.clone());
        }
        self.dock
            .iter_leaves()
            .find_map(|(_, leaf)| leaf.tabs.get(leaf.active.0).cloned())
    }

    fn show_command_palette(&mut self, ctx: &egui::Context) {
        if self.has_blocking_modal() {
            if self.command_palette.is_open() {
                self.command_palette.close();
            }
            return;
        }
        if !self.command_palette.is_open() {
            return;
        }
        let active_tab = self.active_dock_tab();
        let active_entity = match &active_tab {
            Some(TabId::Entity(scoped)) => Some(scoped.clone()),
            _ => self
                .command_palette
                .last_popped_entity()
                .filter(|scoped| self.popped_out.contains(scoped))
                .cloned(),
        };
        let palette_ctx = PaletteContext {
            config: &self.config,
            connections: &self.connections,
            dock: &self.dock,
            popped_out: &self.popped_out,
            open_entities: &self.open_entities,
            active_tab,
            active_entity,
        };
        if let Some(command) = command_palette::show(
            ctx,
            &mut self.command_palette,
            &palette_ctx,
            PaletteSurface::Desktop,
        ) {
            self.run_palette_command(ctx, command);
            ctx.request_repaint();
        }
    }

    fn open_or_focus_entity(
        &mut self,
        ctx: &egui::Context,
        scoped: &ScopedEntity,
        page: Option<EntityPage>,
    ) {
        if self.popped_out.contains(scoped) {
            if let Some(page) = page {
                self.set_entity_page(scoped, page);
            }
            self.focus_popped_entity(ctx, scoped);
        } else {
            self.open_entity_tab(scoped);
            if let Some(page) = page {
                self.set_entity_page(scoped, page);
            }
            let current_page = self.tab_state(scoped).page;
            self.command_palette
                .record_entity_visit(scoped, current_page);
        }
    }

    fn run_palette_command(&mut self, ctx: &egui::Context, command: PaletteCommand) {
        match command {
            PaletteCommand::FocusTab(OpenTabTarget::Docked(tab)) => {
                if let Some(location) = self.dock.find_tab(&tab) {
                    if let Err(e) = self.dock.set_active_tab(location) {
                        tracing::debug!("could not focus tab: {e:?}");
                    } else {
                        self.dock.set_focused_node_and_surface(location.node_path());
                    }
                    let page = match &tab {
                        TabId::Entity(scoped) => self.open_entities.get(scoped).map(|s| s.page),
                        TabId::Welcome | TabId::Dashboard => None,
                    };
                    self.command_palette.record_tab_visit(&tab, page);
                }
            }
            PaletteCommand::FocusTab(OpenTabTarget::PoppedOut(scoped)) => {
                if self.popped_out.contains(&scoped) {
                    self.focus_popped_entity(ctx, &scoped);
                } else if self.is_connected(scoped.ns) {
                    self.open_entity_tab(&scoped);
                }
            }
            PaletteCommand::OpenEntity { scoped, page } => {
                if self.is_connected(scoped.ns) {
                    self.open_or_focus_entity(ctx, &scoped, page);
                }
            }
            PaletteCommand::OpenDashboard => {
                if self.connections.iter().any(Connection::can_manage) {
                    self.run_action(AppAction::OpenDashboard);
                }
            }
            PaletteCommand::OpenConnectDialog => {
                self.run_action(AppAction::OpenConnectDialog);
            }
            PaletteCommand::PeekMessages { ns, source } => {
                if !self.is_connected(ns) {
                    return;
                }
                let scoped = ScopedEntity::new(ns, source.entity.clone());
                let target_page = EntityPage::for_message_sub_queue(source.sub_queue);
                self.open_or_focus_entity(ctx, &scoped, Some(target_page));
                let (busy, fetch_count) = {
                    let view = self.tab_state(&scoped).view_mut(source.sub_queue);
                    (
                        view.replay_pending || view.loading || view.lock_operation_pending(),
                        view.fetch_count,
                    )
                };
                if busy {
                    self.toast(
                        ToastKind::Info,
                        "Wait for the active message operation to finish before peeking.",
                    );
                    return;
                }
                self.run_action(AppAction::PeekMessages {
                    ns,
                    source,
                    from_seq: None,
                    count: fetch_count,
                });
            }
            PaletteCommand::ComposeMessage { ns, target } => {
                if self.is_connected(ns) {
                    self.run_action(AppAction::OpenSendDialog {
                        ns,
                        target,
                        prefill: None,
                    });
                }
            }
            PaletteCommand::ApplySavedTriageView { ns, view_id } => {
                self.apply_saved_triage_view(ctx, ns, view_id);
            }
            PaletteCommand::RefreshEntities { ns } => {
                self.refresh_palette_entities(ns);
            }
            PaletteCommand::OpenSettings => {
                self.open_settings_dialog();
            }
            PaletteCommand::SetTheme(theme) => {
                self.preview_appearance(theme);
            }
            PaletteCommand::SetThemePreset { mode, id } => {
                let mut settings = SettingsDialog::from_config(&self.config);
                settings.appearance.preview_preset(mode, id);
                self.settings_dialog = Some(settings);
            }
        }
    }

    fn refresh_palette_entities(&mut self, ns: Option<NamespaceId>) {
        let dashboard_open = self.dock.find_tab(&TabId::Dashboard).is_some();
        let namespaces: Vec<NamespaceId> = match ns {
            Some(target) if self.can_manage(target) => vec![target],
            Some(_) => Vec::new(),
            None => self
                .connections
                .iter()
                .filter(|c| c.can_manage())
                .map(|c| c.profile_id)
                .collect(),
        };
        for target_ns in namespaces {
            if dashboard_open {
                // The root requests below and subscription fan-out retain
                // their last good samples. Only rules need explicit eviction.
                if let Some(tree) = self.tree_mut(target_ns) {
                    tree.rules.clear();
                }
                self.dashboard.wants_subscriptions.insert(target_ns);
            } else {
                self.run_action(AppAction::RefreshTree(target_ns));
            }
            self.run_action(AppAction::LoadQueues(target_ns));
            self.run_action(AppAction::LoadTopics(target_ns));
        }
    }

    fn resolve_triage_view_target(&mut self, ns: NamespaceId) -> Option<ScopedEntity> {
        let message_capable = |scoped: &ScopedEntity| {
            scoped.ns == ns
                && matches!(
                    scoped.path,
                    EntityPath::Queue(_) | EntityPath::Subscription { .. }
                )
        };
        if let Some(TabId::Entity(scoped)) = self.active_dock_tab()
            && message_capable(&scoped)
        {
            return Some(scoped);
        }
        for recent in self.command_palette.recent() {
            if let command_palette::RecentTarget::Entity { scoped, .. } = recent
                && message_capable(scoped)
                && (self.dock.find_tab(&TabId::Entity(scoped.clone())).is_some()
                    || self.popped_out.contains(scoped))
            {
                return Some(scoped.clone());
            }
        }
        if let Some(scoped) = self
            .command_palette
            .last_popped_entity()
            .filter(|scoped| message_capable(scoped) && self.popped_out.contains(scoped))
            .cloned()
        {
            return Some(scoped);
        }
        if let Some((_, TabId::Entity(scoped))) = self
            .dock
            .iter_all_tabs()
            .find(|(_, tab)| matches!(tab, TabId::Entity(scoped) if message_capable(scoped)))
        {
            return Some(scoped.clone());
        }
        self.popped_out
            .iter()
            .find(|scoped| message_capable(scoped))
            .cloned()
    }

    fn apply_saved_triage_view(
        &mut self,
        ctx: &egui::Context,
        ns: NamespaceId,
        view_id: uuid::Uuid,
    ) {
        if !self.is_connected(ns) {
            return;
        }
        let Some(preset) = self
            .config
            .profile(ns)
            .and_then(|profile| {
                profile
                    .triage_views()
                    .iter()
                    .find(|view| view.id == view_id)
            })
            .cloned()
        else {
            self.toast(
                ToastKind::Info,
                "This triage view no longer exists in this profile.",
            );
            return;
        };
        let Some(scoped) = self.resolve_triage_view_target(ns) else {
            let namespace = self
                .connection(ns)
                .map_or("this namespace", |conn| conn.name.as_str());
            self.toast(
                ToastKind::Info,
                format!(
                    "Open a queue or subscription on '{namespace}' to apply saved view '{}'.",
                    preset.name
                ),
            );
            return;
        };
        let sub_queue = self
            .open_entities
            .get(&scoped)
            .and_then(|tab| tab.page.message_sub_queue())
            .unwrap_or(sift_backend::MessageSubQueue::Main);
        let target_page = EntityPage::for_message_sub_queue(sub_queue);
        self.open_or_focus_entity(ctx, &scoped, Some(target_page));
        let view = self.tab_state(&scoped).view_mut(sub_queue);
        crate::ui::triage_views::apply(view, &preset);
    }
}
