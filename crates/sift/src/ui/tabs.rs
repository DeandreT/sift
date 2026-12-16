//! The dockable tab system. Tabs are identified by [`TabId`]; entity tab data
//! lives in the app's `open_entities` map, keyed by [`ScopedEntity`].

use std::collections::HashMap;

use sift_backend::{EntityPath, MessageSource, MessageSubQueue};
use sift_core::config::{AppConfig, ProfileEnvironment};
use sift_core::theme::ThemePalette;

use super::profile_status::{CredentialObservations, saved_request, show_connection_status};
use crate::icons::{Icon, icon};
use crate::state::{
    AppAction, Connection, DashboardState, EntityPage, EntityTabState, Loadable, ScopedEntity,
};
use crate::ui::{
    dashboard, entity_view, environment_badge, freshness, messages_view,
    payload_inspector::InspectionSource, sessions_view,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TabId {
    Welcome,
    Dashboard,
    Entity(ScopedEntity),
}

/// Borrowed view of app state handed to the dock each frame.
#[derive(Debug)]
pub struct TabViewerCtx<'a> {
    pub connections: &'a [Connection],
    pub palette: &'a ThemePalette,
    pub dashboard: &'a mut DashboardState,
    pub entities: &'a mut HashMap<ScopedEntity, EntityTabState>,
    pub config: &'a AppConfig,
    pub credentials: Option<&'a CredentialObservations>,
    pub actions: &'a mut Vec<AppAction>,
}

impl egui_dock::TabViewer for TabViewerCtx<'_> {
    type Tab = TabId;

    fn id(&mut self, tab: &mut TabId) -> egui::Id {
        egui::Id::new(&*tab)
    }

    fn title(&mut self, tab: &mut TabId) -> egui::WidgetText {
        match tab {
            TabId::Welcome => "Welcome".into(),
            TabId::Dashboard => "Dashboard".into(),
            // Disambiguate same-named entities across connections when more
            // than one is open.
            TabId::Entity(scoped) => {
                let connection = self.connections.iter().find(|c| c.profile_id == scoped.ns);
                let title = match connection {
                    Some(conn) if self.connections.len() > 1 => {
                        format!("{} · {}", scoped.path.name(), conn.name)
                    }
                    _ => scoped.path.name().to_owned(),
                };
                match connection.and_then(|conn| conn.environment) {
                    Some(environment) => {
                        environment_badge::with_badge_for_palette(&title, environment, self.palette)
                    }
                    None => title.into(),
                }
            }
        }
    }

    fn on_tab_button(&mut self, tab: &mut TabId, response: &egui::Response) {
        let title = self.title(tab);
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, response.enabled(), title.text())
        });
    }

    fn ui(&mut self, ui: &mut egui::Ui, tab: &mut TabId) {
        match tab {
            TabId::Welcome => self.welcome(ui),
            TabId::Dashboard => {
                dashboard::show(ui, self.connections, self.dashboard, self.actions);
            }
            TabId::Entity(scoped) => {
                render_entity(
                    ui,
                    self.connections,
                    self.entities,
                    self.config,
                    scoped,
                    false,
                    self.actions,
                );
            }
        }
    }

    fn closeable(&mut self, tab: &mut TabId) -> bool {
        !matches!(tab, TabId::Welcome)
    }

    fn on_close(&mut self, tab: &mut TabId) -> egui_dock::widgets::tab_viewer::OnCloseResponse {
        if let TabId::Entity(scoped) = tab {
            if let Some(state) = self.entities.get_mut(scoped) {
                state.freshness.disable_auto_refresh();
            }
            self.actions.push(AppAction::ReleaseSession {
                ns: scoped.ns,
                source: MessageSource::main(scoped.path.clone()),
            });
        }
        egui_dock::widgets::tab_viewer::OnCloseResponse::Close
    }
}

impl TabViewerCtx<'_> {
    fn welcome(&mut self, ui: &mut egui::Ui) {
        ui.add_space(24.0);
        ui.vertical_centered(|ui| {
            ui.heading("sift");
            ui.label(egui::RichText::new("Azure Service Bus explorer").weak());
            ui.add_space(16.0);
            let Some(credentials) = self.credentials else {
                ui.weak("Browse the simulated namespace in the tree.");
                return;
            };
            if ui.button("New connection…").clicked() {
                self.actions.push(AppAction::OpenProfileEditor(None));
            }
            if ui.button("Import legacy profiles…").clicked() {
                self.actions.push(AppAction::ImportLegacyProfiles);
            }
            if self.config.profiles.is_empty() {
                ui.weak("No saved profiles");
                return;
            }
            ui.add_space(12.0);
            ui.strong("Saved profiles");
            egui::ScrollArea::vertical().show(ui, |ui| {
                for profile in &self.config.profiles {
                    ui.push_id(profile.id, |ui| {
                        ui.vertical(|ui| {
                            ui.horizontal_wrapped(|ui| {
                                let name = profile.environment.map_or_else(
                                    || egui::RichText::new(&profile.name).strong().into(),
                                    |environment| {
                                        environment_badge::with_badge_for_palette(
                                            &profile.name,
                                            environment,
                                            self.palette,
                                        )
                                    },
                                );
                                ui.label(name);
                                if ui.button(format!("Open {}", profile.name)).clicked() {
                                    self.actions
                                        .push(AppAction::OpenProfileEditor(Some(profile.id)));
                                }
                            });
                            if matches!(profile.auth, sift_core::config::AuthMethod::AzureAd { .. })
                            {
                                ui.weak("Uses existing Azure CLI sign-in");
                            } else {
                                ui.weak(credentials.readiness(self.config, profile.id).label());
                            }
                            ui.label(saved_request(profile, self.config, credentials));
                            ui.strong("Current connection");
                            show_connection_status(
                                ui,
                                self.connections
                                    .iter()
                                    .find(|conn| conn.profile_id == profile.id),
                            );
                            ui.separator();
                        })
                    });
                }
            });
        });
    }
}

/// Render one entity's content (overview + message pages). Shared by the
/// docked tab and by a popped-out viewport, so `popped` selects whether the
/// toolbar offers "Pop out" (dock → window) or "Dock" (window → dock).
pub fn render_entity<S: std::hash::BuildHasher>(
    ui: &mut egui::Ui,
    connections: &[Connection],
    entities: &mut HashMap<ScopedEntity, EntityTabState, S>,
    config: &AppConfig,
    scoped: &ScopedEntity,
    popped: bool,
    actions: &mut Vec<AppAction>,
) {
    let Some(connection) = connections
        .iter()
        .find(|conn| conn.profile_id == scoped.ns && conn.is_connected())
    else {
        ui.add_space(16.0);
        ui.label(egui::RichText::new("Not connected.").weak());
        return;
    };
    if !connection.allows_entity(&scoped.path) {
        ui.weak("This entity is outside the connection's messaging scope.");
        return;
    }
    // Salt the ID space per entity so two tabs visible at once (dock splits,
    // pop-outs) don't clash on fixed widget IDs inside the viewers.
    ui.push_id(scoped, |ui| {
        render_entity_inner(
            ui,
            entities,
            config,
            scoped,
            popped,
            (connection, connections),
            actions,
        );
    });
}

fn render_entity_inner<S: std::hash::BuildHasher>(
    ui: &mut egui::Ui,
    entities: &mut HashMap<ScopedEntity, EntityTabState, S>,
    config: &AppConfig,
    scoped: &ScopedEntity,
    popped: bool,
    (connection, connections): (&Connection, &[Connection]),
    actions: &mut Vec<AppAction>,
) {
    let ns = scoped.ns;
    let path = &scoped.path;
    let environment = connection.environment;
    let messaging_only = connection.scope.is_some();
    let state = entities
        .entry(scoped.clone())
        .or_insert_with(|| EntityTabState::new(config.ui.clamped_peek_batch()));

    // Top row: page selector (message-capable entities) plus a pop-out /
    // dock toggle pinned to the right.
    let message_pages = matches!(path, EntityPath::Queue(_) | EntityPath::Subscription { .. });
    if messaging_only && message_pages && state.page == EntityPage::Overview {
        state.page = EntityPage::Messages;
    }
    let requires_session = connection.scoped_session_required || state.requires_session();
    let previous_page = state.page;
    let mut rendered_inline_freshness = false;
    ui.horizontal(|ui| {
        // The loaded overview has its own title row; every other page still
        // needs a visible marker, including in a detached window.
        if messaging_only
            || popped
            || state.page != EntityPage::Overview
            || !matches!(state.info, Loadable::Loaded(_))
        {
            environment_badge::badge(ui, environment);
        }
        if message_pages {
            message_page_selector(ui, state, messaging_only, requires_session);
        }
        if !messaging_only {
            rendered_inline_freshness =
                try_show_inline_freshness(ui, scoped, state, popped, actions);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            pop_out_button(ui, scoped, popped, actions);
            // The embedded demo has a fixed-height canvas and no inline count
            // controls. Use that space instead of shrinking the inspector.
            if cfg!(target_arch = "wasm32")
                && let Some(sub_queue) = state.page.message_sub_queue()
            {
                message_target(ui, connection, connections, path, sub_queue);
            }
        });
    });
    if previous_page == EntityPage::Sessions && state.page != EntityPage::Sessions {
        actions.push(AppAction::ReleaseSession {
            ns,
            source: MessageSource::main(path.clone()),
        });
    }
    if messaging_only {
        show_scope(ui, connection, scoped, actions);
        if !message_pages {
            return;
        }
    } else {
        show_page_freshness(ui, scoped, state, rendered_inline_freshness, actions);
    }

    if let Some(sub_queue) = state.page.message_sub_queue() {
        let source = MessageSource {
            entity: path.clone(),
            sub_queue,
        };
        if cfg!(not(target_arch = "wasm32")) {
            message_target(ui, connection, connections, path, sub_queue);
        }
        messages_view::show(
            ui,
            InspectionSource::new(connection, &source),
            state.view_mut(sub_queue),
            config.profile(ns),
            messages_view::MessageAccess {
                can_send_to_source: !messaging_only || matches!(path, EntityPath::Queue(_)),
                can_route: !messaging_only,
                requires_session: requires_session && sub_queue == MessageSubQueue::Main,
                can_pin_rule_sample: connection.can_manage(),
            },
            actions,
        );
    } else if state.page == EntityPage::Overview {
        overview(
            ui,
            scoped,
            state,
            if popped { None } else { environment },
            actions,
        );
    } else {
        let source = MessageSource::main(path.clone());
        sessions_view::show(
            ui,
            InspectionSource::new(connection, &source),
            &mut state.sessions,
            connection.can_manage(),
            config
                .profile(ns)
                .filter(|_| connection.can_manage() && !connection.scoped_session_required),
            actions,
        );
    }
}

fn message_target(
    ui: &mut egui::Ui,
    connection: &Connection,
    connections: &[Connection],
    entity: &EntityPath,
    sub_queue: MessageSubQueue,
) {
    let identity = super::connection_label::live(connection, connections, true);
    let environment = connection
        .environment
        .map_or("Unset", ProfileEnvironment::label);
    let path = match entity {
        EntityPath::Subscription { topic, name } => format!("{topic}/subscriptions/{name}"),
        entity => entity.to_string(),
    };
    let queue = match sub_queue {
        MessageSubQueue::Main => "Main",
        MessageSubQueue::DeadLetter => "Dead-letter queue",
        MessageSubQueue::TransferDeadLetter => "Transfer dead-letter queue",
    };
    // Keep the full identity accessible even when a long path would crowd out the grid.
    let label = format!("{environment} · {queue} · {identity} › {path}");
    ui.add(egui::Label::new(&label).truncate().selectable(true))
        .on_hover_text(label);
}

fn message_page_selector(
    ui: &mut egui::Ui,
    state: &mut EntityTabState,
    messaging_only: bool,
    requires_session: bool,
) {
    let counts = match &state.info {
        Loadable::Loaded(sift_backend::EntityInfo::Queue(queue)) => {
            Some(&queue.runtime.count_details)
        }
        Loadable::Loaded(sift_backend::EntityInfo::Subscription(subscription)) => {
            Some(&subscription.runtime.count_details)
        }
        _ => None,
    };
    if !messaging_only {
        ui.selectable_value(&mut state.page, EntityPage::Overview, "Overview");
    }
    ui.selectable_value(&mut state.page, EntityPage::Messages, "Messages");
    let dlq_label = counts.map_or_else(
        || "Dead-letter".to_owned(),
        |counts| format!("Dead-letter ({})", counts.dead_letter),
    );
    ui.selectable_value(&mut state.page, EntityPage::DeadLetter, dlq_label);
    let transfer_label = counts
        .and_then(|counts| counts.transfer_dead_letter)
        .map_or_else(
            || "Transfer dead-letter (—)".to_owned(),
            |count| format!("Transfer dead-letter ({count})"),
        );
    ui.selectable_value(
        &mut state.page,
        EntityPage::TransferDeadLetter,
        transfer_label,
    )
    .on_hover_text("Transfer dead-letter messages; — means the broker did not report a count");
    if requires_session || messaging_only {
        ui.selectable_value(&mut state.page, EntityPage::Sessions, "Sessions");
    }
}

fn show_scope(
    ui: &mut egui::Ui,
    connection: &Connection,
    scoped: &ScopedEntity,
    actions: &mut Vec<AppAction>,
) {
    let path = &scoped.path;
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        ui.strong(format!("Messaging only · {}: {path}", path.kind()));
        if let Some(info) = &connection.info {
            ui.weak(&info.name);
        }
        if matches!(path, EntityPath::Queue(_) | EntityPath::Topic(_))
            && ui.button("Compose / Send…").clicked()
        {
            actions.push(AppAction::OpenSendDialog {
                ns: scoped.ns,
                target: path.clone(),
                prefill: None,
            });
        }
    });
    ui.weak("Namespace browsing, message counts, and entity management are unavailable.");
}

fn pop_out_button(
    ui: &mut egui::Ui,
    scoped: &ScopedEntity,
    popped: bool,
    actions: &mut Vec<AppAction>,
) {
    if popped {
        if ui
            .button(format!("{} Dock", icon(Icon::ArrowDownToLine)))
            .on_hover_text("Return this window to the main frame")
            .clicked()
        {
            actions.push(AppAction::DockEntity(scoped.clone()));
        }
    } else if ui
        .button(format!("{} Pop out", icon(Icon::ExternalLink)))
        .on_hover_text("Detach into a separate window")
        .clicked()
    {
        actions.push(AppAction::PopOutEntity(scoped.clone()));
    }
}

fn try_show_inline_freshness(
    ui: &mut egui::Ui,
    scoped: &ScopedEntity,
    state: &mut EntityTabState,
    popped: bool,
    actions: &mut Vec<AppAction>,
) -> bool {
    if cfg!(not(target_arch = "wasm32"))
        && state.page != EntityPage::Overview
        && state.freshness.last_error.is_none()
        && let Loadable::Loaded(info) = &state.info
        && let Some(sample) = freshness::CountSample::from_entity_info(info)
        && ui.available_width() >= freshness::inline_min_width(sample, &state.freshness, popped)
    {
        let now = ui.input(|input| input.time);
        ui.separator();
        freshness::show_compact_controls(ui, scoped, sample, &mut state.freshness, now, actions);
        return true;
    }
    false
}

fn show_page_freshness(
    ui: &mut egui::Ui,
    scoped: &ScopedEntity,
    state: &mut EntityTabState,
    already_shown_inline: bool,
    actions: &mut Vec<AppAction>,
) {
    ui.separator();
    // Management polling is driven by the desktop controller; keep the embedded
    // browser demo's own simulation chrome uncluttered.
    if !already_shown_inline
        && cfg!(not(target_arch = "wasm32"))
        && state.page != EntityPage::Overview
        && let Loadable::Loaded(info) = &state.info
        && let Some(sample) = freshness::CountSample::from_entity_info(info)
    {
        let now = ui.input(|input| input.time);
        freshness::show_compact_bar(ui, scoped, sample, &mut state.freshness, now, actions);
        ui.separator();
    }
}

fn overview(
    ui: &mut egui::Ui,
    scoped: &ScopedEntity,
    state: &mut EntityTabState,
    environment: Option<ProfileEnvironment>,
    actions: &mut Vec<AppAction>,
) {
    match &state.info {
        Loadable::NotLoaded => {
            actions.push(AppAction::RefreshEntity(scoped.clone()));
        }
        Loadable::Loading => {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.spinner();
                ui.label(format!("Loading {}…", scoped.path.name()));
            });
        }
        Loadable::Failed(error) => {
            ui.add_space(16.0);
            ui.colored_label(ui.visuals().error_fg_color, error);
            if ui.button("Retry").clicked() {
                actions.push(AppAction::RefreshEntity(scoped.clone()));
            }
        }
        Loadable::Loaded(info) => {
            entity_view::show(
                ui,
                scoped.ns,
                info,
                &mut state.freshness,
                environment,
                actions,
            );
        }
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use egui_dock::TabViewer;

    #[test]
    fn closing_entity_tab_requests_session_release() {
        let scoped = ScopedEntity::new(uuid::Uuid::new_v4(), EntityPath::Queue("orders".into()));
        let mut entities = HashMap::new();
        let mut actions = Vec::new();
        let mut dashboard = DashboardState::default();
        let config = AppConfig::default();
        let mut viewer = TabViewerCtx {
            connections: &[],
            palette: &sift_core::theme::builtin_theme("sift-dark")
                .unwrap()
                .palette,
            dashboard: &mut dashboard,
            entities: &mut entities,
            config: &config,
            credentials: None,
            actions: &mut actions,
        };
        assert_eq!(
            viewer.on_close(&mut TabId::Entity(scoped.clone())),
            egui_dock::widgets::tab_viewer::OnCloseResponse::Close
        );
        assert!(
            matches!(&actions[..], [AppAction::ReleaseSession { ns, source }] if *ns == scoped.ns && source.entity == scoped.path && source.sub_queue == MessageSubQueue::Main)
        );
    }

    #[test]
    fn closing_entity_tab_disables_auto_refresh() {
        let scoped = ScopedEntity::new(uuid::Uuid::new_v4(), EntityPath::Queue("orders".into()));
        let mut tab_state = EntityTabState::new(10);
        tab_state
            .freshness
            .set_auto_refresh(crate::state::AutoRefresh::Secs30, 10.0);
        let mut entities = HashMap::from([(scoped.clone(), tab_state)]);
        let mut actions = Vec::new();
        let mut dashboard = DashboardState::default();
        let config = AppConfig::default();
        let mut viewer = TabViewerCtx {
            connections: &[],
            palette: &sift_core::theme::builtin_theme("sift-dark")
                .unwrap()
                .palette,
            dashboard: &mut dashboard,
            entities: &mut entities,
            config: &config,
            credentials: None,
            actions: &mut actions,
        };
        assert_eq!(
            viewer.on_close(&mut TabId::Entity(scoped.clone())),
            egui_dock::widgets::tab_viewer::OnCloseResponse::Close
        );
        assert_eq!(
            entities[&scoped].freshness.auto_refresh,
            crate::state::AutoRefresh::Off
        );
        assert_eq!(entities[&scoped].freshness.next_refresh_at, None);
    }
}
