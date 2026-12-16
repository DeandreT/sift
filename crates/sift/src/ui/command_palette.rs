//! Ctrl+K command palette: quick jump across open tabs, recent targets,
//! saved triage views, loaded entities, and core workspace actions.

use std::collections::{HashMap, HashSet};

use egui::{Color32, CornerRadius, Key, KeyboardShortcut, Margin, Modifiers, RichText, Stroke};
use egui_dock::DockState;
use sift_backend::{EntityPath, MessageSource, MessageSubQueue, NamespaceId};
use sift_core::config::{
    AppConfig, MessageColumn, ProfileEnvironment, ThemePreference, TriageView,
};
use sift_mgmt::MessageCountDetails;
use uuid::Uuid;

use crate::icons::{Icon, icon};
use crate::state::{Connection, EntityPage, EntityTabState, Loadable, ScopedEntity};
use crate::ui::environment_badge;
use crate::ui::messages_view::{MAX_FETCH_COUNT, MIN_FETCH_COUNT};
use crate::ui::settings_dialog::theme_icon;
use crate::ui::tabs::TabId;

/// Global shortcut that opens or toggles the command palette.
pub const COMMAND_PALETTE_SHORTCUT: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND, Key::K);

/// Reject extra modifiers and repeats, which could conflict with browser
/// shortcuts or toggle the palette while the keys are held.
pub fn consume_shortcut(ctx: &egui::Context) -> bool {
    ctx.input_mut(|input| {
        let Some(index) = input.events.iter().position(|event| {
            matches!(
                event,
                egui::Event::Key { key, modifiers, pressed: true, repeat: false, .. }
                if *key == COMMAND_PALETTE_SHORTCUT.logical_key
                    && modifiers.matches_exact(COMMAND_PALETTE_SHORTCUT.modifiers)
            )
        }) else {
            return false;
        };
        input.events.remove(index);
        true
    })
}

/// Maximum number of recent targets kept in MRU order.
pub const MAX_RECENT_TARGETS: usize = 12;

/// Cap rendered rows in the modal so large namespaces stay responsive.
const MAX_VISIBLE_RESULTS: usize = 80;

/// Search box placeholder (also used by accessibility / UI tests).
pub const SEARCH_PLACEHOLDER: &str = "Jump to tab, entity, view, or action…";

/// Category of a command palette entry.
///
/// Ordered from immediate workspace context to broader catalog entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PaletteKind {
    OpenTab,
    RecentTarget,
    SavedView,
    Action,
    Entity,
}

impl PaletteKind {
    #[must_use]
    pub const fn section_label(self) -> &'static str {
        match self {
            Self::OpenTab => "Open tabs",
            Self::RecentTarget => "Recent",
            Self::SavedView => "Saved views",
            Self::Action => "Actions",
            Self::Entity => "Loaded entities",
        }
    }

    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::OpenTab => "Tab",
            Self::RecentTarget => "Recent",
            Self::SavedView => "View",
            Self::Action => "Action",
            Self::Entity => "Entity",
        }
    }
}

/// An existing tab that can be focused directly from the palette.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum OpenTabTarget {
    Docked(TabId),
    PoppedOut(ScopedEntity),
}

/// Bounded MRU entry for recently visited workspace targets.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RecentTarget {
    Dashboard,
    Entity {
        scoped: ScopedEntity,
        page: EntityPage,
    },
}

impl RecentTarget {
    fn same_identity(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Dashboard, Self::Dashboard) => true,
            (Self::Entity { scoped: left, .. }, Self::Entity { scoped: right, .. }) => {
                left == right
            }
            _ => false,
        }
    }
}

/// Concrete intent returned when the user activates a palette entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaletteCommand {
    /// Focus an existing docked or popped-out tab without duplicating it.
    FocusTab(OpenTabTarget),
    /// Open or focus an entity and optionally switch its inner page.
    OpenEntity {
        scoped: ScopedEntity,
        page: Option<EntityPage>,
    },
    /// Open or focus the Dashboard tab and refresh its counts.
    OpenDashboard,
    /// Open the Connect / Manage profiles dialog.
    OpenConnectDialog,
    /// Switch to the matching message view and peek messages immediately.
    PeekMessages {
        ns: NamespaceId,
        source: MessageSource,
    },
    /// Open the Compose / Send message dialog for a queue or topic.
    ComposeMessage { ns: NamespaceId, target: EntityPath },
    /// Apply a saved per-profile triage view to loaded messages without
    /// fetching from the broker.
    ApplySavedTriageView { ns: NamespaceId, view_id: Uuid },
    /// Reload entity trees across connected namespaces (or one namespace).
    RefreshEntities { ns: Option<NamespaceId> },
    /// Open the in-app Settings dialog.
    OpenSettings,
    /// Open Settings with a theme preference staged for preview.
    SetTheme(ThemePreference),
    /// Open Settings with a named preset staged for preview.
    SetThemePreset {
        mode: sift_core::theme::ThemeMode,
        id: String,
    },
}

/// One searchable item displayed inside the command palette.
#[derive(Debug, Clone)]
pub struct PaletteEntry {
    pub id: String,
    pub kind: PaletteKind,
    pub title: String,
    pub subtitle: String,
    pub namespace_name: Option<String>,
    pub environment: Option<ProfileEnvironment>,
    pub icon: Icon,
    pub badge: Option<String>,
    pub keywords: Vec<String>,
    pub command: PaletteCommand,
    pub show_when_empty: bool,
    pub mru_rank: Option<usize>,
    pub sort_order: usize,
}

/// A ranked search match ready to render.
#[derive(Debug, Clone)]
pub struct PaletteMatch {
    pub entry: PaletteEntry,
    pub score: i32,
}

/// Read-only workspace snapshot used to index command palette entries.
#[derive(Debug)]
pub struct PaletteContext<'a> {
    pub config: &'a AppConfig,
    pub connections: &'a [Connection],
    pub dock: &'a DockState<TabId>,
    pub popped_out: &'a [ScopedEntity],
    pub open_entities: &'a HashMap<ScopedEntity, EntityTabState>,
    pub active_tab: Option<TabId>,
    pub active_entity: Option<ScopedEntity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteSurface {
    Desktop,
    Demo,
}

/// UI and MRU state owned by the app for the command palette.
#[derive(Debug, Default)]
pub struct CommandPaletteState {
    open: bool,
    query: String,
    entity_namespace: Option<NamespaceId>,
    selected: usize,
    focus_requested: bool,
    scroll_to_selected: bool,
    recent: Vec<RecentTarget>,
    last_seen_active: Option<(TabId, Option<EntityPage>)>,
    last_popped_entity: Option<ScopedEntity>,
    previous_focus: Option<egui::Id>,
}

impl CommandPaletteState {
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    pub fn open(&mut self) {
        self.open = true;
        self.query.clear();
        self.entity_namespace = None;
        self.selected = 0;
        self.focus_requested = true;
        self.scroll_to_selected = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.selected = 0;
        self.focus_requested = false;
        self.scroll_to_selected = false;
        self.previous_focus = None;
    }

    /// Release workspace focus before the search box receives keyboard input.
    pub fn open_from(&mut self, ctx: &egui::Context) {
        self.open();
        self.previous_focus = ctx.memory(egui::Memory::focused);
        if let Some(focused) = self.previous_focus {
            ctx.memory_mut(|mem| mem.surrender_focus(focused));
        }
    }

    pub fn dismiss(&mut self, ctx: &egui::Context) {
        let previous = self.previous_focus.take();
        self.close();
        ctx.memory_mut(|mem| {
            mem.surrender_focus(egui::Id::new("command-palette").with("query"));
            if let Some(id) = previous {
                mem.request_focus(id);
            }
        });
    }

    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open();
        }
    }

    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    #[must_use]
    pub const fn selected_index(&self) -> usize {
        self.selected
    }

    #[must_use]
    pub fn recent(&self) -> &[RecentTarget] {
        &self.recent
    }

    #[must_use]
    pub fn last_popped_entity(&self) -> Option<&ScopedEntity> {
        self.last_popped_entity.as_ref()
    }

    /// Record a visit to a tab or entity in bounded MRU order.
    pub fn record_tab_visit(&mut self, tab: &TabId, page: Option<EntityPage>) {
        let target = match tab {
            TabId::Welcome => return,
            TabId::Dashboard => RecentTarget::Dashboard,
            TabId::Entity(scoped) => RecentTarget::Entity {
                scoped: scoped.clone(),
                page: page.unwrap_or(EntityPage::Overview),
            },
        };
        self.record_recent(target);
    }

    /// Record a direct visit to an entity (docked or popped out).
    pub fn record_entity_visit(&mut self, scoped: &ScopedEntity, page: EntityPage) {
        self.record_recent(RecentTarget::Entity {
            scoped: scoped.clone(),
            page,
        });
    }

    /// Record focusing or popping out a detached entity window.
    pub fn record_popped_focus(&mut self, scoped: &ScopedEntity, page: EntityPage) {
        self.last_popped_entity = Some(scoped.clone());
        self.record_entity_visit(scoped, page);
    }

    /// Track tab switches and page changes driven from the dock UI.
    pub fn sync_active_tab(
        &mut self,
        active: Option<&TabId>,
        open_entities: &HashMap<ScopedEntity, EntityTabState>,
    ) {
        let current = active.map(|tab| {
            let page = match tab {
                TabId::Entity(scoped) => Some(
                    open_entities
                        .get(scoped)
                        .map_or(EntityPage::Overview, |state| state.page),
                ),
                TabId::Welcome | TabId::Dashboard => None,
            };
            (tab.clone(), page)
        });
        if current != self.last_seen_active {
            if let Some((tab, page)) = &current {
                self.record_tab_visit(tab, *page);
            }
            self.last_seen_active = current;
        }
    }

    /// Drop MRU and detached-focus entries for a disconnected namespace.
    pub fn remove_namespace(&mut self, ns: NamespaceId) {
        self.recent.retain(
            |target| !matches!(target, RecentTarget::Entity { scoped, .. } if scoped.ns == ns),
        );
        if self
            .last_popped_entity
            .as_ref()
            .is_some_and(|scoped| scoped.ns == ns)
        {
            self.last_popped_entity = None;
        }
        if matches!(
            &self.last_seen_active,
            Some((TabId::Entity(scoped), _)) if scoped.ns == ns
        ) {
            self.last_seen_active = None;
        }
    }

    /// Drop MRU and detached-focus entries for a deleted entity and any child
    /// subscriptions/rules under it (for example when deleting a topic).
    pub fn remove_entity(&mut self, target: &ScopedEntity) {
        self.recent.retain(|entry| {
            !matches!(
                entry,
                RecentTarget::Entity { scoped, .. } if entity_affected_by_delete(scoped, target)
            )
        });
        if self
            .last_popped_entity
            .as_ref()
            .is_some_and(|scoped| entity_affected_by_delete(scoped, target))
        {
            self.last_popped_entity = None;
        }
        if matches!(
            &self.last_seen_active,
            Some((TabId::Entity(scoped), _)) if entity_affected_by_delete(scoped, target)
        ) {
            self.last_seen_active = None;
        }
    }

    fn record_recent(&mut self, target: RecentTarget) {
        self.recent
            .retain(|existing| !existing.same_identity(&target));
        self.recent.insert(0, target);
        self.recent.truncate(MAX_RECENT_TARGETS);
    }

    #[must_use]
    pub fn mru_rank_for_tab(&self, tab: &TabId) -> Option<usize> {
        match tab {
            TabId::Welcome => None,
            TabId::Dashboard => self
                .recent
                .iter()
                .position(|item| matches!(item, RecentTarget::Dashboard)),
            TabId::Entity(scoped) => self.mru_rank_for_entity(scoped),
        }
    }

    #[must_use]
    pub fn mru_rank_for_entity(&self, target: &ScopedEntity) -> Option<usize> {
        self.recent.iter().position(
            |item| matches!(item, RecentTarget::Entity { scoped, .. } if scoped == target),
        )
    }
}

/// Build the full, deduplicated, deterministically ordered palette catalog for
/// the current workspace snapshot.
#[must_use]
pub fn build_entries(ctx: &PaletteContext<'_>, state: &CommandPaletteState) -> Vec<PaletteEntry> {
    build_entries_for(ctx, state, PaletteSurface::Desktop)
}

#[allow(clippy::too_many_lines)] // Indexing the palette categories reads clearest together.
fn build_entries_for(
    ctx: &PaletteContext<'_>,
    state: &CommandPaletteState,
    surface: PaletteSurface,
) -> Vec<PaletteEntry> {
    let mut entries = Vec::new();
    let mut sort_order = 0usize;
    let mut next_order = || {
        let current = sort_order;
        sort_order += 1;
        current
    };

    let connected: HashMap<NamespaceId, &Connection> = ctx
        .connections
        .iter()
        .filter(|conn| conn.is_connected())
        .map(|conn| (conn.profile_id, conn))
        .collect();
    let any_connected = connected.values().any(|conn| conn.can_manage());

    let mut open_dashboard = false;
    let mut open_entity_targets: HashSet<ScopedEntity> = HashSet::new();
    let mut covered_entity_pages: HashSet<(ScopedEntity, EntityPage)> = HashSet::new();

    // 1. Open tabs (docked and popped out).
    for (_, tab) in ctx.dock.iter_all_tabs() {
        match tab {
            TabId::Welcome => {}
            TabId::Dashboard => {
                if !any_connected || open_dashboard {
                    continue;
                }
                open_dashboard = true;
                let is_active = ctx.active_tab.as_ref() == Some(tab);
                entries.push(PaletteEntry {
                    id: "tab:dashboard".to_owned(),
                    kind: PaletteKind::OpenTab,
                    title: "Dashboard".to_owned(),
                    subtitle: "Open tab · Entity counts across connected namespaces".to_owned(),
                    namespace_name: None,
                    environment: None,
                    icon: Icon::LayoutDashboard,
                    badge: is_active.then(|| "Active".to_owned()),
                    keywords: vec![
                        "open".into(),
                        "dashboard".into(),
                        "counts".into(),
                        "overview".into(),
                        "metrics".into(),
                        "tab".into(),
                    ],
                    command: PaletteCommand::FocusTab(OpenTabTarget::Docked(TabId::Dashboard)),
                    show_when_empty: true,
                    mru_rank: state.mru_rank_for_tab(tab),
                    sort_order: next_order(),
                });
            }
            TabId::Entity(scoped) => {
                let Some(conn) = connected.get(&scoped.ns).copied() else {
                    continue;
                };
                if !open_entity_targets.insert(scoped.clone()) {
                    continue;
                }
                let page = ctx
                    .open_entities
                    .get(scoped)
                    .map_or(EntityPage::Overview, |tab_state| tab_state.page);
                covered_entity_pages.insert((scoped.clone(), page));
                let is_active = ctx.active_tab.as_ref() == Some(tab);
                let counts = lookup_counts(conn, &scoped.path);
                let subtitle = entity_subtitle(&scoped.path, page, counts, None);
                entries.push(PaletteEntry {
                    id: format!(
                        "tab:docked:{}:{}:{}",
                        scoped.ns,
                        scoped.path.kind(),
                        scoped.path
                    ),
                    kind: PaletteKind::OpenTab,
                    title: scoped.path.to_string(),
                    subtitle,
                    namespace_name: Some(conn.name.clone()),
                    environment: conn.environment,
                    icon: entity_icon(&scoped.path),
                    badge: is_active.then(|| "Active".to_owned()),
                    keywords: entity_keywords(conn, &scoped.path, Some(page), &["tab", "open"]),
                    command: PaletteCommand::FocusTab(OpenTabTarget::Docked(tab.clone())),
                    show_when_empty: true,
                    mru_rank: state.mru_rank_for_entity(scoped),
                    sort_order: next_order(),
                });
            }
        }
    }

    for scoped in ctx.popped_out {
        let Some(conn) = connected.get(&scoped.ns).copied() else {
            continue;
        };
        if !open_entity_targets.insert(scoped.clone()) {
            continue;
        }
        let page = ctx
            .open_entities
            .get(scoped)
            .map_or(EntityPage::Overview, |tab_state| tab_state.page);
        covered_entity_pages.insert((scoped.clone(), page));
        let counts = lookup_counts(conn, &scoped.path);
        let subtitle = entity_subtitle(&scoped.path, page, counts, Some("Popped-out window"));
        entries.push(PaletteEntry {
            id: format!(
                "tab:popped:{}:{}:{}",
                scoped.ns,
                scoped.path.kind(),
                scoped.path
            ),
            kind: PaletteKind::OpenTab,
            title: scoped.path.to_string(),
            subtitle,
            namespace_name: Some(conn.name.clone()),
            environment: conn.environment,
            icon: entity_icon(&scoped.path),
            badge: Some("Window".to_owned()),
            keywords: entity_keywords(
                conn,
                &scoped.path,
                Some(page),
                &["tab", "open", "window", "popped"],
            ),
            command: PaletteCommand::FocusTab(OpenTabTarget::PoppedOut(scoped.clone())),
            show_when_empty: true,
            mru_rank: state.mru_rank_for_entity(scoped),
            sort_order: next_order(),
        });
    }

    // 2. Recent targets (closed or previously visited targets not currently open).
    let mut recent_dashboard = false;
    for (rank, recent) in state.recent.iter().enumerate() {
        match recent {
            RecentTarget::Dashboard => {
                if !any_connected || open_dashboard || recent_dashboard {
                    continue;
                }
                recent_dashboard = true;
                entries.push(PaletteEntry {
                    id: "recent:dashboard".to_owned(),
                    kind: PaletteKind::RecentTarget,
                    title: "Dashboard".to_owned(),
                    subtitle: "Recent tab · Reopen entity counts overview".to_owned(),
                    namespace_name: None,
                    environment: None,
                    icon: Icon::LayoutDashboard,
                    badge: None,
                    keywords: vec![
                        "recent".into(),
                        "open".into(),
                        "dashboard".into(),
                        "counts".into(),
                        "overview".into(),
                    ],
                    command: PaletteCommand::OpenDashboard,
                    show_when_empty: true,
                    mru_rank: Some(rank),
                    sort_order: next_order(),
                });
            }
            RecentTarget::Entity { scoped, page } => {
                let Some(conn) = connected.get(&scoped.ns).copied() else {
                    continue;
                };
                if open_entity_targets.contains(scoped) {
                    continue;
                }
                let effective_page = clamp_entity_page(&scoped.path, *page);
                covered_entity_pages.insert((scoped.clone(), effective_page));
                let title = if effective_page == EntityPage::Overview {
                    scoped.path.to_string()
                } else {
                    format!("{} · {}", scoped.path, effective_page.label())
                };
                let counts = lookup_counts(conn, &scoped.path);
                let subtitle =
                    entity_subtitle(&scoped.path, effective_page, counts, Some("Recent"));
                entries.push(PaletteEntry {
                    id: format!(
                        "recent:entity:{}:{}:{}",
                        scoped.ns,
                        scoped.path.kind(),
                        scoped.path
                    ),
                    kind: PaletteKind::RecentTarget,
                    title,
                    subtitle,
                    namespace_name: Some(conn.name.clone()),
                    environment: conn.environment,
                    icon: entity_icon(&scoped.path),
                    badge: dlq_badge(effective_page, counts),
                    keywords: entity_keywords(
                        conn,
                        &scoped.path,
                        Some(effective_page),
                        &["recent"],
                    ),
                    command: PaletteCommand::OpenEntity {
                        scoped: scoped.clone(),
                        page: Some(effective_page),
                    },
                    show_when_empty: true,
                    mru_rank: Some(rank),
                    sort_order: next_order(),
                });
            }
        }
    }

    // 3. Saved per-profile triage views across connected namespaces.
    let active_ns = ctx.active_entity.as_ref().map(|scoped| scoped.ns);
    let active_triage_view: Option<(NamespaceId, Uuid)> = {
        #[cfg(not(target_arch = "wasm32"))]
        {
            ctx.active_entity.as_ref().and_then(|scoped| {
                if !is_message_capable(&scoped.path) {
                    return None;
                }
                let tab = ctx.open_entities.get(scoped)?;
                let msg_view = match tab.page {
                    EntityPage::Messages => &tab.main,
                    EntityPage::DeadLetter => &tab.dead_letter,
                    EntityPage::TransferDeadLetter => &tab.transfer_dead_letter,
                    EntityPage::Overview | EntityPage::Sessions => return None,
                };
                msg_view
                    .active_triage_view
                    .map(|view_id| (scoped.ns, view_id))
            })
        }
        #[cfg(target_arch = "wasm32")]
        {
            None
        }
    };
    let mut view_connections: Vec<&Connection> = ctx
        .connections
        .iter()
        .filter(|conn| conn.is_connected())
        .collect();
    view_connections.sort_by_key(|conn| usize::from(Some(conn.profile_id) != active_ns));
    for conn in view_connections {
        let Some(profile) = ctx.config.profile(conn.profile_id) else {
            continue;
        };
        for preset in profile.triage_views() {
            let is_active = active_triage_view == Some((conn.profile_id, preset.id));
            entries.push(PaletteEntry {
                id: format!("saved-view:{}:{}", conn.profile_id, preset.id),
                kind: PaletteKind::SavedView,
                title: preset.name.clone(),
                subtitle: triage_view_subtitle(preset),
                namespace_name: Some(conn.name.clone()),
                environment: conn.environment,
                icon: Icon::Bookmark,
                badge: is_active.then(|| "Active".to_owned()),
                keywords: triage_view_keywords(conn, preset),
                command: PaletteCommand::ApplySavedTriageView {
                    ns: conn.profile_id,
                    view_id: preset.id,
                },
                show_when_empty: true,
                mru_rank: None,
                sort_order: next_order(),
            });
        }
    }

    // 4. Core actions.
    if let Some(active) = ctx.active_entity.as_ref()
        && let Some(conn) = connected.get(&active.ns).copied()
        && is_message_capable(&active.path)
    {
        let sub_queue = ctx
            .open_entities
            .get(active)
            .and_then(|tab| tab.page.message_sub_queue())
            .unwrap_or(MessageSubQueue::Main);
        let title = match sub_queue {
            MessageSubQueue::Main => "Peek messages",
            MessageSubQueue::DeadLetter => "Peek dead-letter messages",
            MessageSubQueue::TransferDeadLetter => "Peek transfer dead-letter messages",
        };
        let mut keywords = vec![
            "peek".into(),
            "messages".into(),
            "browse".into(),
            active.path.name().to_owned(),
            conn.name.clone(),
        ];
        if sub_queue != MessageSubQueue::Main {
            keywords.extend(["dead-letter".into(), "deadletter".into(), "dlq".into()]);
        }
        push_connection_keywords(conn, &mut keywords);
        entries.push(PaletteEntry {
            id: format!(
                "action:peek:{}:{}:{}:{sub_queue:?}",
                active.ns,
                active.path.kind(),
                active.path
            ),
            kind: PaletteKind::Action,
            title: title.to_owned(),
            subtitle: format!("Active {} '{}'", active.path.kind(), active.path),
            namespace_name: Some(conn.name.clone()),
            environment: conn.environment,
            icon: Icon::Eye,
            badge: None,
            keywords,
            command: PaletteCommand::PeekMessages {
                ns: active.ns,
                source: MessageSource {
                    entity: active.path.clone(),
                    sub_queue,
                },
            },
            show_when_empty: true,
            mru_rank: None,
            sort_order: next_order(),
        });
    }

    if let Some((ns, target)) = resolve_compose_target(ctx, state, &connected)
        && let Some(conn) = connected.get(&ns).copied()
    {
        let mut keywords = vec![
            "compose".into(),
            "send".into(),
            "message".into(),
            "publish".into(),
            "new".into(),
            target.name().to_owned(),
            conn.name.clone(),
        ];
        push_connection_keywords(conn, &mut keywords);
        entries.push(PaletteEntry {
            id: format!("action:compose:{ns}:{}:{target}", target.kind()),
            kind: PaletteKind::Action,
            title: "Compose / Send message".to_owned(),
            subtitle: format!("Send to {} '{}'", target.kind(), target),
            namespace_name: Some(conn.name.clone()),
            environment: conn.environment,
            icon: Icon::Send,
            badge: None,
            keywords,
            command: PaletteCommand::ComposeMessage { ns, target },
            show_when_empty: true,
            mru_rank: None,
            sort_order: next_order(),
        });
    }

    if any_connected && !open_dashboard && !recent_dashboard {
        entries.push(PaletteEntry {
            id: "action:open-dashboard".to_owned(),
            kind: PaletteKind::Action,
            title: "Open Dashboard".to_owned(),
            subtitle: "Overview of active, dead-letter, and scheduled counts".to_owned(),
            namespace_name: None,
            environment: None,
            icon: Icon::LayoutDashboard,
            badge: None,
            keywords: vec![
                "open".into(),
                "dashboard".into(),
                "counts".into(),
                "overview".into(),
                "metrics".into(),
                "summary".into(),
            ],
            command: PaletteCommand::OpenDashboard,
            show_when_empty: true,
            mru_rank: None,
            sort_order: next_order(),
        });
    }

    if surface == PaletteSurface::Desktop {
        entries.push(PaletteEntry {
            id: "action:connect-profiles".to_owned(),
            kind: PaletteKind::Action,
            title: "Connect / Manage profiles".to_owned(),
            subtitle: "Add, edit, or connect a Service Bus namespace".to_owned(),
            namespace_name: None,
            environment: None,
            icon: Icon::Plug,
            badge: None,
            keywords: vec![
                "connect".into(),
                "manage".into(),
                "profiles".into(),
                "profile".into(),
                "namespace".into(),
                "connection".into(),
            ],
            command: PaletteCommand::OpenConnectDialog,
            show_when_empty: true,
            mru_rank: None,
            sort_order: next_order(),
        });
    }

    if any_connected {
        let connected_list: Vec<&Connection> = ctx
            .connections
            .iter()
            .filter(|conn| conn.can_manage())
            .collect();
        let (subtitle, namespace_name, environment) = if connected_list.len() == 1 {
            let conn = connected_list[0];
            (
                format!("Reload queues and topics for {}", conn.name),
                Some(conn.name.clone()),
                conn.environment,
            )
        } else {
            (
                format!(
                    "Reload queues and topics for {} connected namespaces",
                    connected_list.len()
                ),
                None,
                None,
            )
        };
        entries.push(PaletteEntry {
            id: "action:refresh-entities".to_owned(),
            kind: PaletteKind::Action,
            title: "Refresh entities".to_owned(),
            subtitle,
            namespace_name,
            environment,
            icon: Icon::RefreshCw,
            badge: None,
            keywords: vec![
                "refresh".into(),
                "reload".into(),
                "sync".into(),
                "entities".into(),
                "tree".into(),
                "queues".into(),
                "topics".into(),
            ],
            command: PaletteCommand::RefreshEntities { ns: None },
            show_when_empty: true,
            mru_rank: None,
            sort_order: next_order(),
        });
    }

    let (settings_title, settings_subtitle, settings_keywords, appearance_screen): (
        &str,
        &str,
        &[&str],
        &str,
    ) = match surface {
        PaletteSurface::Desktop => (
            "Open Settings",
            "Theme, default peek batch, confirmations, management retries, and secret store",
            &[
                "settings",
                "preferences",
                "options",
                "config",
                "theme",
                "peek",
                "batch",
                "retry",
                "retries",
                "backoff",
                "confirm",
                "secrets",
                "keyring",
            ],
            "Settings",
        ),
        PaletteSurface::Demo => (
            "Open Appearance",
            "Preview and save the demo’s theme",
            &["appearance", "settings", "preferences", "theme", "preset"],
            "Appearance",
        ),
    };
    entries.push(PaletteEntry {
        id: "action:open-settings".to_owned(),
        kind: PaletteKind::Action,
        title: settings_title.to_owned(),
        subtitle: settings_subtitle.to_owned(),
        namespace_name: None,
        environment: None,
        icon: Icon::Settings,
        badge: None,
        keywords: settings_keywords
            .iter()
            .map(|word| (*word).to_owned())
            .collect(),
        command: PaletteCommand::OpenSettings,
        show_when_empty: true,
        mru_rank: None,
        sort_order: next_order(),
    });

    for theme in ThemePreference::ALL {
        let (subtitle, extra_keywords): (&str, &[&str]) = match theme {
            ThemePreference::System => (
                "Preview the operating system appearance",
                &["system", "auto", "os", "default"],
            ),
            ThemePreference::Light => (
                "Preview the configured light preset",
                &["light", "day", "bright"],
            ),
            ThemePreference::Dark => ("Preview the configured dark preset", &["dark", "night"]),
        };
        let mut keywords = vec![
            "theme".into(),
            "appearance".into(),
            "color".into(),
            "mode".into(),
            "switch".into(),
        ];
        keywords.extend(extra_keywords.iter().map(|word| (*word).to_owned()));
        entries.push(PaletteEntry {
            id: format!("action:theme-mode:{}", theme.as_str()),
            kind: PaletteKind::Action,
            title: format!("Theme: {}", theme.label()),
            subtitle: subtitle.to_owned(),
            namespace_name: None,
            environment: None,
            icon: theme_icon(theme),
            badge: (ctx.config.ui.theme == theme).then(|| "Active".to_owned()),
            keywords,
            command: PaletteCommand::SetTheme(theme),
            show_when_empty: false,
            mru_rank: None,
            sort_order: next_order(),
        });
    }
    for theme in sift_core::theme::all_themes(&ctx.config.custom_themes) {
        let mode = theme.mode;
        let preference = if mode.is_dark() {
            ThemePreference::Dark
        } else {
            ThemePreference::Light
        };
        entries.push(PaletteEntry {
            id: format!("action:theme-preset:{}", theme.id),
            kind: PaletteKind::Action,
            title: format!("Theme: {}", theme.name),
            subtitle: format!(
                "Preview {} preset in {appearance_screen}",
                mode.label().to_lowercase(),
            ),
            namespace_name: None,
            environment: None,
            icon: theme_icon(preference),
            badge: (ctx.config.ui.theme_id_for(mode) == theme.id).then(|| "Configured".to_owned()),
            keywords: vec![
                "theme".into(),
                "appearance".into(),
                "preset".into(),
                mode.label().into(),
            ],
            command: PaletteCommand::SetThemePreset { mode, id: theme.id },
            show_when_empty: false,
            mru_rank: None,
            sort_order: next_order(),
        });
    }

    // 4. Loaded entities across connected namespaces (Queues, Topics, Subscriptions).
    for conn in ctx.connections.iter().filter(|conn| conn.is_connected()) {
        if let Loadable::Loaded(queues) = &conn.tree.queues {
            let mut sorted_queues: Vec<_> = queues.iter().collect();
            sorted_queues.sort_by(|a, b| {
                a.properties
                    .name
                    .to_lowercase()
                    .cmp(&b.properties.name.to_lowercase())
                    .then_with(|| a.properties.name.cmp(&b.properties.name))
            });
            for queue in sorted_queues {
                let scoped = ScopedEntity::new(
                    conn.profile_id,
                    EntityPath::Queue(queue.properties.name.clone()),
                );
                push_entity_page_entries(
                    &mut entries,
                    conn,
                    &scoped,
                    Some(&queue.runtime.count_details),
                    &covered_entity_pages,
                    state.mru_rank_for_entity(&scoped),
                    &mut next_order,
                );
            }
        }

        if let Loadable::Loaded(topics) = &conn.tree.topics {
            let mut sorted_topics: Vec<_> = topics.iter().collect();
            sorted_topics.sort_by(|a, b| {
                a.properties
                    .name
                    .to_lowercase()
                    .cmp(&b.properties.name.to_lowercase())
                    .then_with(|| a.properties.name.cmp(&b.properties.name))
            });
            for topic in sorted_topics {
                let scoped = ScopedEntity::new(
                    conn.profile_id,
                    EntityPath::Topic(topic.properties.name.clone()),
                );
                if covered_entity_pages.contains(&(scoped.clone(), EntityPage::Overview)) {
                    continue;
                }
                let sub_word = if topic.subscription_count == 1 {
                    "subscription"
                } else {
                    "subscriptions"
                };
                let subtitle =
                    format!("Topic · Overview · {} {sub_word}", topic.subscription_count);
                entries.push(PaletteEntry {
                    id: format!(
                        "entity:{}:{}:{}:overview",
                        conn.profile_id,
                        scoped.path.kind(),
                        scoped.path
                    ),
                    kind: PaletteKind::Entity,
                    title: scoped.path.to_string(),
                    subtitle,
                    namespace_name: Some(conn.name.clone()),
                    environment: conn.environment,
                    icon: Icon::Radio,
                    badge: None,
                    keywords: entity_keywords(conn, &scoped.path, Some(EntityPage::Overview), &[]),
                    command: PaletteCommand::OpenEntity {
                        scoped: scoped.clone(),
                        page: Some(EntityPage::Overview),
                    },
                    show_when_empty: true,
                    mru_rank: state.mru_rank_for_entity(&scoped),
                    sort_order: next_order(),
                });
            }
        }

        let mut loaded_subs = Vec::new();
        for (topic_name, loadable) in &conn.tree.subscriptions {
            if let Loadable::Loaded(subs) = loadable {
                for sub in subs {
                    loaded_subs.push((topic_name.as_str(), sub));
                }
            }
        }
        loaded_subs.sort_by(|(topic_a, sub_a), (topic_b, sub_b)| {
            topic_a
                .to_lowercase()
                .cmp(&topic_b.to_lowercase())
                .then_with(|| {
                    sub_a
                        .properties
                        .name
                        .to_lowercase()
                        .cmp(&sub_b.properties.name.to_lowercase())
                })
                .then_with(|| topic_a.cmp(topic_b))
                .then_with(|| sub_a.properties.name.cmp(&sub_b.properties.name))
        });
        for (topic_name, sub) in loaded_subs {
            let scoped = ScopedEntity::new(
                conn.profile_id,
                EntityPath::Subscription {
                    topic: topic_name.to_owned(),
                    name: sub.properties.name.clone(),
                },
            );
            push_entity_page_entries(
                &mut entries,
                conn,
                &scoped,
                Some(&sub.runtime.count_details),
                &covered_entity_pages,
                state.mru_rank_for_entity(&scoped),
                &mut next_order,
            );
        }
        if surface == PaletteSurface::Demo {
            index_demo_rules(
                &mut entries,
                conn,
                &covered_entity_pages,
                state,
                &mut next_order,
            );
        }
    }

    entries
}

fn index_demo_rules(
    entries: &mut Vec<PaletteEntry>,
    conn: &Connection,
    covered: &HashSet<(ScopedEntity, EntityPage)>,
    state: &CommandPaletteState,
    next_order: &mut impl FnMut() -> usize,
) {
    let mut loaded = Vec::new();
    for ((topic, subscription), rules) in &conn.tree.rules {
        if let Loadable::Loaded(rules) = rules {
            loaded.extend(
                rules
                    .iter()
                    .map(|rule| (topic, subscription, &rule.properties.name)),
            );
        }
    }
    loaded.sort_unstable();
    for (topic, subscription, name) in loaded {
        let scoped = ScopedEntity::new(
            conn.profile_id,
            EntityPath::Rule {
                topic: topic.clone(),
                subscription: subscription.clone(),
                name: name.clone(),
            },
        );
        if covered.contains(&(scoped.clone(), EntityPage::Overview)) {
            continue;
        }
        entries.push(PaletteEntry {
            id: format!("entity:{}:rule:{}", conn.profile_id, scoped.path),
            kind: PaletteKind::Entity,
            title: name.clone(),
            subtitle: format!("Rule · {topic} / {subscription}"),
            namespace_name: Some(conn.name.clone()),
            environment: conn.environment,
            icon: entity_icon(&scoped.path),
            badge: None,
            keywords: entity_keywords(
                conn,
                &scoped.path,
                None,
                &["filter", "routing", topic, subscription],
            ),
            mru_rank: state.mru_rank_for_entity(&scoped),
            command: PaletteCommand::OpenEntity { scoped, page: None },
            show_when_empty: false,
            sort_order: next_order(),
        });
    }
}

fn push_entity_page_entries(
    entries: &mut Vec<PaletteEntry>,
    conn: &Connection,
    scoped: &ScopedEntity,
    counts: Option<&MessageCountDetails>,
    covered: &HashSet<(ScopedEntity, EntityPage)>,
    mru_rank: Option<usize>,
    next_order: &mut impl FnMut() -> usize,
) {
    for page in [
        EntityPage::Overview,
        EntityPage::Messages,
        EntityPage::DeadLetter,
        EntityPage::TransferDeadLetter,
    ] {
        if covered.contains(&(scoped.clone(), page)) {
            continue;
        }
        let title = if page == EntityPage::Overview {
            scoped.path.to_string()
        } else {
            format!("{} · {}", scoped.path, page.label())
        };
        let subtitle = entity_subtitle(&scoped.path, page, counts, None);
        let page_slug = match page {
            EntityPage::Overview => "overview",
            EntityPage::Messages => "messages",
            EntityPage::DeadLetter => "dlq",
            EntityPage::TransferDeadLetter => "transfer-dlq",
            EntityPage::Sessions => "sessions",
        };
        entries.push(PaletteEntry {
            id: format!(
                "entity:{}:{}:{}:{page_slug}",
                conn.profile_id,
                scoped.path.kind(),
                scoped.path
            ),
            kind: PaletteKind::Entity,
            title,
            subtitle,
            namespace_name: Some(conn.name.clone()),
            environment: conn.environment,
            icon: entity_icon(&scoped.path),
            badge: dlq_badge(page, counts),
            keywords: entity_keywords(conn, &scoped.path, Some(page), &[]),
            command: PaletteCommand::OpenEntity {
                scoped: scoped.clone(),
                page: Some(page),
            },
            show_when_empty: page == EntityPage::Overview,
            mru_rank,
            sort_order: next_order(),
        });
    }
}

/// Filter and rank entries deterministically for `query`.
///
/// Exact and prefix matches always rank ahead of substring and fuzzy
/// subsequence matches; recent targets receive a bounded boost within the same
/// match tier without overriding stronger text matches.
#[must_use]
pub fn rank_entries(entries: Vec<PaletteEntry>, query: &str) -> Vec<PaletteMatch> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        let mut results: Vec<PaletteMatch> = entries
            .into_iter()
            .filter(|entry| entry.show_when_empty)
            .map(|entry| PaletteMatch { entry, score: 0 })
            .collect();
        results.sort_by(|a, b| {
            a.entry
                .kind
                .cmp(&b.entry.kind)
                .then_with(
                    || match (a.entry.kind, a.entry.mru_rank, b.entry.mru_rank) {
                        (PaletteKind::OpenTab | PaletteKind::RecentTarget, left, right) => {
                            mru_order(left, right)
                        }
                        _ => std::cmp::Ordering::Equal,
                    },
                )
                .then_with(|| a.entry.sort_order.cmp(&b.entry.sort_order))
                .then_with(|| a.entry.id.cmp(&b.entry.id))
        });
        return results;
    }

    let query_lower = trimmed.to_lowercase();
    let tokens: Vec<&str> = query_lower.split_whitespace().collect();
    let normalized_query = tokens.join(" ");

    let mut matches: Vec<PaletteMatch> = entries
        .into_iter()
        .filter_map(|entry| {
            let score = score_entry(&entry, &normalized_query, &tokens)?;
            Some(PaletteMatch { entry, score })
        })
        .collect();

    matches.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| mru_order(a.entry.mru_rank, b.entry.mru_rank))
            .then_with(|| a.entry.kind.cmp(&b.entry.kind))
            .then_with(|| {
                a.entry
                    .title
                    .to_lowercase()
                    .cmp(&b.entry.title.to_lowercase())
            })
            .then_with(|| {
                a.entry
                    .namespace_name
                    .as_deref()
                    .unwrap_or("")
                    .to_lowercase()
                    .cmp(
                        &b.entry
                            .namespace_name
                            .as_deref()
                            .unwrap_or("")
                            .to_lowercase(),
                    )
            })
            .then_with(|| a.entry.id.cmp(&b.entry.id))
    });

    matches
}

fn mru_order(left: Option<usize>, right: Option<usize>) -> std::cmp::Ordering {
    match (left, right) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

/// Minimum score for an interior substring match (strictly above fuzzy matches).
const SUBSTRING_FLOOR: i32 = 800;

/// Score a single lowercase haystack against a lowercase needle.
///
/// Tier invariants (strictly non-overlapping, with >= 300-point gaps so
/// bounded MRU + kind boosts up to +84 never invert match tiers):
/// - Exact match: `2000`
/// - Prefix match: `1600..=1700`
/// - Word/segment boundary substring match: `1200..=1300`
/// - Interior substring match: `800..=900`
/// - Fuzzy subsequence match: `100..=420`
#[must_use]
pub fn match_field(haystack_lower: &str, needle_lower: &str) -> Option<i32> {
    if needle_lower.is_empty() || haystack_lower.is_empty() {
        return None;
    }
    if haystack_lower == needle_lower {
        return Some(2_000);
    }
    if haystack_lower.starts_with(needle_lower) {
        let extra = saturating_i32(
            haystack_lower
                .chars()
                .count()
                .saturating_sub(needle_lower.chars().count()),
        );
        return Some((1_700 - extra.min(100)).max(1_600));
    }
    if let Some(pos) = find_word_boundary_match(haystack_lower, needle_lower) {
        let pos_penalty = saturating_i32(pos).min(100);
        return Some((1_300 - pos_penalty).max(1_200));
    }
    if let Some(byte_pos) = haystack_lower.find(needle_lower) {
        let char_pos = haystack_lower[..byte_pos].chars().count();
        let pos_penalty = saturating_i32(char_pos).min(100);
        return Some((900 - pos_penalty).max(SUBSTRING_FLOOR));
    }
    score_subsequence(haystack_lower, needle_lower)
}

fn find_word_boundary_match(haystack: &str, needle: &str) -> Option<usize> {
    let mut start_byte = 0;
    while let Some(rel) = haystack[start_byte..].find(needle) {
        let byte_idx = start_byte + rel;
        if let Some(prev) = haystack[..byte_idx].chars().next_back()
            && is_separator(prev)
        {
            return Some(haystack[..byte_idx].chars().count());
        }
        let step = haystack[byte_idx..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        start_byte = byte_idx + step;
        if start_byte >= haystack.len() {
            break;
        }
    }
    None
}

fn score_subsequence(haystack: &str, needle: &str) -> Option<i32> {
    let hay_chars: Vec<char> = haystack.chars().collect();
    let needle_chars: Vec<char> = needle.chars().collect();
    if needle_chars.len() > hay_chars.len() {
        return None;
    }

    // Reverse feasibility pass: `max_pos[k]` is the rightmost index in `hay_chars`
    // that can match `needle_chars[k]` while still leaving a valid match for `k+1..`.
    let mut max_pos = vec![0usize; needle_chars.len()];
    let mut hay_rev = hay_chars.len();
    for k in (0..needle_chars.len()).rev() {
        let wanted = needle_chars[k];
        let mut found = None;
        while hay_rev > 0 {
            hay_rev -= 1;
            if hay_chars[hay_rev] == wanted {
                found = Some(hay_rev);
                break;
            }
        }
        max_pos[k] = found?;
    }

    // Prefer word-boundary anchors for the first matching character so fuzzy
    // queries like "oc" match "order-capture" cleanly, while guaranteeing every
    // valid subsequence within `0..=max_pos[0]` is scored.
    let mut best: Option<i32> = None;
    let first = needle_chars[0];
    for (start_idx, &ch) in hay_chars.iter().enumerate().take(max_pos[0] + 1) {
        if ch != first {
            continue;
        }
        if start_idx > 0 && !is_separator(hay_chars[start_idx - 1]) && best.is_some() {
            continue;
        }
        if let Some(candidate) =
            greedy_subsequence_from(&hay_chars, &needle_chars, start_idx, &max_pos)
        {
            best = Some(best.map_or(candidate, |prev| prev.max(candidate)));
        }
    }
    best
}

fn greedy_subsequence_from(
    hay: &[char],
    needle: &[char],
    start_idx: usize,
    max_pos: &[usize],
) -> Option<i32> {
    let mut score = 220i32;
    let mut prev_match = start_idx;
    if start_idx == 0 {
        score += 40;
    } else if is_separator(hay[start_idx - 1]) {
        score += 28;
    } else {
        score -= saturating_i32(start_idx).min(40);
    }

    let mut hay_idx = start_idx + 1;
    let mut consecutive = 0i32;
    for (offset, &wanted) in needle[1..].iter().enumerate() {
        let limit = max_pos[offset + 1];
        let mut earliest: Option<usize> = None;
        let mut anchored: Option<usize> = None;
        for (idx, &ch) in hay.iter().enumerate().take(limit + 1).skip(hay_idx) {
            if ch == wanted {
                earliest.get_or_insert(idx);
                if idx == prev_match + 1 || (idx > 0 && is_separator(hay[idx - 1])) {
                    anchored = Some(idx);
                    break;
                }
            }
        }
        let matched = anchored.or(earliest)?;
        if matched == prev_match + 1 {
            consecutive += 1;
            score += 24 + (consecutive * 4).min(24);
        } else {
            consecutive = 0;
            let gap = saturating_i32(matched - prev_match - 1);
            if matched > 0 && is_separator(hay[matched - 1]) {
                score += 18 - gap.min(18);
            } else {
                score -= (gap * 4).min(36);
            }
        }
        prev_match = matched;
        hay_idx = matched + 1;
    }

    let span = prev_match + 1 - start_idx;
    let excess_span = saturating_i32(span.saturating_sub(needle.len()));
    score -= (excess_span * 3).min(60);

    // Strictly below substring match floor (800).
    Some(score.clamp(100, 420))
}

fn score_entry(entry: &PaletteEntry, normalized_query: &str, tokens: &[&str]) -> Option<i32> {
    if tokens.is_empty() {
        return Some(0);
    }

    let title_lower = entry.title.to_lowercase();
    let ns_lower = entry.namespace_name.as_deref().map(str::to_lowercase);
    let env_lower = entry.environment.map(|env| env.label().to_lowercase());
    let subtitle_lower = entry.subtitle.to_lowercase();
    let keywords_lower: Vec<String> = entry.keywords.iter().map(|k| k.to_lowercase()).collect();

    // Every token must match at least one searchable field.
    let mut total = 0i32;
    let mut matched_title = false;
    let mut matched_secondary = false;
    for token in tokens {
        let title_score = match_field(&title_lower, token);
        let secondary_score = best_secondary_match(
            ns_lower.as_deref(),
            env_lower.as_deref(),
            &subtitle_lower,
            &keywords_lower,
            token,
        );
        let token_best = match (title_score, secondary_score) {
            (Some(t), Some(s)) => {
                if t >= s {
                    matched_title = true;
                    t
                } else {
                    matched_secondary = true;
                    s
                }
            }
            (Some(t), None) => {
                matched_title = true;
                t
            }
            (None, Some(s)) => {
                matched_secondary = true;
                s
            }
            (None, None) => return None,
        };
        total += token_best;
    }

    let token_count = saturating_i32(tokens.len()).max(1);
    let mut score = total / token_count;

    if tokens.len() > 1 {
        if let Some(full_title) = match_field(&title_lower, normalized_query)
            .filter(|&phrase_score| phrase_score >= SUBSTRING_FLOOR)
        {
            // Direct substring/prefix/exact phrase match on the title (e.g. "open dashboard").
            score = score.max(full_title) + 120;
        } else if matched_title && matched_secondary {
            // Reward cross-field narrowing (e.g. "west orders", "orders dlq").
            score += 45;
        }
    }

    // Bounded contextual boosts (max +84) stay strictly smaller than inter-tier
    // gaps (>= 300 points) so recency/kind never lets a weaker tier outrank a
    // stronger text match.
    if let Some(rank) = entry.mru_rank {
        let boost = saturating_i32(MAX_RECENT_TARGETS.saturating_sub(rank)) * 5;
        score += boost.min(60);
    }
    score += match entry.kind {
        PaletteKind::OpenTab => 24,
        PaletteKind::RecentTarget => 18,
        PaletteKind::SavedView => 16,
        PaletteKind::Action => 12,
        PaletteKind::Entity => {
            if entry.show_when_empty {
                8
            } else {
                0
            }
        }
    };

    Some(score)
}

fn best_secondary_match(
    ns_lower: Option<&str>,
    env_lower: Option<&str>,
    subtitle_lower: &str,
    keywords_lower: &[String],
    token: &str,
) -> Option<i32> {
    let mut best: Option<i32> = None;
    let mut consider = |raw: Option<i32>, scale_num: i32, scale_den: i32| {
        if let Some(score) = raw {
            let scaled = (score * scale_num) / scale_den;
            best = Some(best.map_or(scaled, |prev| prev.max(scaled)));
        }
    };

    if let Some(ns) = ns_lower {
        consider(match_field(ns, token), 72, 100);
    }
    if let Some(env) = env_lower {
        consider(match_field(env, token), 70, 100);
    }
    for kw in keywords_lower {
        consider(match_field(kw, token), 68, 100);
    }
    consider(match_field(subtitle_lower, token), 62, 100);

    best
}

fn entity_affected_by_delete(candidate: &ScopedEntity, deleted: &ScopedEntity) -> bool {
    if candidate.ns != deleted.ns {
        return false;
    }
    if candidate.path == deleted.path {
        return true;
    }
    match (&deleted.path, &candidate.path) {
        (
            EntityPath::Topic(deleted_topic),
            EntityPath::Subscription { topic, .. } | EntityPath::Rule { topic, .. },
        ) => topic == deleted_topic,
        (
            EntityPath::Subscription {
                topic: deleted_topic,
                name: deleted_sub,
            },
            EntityPath::Rule {
                topic,
                subscription,
                ..
            },
        ) => topic == deleted_topic && subscription == deleted_sub,
        _ => false,
    }
}

fn is_separator(ch: char) -> bool {
    matches!(ch, ' ' | '-' | '_' | '/' | '.' | '·' | ':')
}

fn saturating_i32(value: usize) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

fn is_message_capable(path: &EntityPath) -> bool {
    matches!(path, EntityPath::Queue(_) | EntityPath::Subscription { .. })
}

fn clamp_entity_page(path: &EntityPath, page: EntityPage) -> EntityPage {
    if is_message_capable(path) {
        page
    } else {
        EntityPage::Overview
    }
}

fn entity_icon(path: &EntityPath) -> Icon {
    match path {
        EntityPath::Queue(_) => Icon::Inbox,
        EntityPath::Topic(_) => Icon::Radio,
        EntityPath::Subscription { .. } => Icon::Mail,
        EntityPath::Rule { .. } => Icon::Filter,
    }
}

fn lookup_counts<'a>(conn: &'a Connection, path: &EntityPath) -> Option<&'a MessageCountDetails> {
    match path {
        EntityPath::Queue(name) => match &conn.tree.queues {
            Loadable::Loaded(queues) => queues
                .iter()
                .find(|q| q.properties.name == *name)
                .map(|q| &q.runtime.count_details),
            _ => None,
        },
        EntityPath::Subscription { topic, name } => match conn.tree.subscriptions.get(topic) {
            Some(Loadable::Loaded(subs)) => subs
                .iter()
                .find(|s| s.properties.name == *name)
                .map(|s| &s.runtime.count_details),
            _ => None,
        },
        EntityPath::Topic(_) | EntityPath::Rule { .. } => None,
    }
}

fn dlq_badge(page: EntityPage, counts: Option<&MessageCountDetails>) -> Option<String> {
    if page == EntityPage::DeadLetter {
        counts
            .filter(|c| c.dead_letter > 0)
            .map(|c| format!("{} DLQ", c.dead_letter))
    } else {
        None
    }
}

fn entity_subtitle(
    path: &EntityPath,
    page: EntityPage,
    counts: Option<&MessageCountDetails>,
    prefix: Option<&str>,
) -> String {
    let kind = match path {
        EntityPath::Queue(_) => "Queue",
        EntityPath::Topic(_) => "Topic",
        EntityPath::Subscription { .. } => "Subscription",
        EntityPath::Rule { .. } => "Rule",
    };
    let mut parts = Vec::new();
    if let Some(prefix) = prefix {
        parts.push(prefix.to_owned());
    }
    parts.push(kind.to_owned());
    parts.push(page.label().to_owned());
    if let Some(c) = counts
        && (c.active > 0 || c.dead_letter > 0 || c.scheduled > 0)
    {
        let mut metric_parts = Vec::new();
        if c.active > 0 {
            metric_parts.push(format!("{} active", c.active));
        }
        if c.dead_letter > 0 {
            metric_parts.push(format!("{} DLQ", c.dead_letter));
        }
        if c.scheduled > 0 {
            metric_parts.push(format!("{} scheduled", c.scheduled));
        }
        parts.push(metric_parts.join(", "));
    }
    parts.join(" · ")
}

fn entity_keywords(
    conn: &Connection,
    path: &EntityPath,
    page: Option<EntityPage>,
    extra: &[&str],
) -> Vec<String> {
    let mut keywords = Vec::new();
    keywords.push(path.kind().to_owned());
    keywords.push(path.name().to_owned());
    if let EntityPath::Subscription { topic, .. } = path {
        keywords.push(topic.clone());
    }
    if let Some(page) = page {
        keywords.push(page.label().to_owned());
        match page {
            EntityPage::Messages => keywords.push("msg".to_owned()),
            EntityPage::DeadLetter => {
                keywords.push("dlq".to_owned());
                keywords.push("deadletter".to_owned());
            }
            EntityPage::TransferDeadLetter => keywords.push("transfer dlq".to_owned()),
            EntityPage::Overview | EntityPage::Sessions => {}
        }
    }
    push_connection_keywords(conn, &mut keywords);
    for &item in extra {
        keywords.push(item.to_owned());
    }
    keywords
}

fn column_label(column: MessageColumn) -> &'static str {
    column.label()
}

fn triage_view_subtitle(preset: &TriageView) -> String {
    let mut parts = vec!["Loaded messages".to_owned()];
    let query = preset.settings.table.query.trim();
    if !query.is_empty() {
        let filter = match preset.settings.table.scope {
            Some(column) => format!("{} contains \"{query}\"", column_label(column)),
            None => format!("search \"{query}\""),
        };
        parts.push(filter);
    }
    if preset.settings.table.search_body {
        parts.push("+ body".to_owned());
    }
    if let Some(sort) = preset.settings.table.sort {
        let arrow = match sort.direction {
            sift_core::config::SortDirection::Ascending => "↑",
            sift_core::config::SortDirection::Descending => "↓",
        };
        parts.push(format!("sort {} {arrow}", column_label(sort.column)));
    }
    let hidden = preset.settings.table.hidden.len();
    if hidden > 0 {
        let unit = if hidden == 1 { "col" } else { "cols" };
        parts.push(format!("{hidden} hidden {unit}"));
    }
    let shown = preset
        .settings
        .table
        .shown
        .iter()
        .filter(|col| col.is_opt_in())
        .count();
    if shown > 0 {
        let unit = if shown == 1 {
            "extra col"
        } else {
            "extra cols"
        };
        parts.push(format!("+{shown} {unit}"));
    }
    let count = preset
        .settings
        .peek_count
        .clamp(MIN_FETCH_COUNT, MAX_FETCH_COUNT);
    parts.push(format!("count {count}"));
    parts.join(" · ")
}

fn triage_view_keywords(conn: &Connection, preset: &TriageView) -> Vec<String> {
    let mut keywords = vec![
        "triage".into(),
        "view".into(),
        "saved".into(),
        "preset".into(),
        "filter".into(),
        "loaded".into(),
    ];
    let query = preset.settings.table.query.trim();
    if !query.is_empty() {
        keywords.push(query.to_owned());
    }
    if let Some(column) = preset.settings.table.scope {
        keywords.push(column_label(column).to_owned());
    }
    push_connection_keywords(conn, &mut keywords);
    keywords
}

fn push_connection_keywords(conn: &Connection, out: &mut Vec<String>) {
    if let Some(info) = &conn.info
        && !info.name.is_empty()
        && info.name != conn.name
    {
        out.push(info.name.clone());
    }
}

fn sendable_target(path: &EntityPath) -> Option<EntityPath> {
    match path {
        EntityPath::Queue(_) | EntityPath::Topic(_) => Some(path.clone()),
        EntityPath::Subscription { topic, .. } => Some(EntityPath::Topic(topic.clone())),
        EntityPath::Rule { .. } => None,
    }
}

fn resolve_compose_target(
    ctx: &PaletteContext<'_>,
    state: &CommandPaletteState,
    connected: &HashMap<NamespaceId, &Connection>,
) -> Option<(NamespaceId, EntityPath)> {
    // 1. Active entity (or its parent topic when on a subscription).
    if let Some(active) = &ctx.active_entity
        && let Some(target) = sendable_target(&active.path)
        && connected
            .get(&active.ns)
            .is_some_and(|conn| conn.allows_entity(&target))
    {
        return Some((active.ns, target));
    }

    // 2. Most recently visited connected sendable target.
    for recent in &state.recent {
        if let RecentTarget::Entity { scoped, .. } = recent
            && let Some(target) = sendable_target(&scoped.path)
            && connected
                .get(&scoped.ns)
                .is_some_and(|conn| conn.allows_entity(&target))
        {
            return Some((scoped.ns, target));
        }
    }

    // 3. First loaded queue or topic in a connected namespace.
    for conn in ctx.connections.iter().filter(|conn| conn.is_connected()) {
        if let Some(scope @ (EntityPath::Queue(_) | EntityPath::Topic(_))) = &conn.scope {
            return Some((conn.profile_id, scope.clone()));
        }
        if let Loadable::Loaded(queues) = &conn.tree.queues
            && let Some(first) = queues
                .iter()
                .min_by(|a, b| a.properties.name.cmp(&b.properties.name))
        {
            return Some((
                conn.profile_id,
                EntityPath::Queue(first.properties.name.clone()),
            ));
        }
        if let Loadable::Loaded(topics) = &conn.tree.topics
            && let Some(first) = topics
                .iter()
                .min_by(|a, b| a.properties.name.cmp(&b.properties.name))
        {
            return Some((
                conn.profile_id,
                EntityPath::Topic(first.properties.name.clone()),
            ));
        }
    }

    None
}

fn current_namespace<'a>(ctx: &'a PaletteContext<'_>) -> Option<&'a Connection> {
    let mut connected = ctx.connections.iter().filter(|conn| conn.is_connected());
    if let Some(active) = &ctx.active_entity {
        return connected.find(|conn| conn.profile_id == active.ns);
    }
    let only = connected.next()?;
    connected.next().is_none().then_some(only)
}

#[derive(Default)]
struct LoadedCoverage {
    topic_branches: usize,
    loaded_branches: usize,
    has_unloaded_lists: bool,
    has_messaging_only: bool,
    has_entities: bool,
}

impl LoadedCoverage {
    fn for_namespace(connections: &[Connection], namespace: Option<NamespaceId>) -> Self {
        let mut coverage = Self::default();
        for conn in connections
            .iter()
            .filter(|conn| conn.is_connected() && namespace.is_none_or(|ns| conn.profile_id == ns))
        {
            if !conn.can_manage() {
                coverage.has_messaging_only = true;
                continue;
            }
            if let Loadable::Loaded(queues) = &conn.tree.queues {
                coverage.has_entities |= !queues.is_empty();
            } else {
                coverage.has_unloaded_lists = true;
            }
            if let Loadable::Loaded(topics) = &conn.tree.topics {
                coverage.has_entities |= !topics.is_empty();
                coverage.topic_branches += topics.len();
                coverage.loaded_branches += topics
                    .iter()
                    .filter(|topic| {
                        matches!(
                            conn.tree.subscriptions.get(&topic.properties.name),
                            Some(Loadable::Loaded(_))
                        )
                    })
                    .count();
            } else {
                coverage.has_unloaded_lists = true;
            }
            coverage.has_entities |= conn.tree.subscriptions.values().any(
                |branch| matches!(branch, Loadable::Loaded(subscriptions) if !subscriptions.is_empty()),
            );
        }
        coverage
    }

    fn has_unloaded_branches(&self) -> bool {
        self.loaded_branches < self.topic_branches
    }
}

fn entity_in_scope(entry: &PaletteEntry, namespace: Option<NamespaceId>) -> bool {
    let Some(namespace) = namespace else {
        return true;
    };
    entry.kind != PaletteKind::Entity
        || matches!(&entry.command, PaletteCommand::OpenEntity { scoped, .. } if scoped.ns == namespace)
}

fn show_entity_scope(
    ui: &mut egui::Ui,
    state: &mut CommandPaletteState,
    ctx: &PaletteContext<'_>,
    input_id: egui::Id,
) -> (LoadedCoverage, bool) {
    let current = current_namespace(ctx);
    if state
        .entity_namespace
        .is_some_and(|id| current.is_none_or(|conn| conn.profile_id != id))
    {
        state.entity_namespace = None;
        state.selected = 0;
        state.scroll_to_selected = true;
    }
    let scope_focused = ui
        .horizontal_wrapped(|ui| {
            ui.label(RichText::new("Loaded entities").small().strong());
            let previous = state.entity_namespace;
            let mut focused = ui
                .selectable_value(&mut state.entity_namespace, None, "All connections")
                .has_focus();
            if let Some(conn) = current {
                let label = format!("Current namespace: {}", conn.name);
                focused |= ui
                    .selectable_value(&mut state.entity_namespace, Some(conn.profile_id), label)
                    .has_focus();
            } else {
                ui.add_enabled(false, egui::Button::new("Current namespace"))
                    .on_disabled_hover_text("Focus an entity tab to choose its connection.");
            }
            if previous != state.entity_namespace {
                state.selected = 0;
                state.scroll_to_selected = true;
                ui.memory_mut(|mem| mem.request_focus(input_id));
            }
            focused
        })
        .inner;
    let coverage = LoadedCoverage::for_namespace(ctx.connections, state.entity_namespace);
    ui.horizontal_wrapped(|ui| {
        if coverage.topic_branches != 0 {
            ui.label(
                RichText::new(format!(
                    "{} of {} topic branches loaded",
                    coverage.loaded_branches, coverage.topic_branches
                ))
                .small()
                .weak(),
            );
        }
        if coverage.has_unloaded_lists {
            ui.label(
                RichText::new("Some queue or topic lists are not loaded.")
                    .small()
                    .weak(),
            );
        }
        if coverage.has_messaging_only {
            ui.weak("Namespace lists are unavailable on messaging-only connections.");
        }
    });
    (coverage, scope_focused)
}

fn show_destination(ui: &mut egui::Ui, entry: &PaletteEntry, ctx: &PaletteContext<'_>) {
    let (scoped, page) = match &entry.command {
        PaletteCommand::OpenEntity { scoped, page } => {
            (scoped, page.unwrap_or(EntityPage::Overview))
        }
        PaletteCommand::FocusTab(
            OpenTabTarget::Docked(TabId::Entity(scoped)) | OpenTabTarget::PoppedOut(scoped),
        ) => (
            scoped,
            ctx.open_entities
                .get(scoped)
                .map_or(EntityPage::Overview, |tab| tab.page),
        ),
        _ => return,
    };
    if let Some(namespace) = &entry.namespace_name {
        ui.weak(format!(
            "Open {} · {namespace} / {}",
            page.label(),
            scoped.path
        ));
    }
}

/// Render the Ctrl+K command palette modal and return any chosen command.
#[allow(clippy::too_many_lines)] // Modal input handling, list rendering, and footer belong together.
pub fn show(
    ctx: &egui::Context,
    state: &mut CommandPaletteState,
    palette_ctx: &PaletteContext<'_>,
    surface: PaletteSurface,
) -> Option<PaletteCommand> {
    if !state.is_open() {
        return None;
    }

    // Consume modal-level navigation/dismiss keys before TextEdit sees them so
    // a single Escape closes immediately, Up/Down move selection without moving
    // the text cursor, and Enter dispatches on the first press.
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
        state.dismiss(ctx);
        return None;
    }

    let mut down_steps = 0usize;
    while ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowDown)) {
        down_steps += 1;
    }
    let mut up_steps = 0usize;
    while ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::ArrowUp)) {
        up_steps += 1;
    }
    let entries = build_entries_for(palette_ctx, state, surface);
    let enabled = |command: &PaletteCommand| {
        let PaletteCommand::PeekMessages { ns, source } = command else {
            return true;
        };
        let target = ScopedEntity::new(*ns, source.entity.clone());
        palette_ctx.open_entities.get(&target).is_none_or(|tab| {
            let view = match source.sub_queue {
                MessageSubQueue::Main => &tab.main,
                MessageSubQueue::DeadLetter => &tab.dead_letter,
                MessageSubQueue::TransferDeadLetter => &tab.transfer_dead_letter,
            };
            !view.needs_fetch_acknowledgement()
        })
    };
    let mut activated: Option<PaletteCommand> = None;
    let modal_id = egui::Id::new("command-palette");
    let input_id = modal_id.with("query");
    let width = (ctx.content_rect().width() - 32.0).clamp(320.0, 580.0);
    let style = ctx.global_style();
    let backdrop_color = if style.visuals.dark_mode {
        Color32::from_black_alpha(120)
    } else {
        Color32::from_black_alpha(64)
    };
    let modal_frame = egui::Frame::popup(&style)
        .inner_margin(Margin::same(12))
        .corner_radius(CornerRadius::same(10));

    let modal = egui::Modal::new(modal_id)
        .area(
            egui::Modal::default_area(modal_id)
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 56.0)),
        )
        .backdrop_color(backdrop_color)
        .frame(modal_frame)
        .show(ctx, |ui| {
            ui.set_width(width);

            // Search bar row: run TextEdit and Clear before ranking so the
            // list, match counts, arrow bounds, and Enter all reflect edits on
            // the same frame without lag or stale repaints.
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 28.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.label(RichText::new(icon(Icon::Search)).size(15.0).weak());
                    let clear_reserve = if state.query.is_empty() { 40.0 } else { 66.0 };
                    let input_width = (ui.available_width() - clear_reserve).max(120.0);
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut state.query)
                            .id(input_id)
                            .hint_text(SEARCH_PLACEHOLDER)
                            .font(egui::FontId::proportional(15.0))
                            .desired_width(input_width)
                            .vertical_align(egui::Align::Center)
                            .frame(egui::Frame::NONE)
                            .return_key(None),
                    );
                    if state.focus_requested {
                        response.request_focus();
                        state.focus_requested = false;
                    }
                    if response.changed() {
                        state.selected = 0;
                        state.scroll_to_selected = true;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new("Esc").small().weak().monospace());
                        if !state.query.is_empty()
                            && ui
                                .small_button(icon(Icon::X))
                                .on_hover_text("Clear search")
                                .clicked()
                        {
                            // Keyboard activation of Clear must not also open the new first result.
                            ui.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
                            state.query.clear();
                            state.selected = 0;
                            state.focus_requested = true;
                            state.scroll_to_selected = true;
                            ui.ctx().request_repaint();
                        }
                    });
                },
            );

            let (coverage, scope_focused) = show_entity_scope(ui, state, palette_ctx, input_id);
            // Allow an Enter press on a focused scope button to change scope,
            // without also dispatching the highlighted search result.
            let enter_pressed = !scope_focused
                && ui.ctx().input_mut(|input| input.consume_key(Modifiers::NONE, Key::Enter));
            let mut entries = entries;
            entries.retain(|entry| entity_in_scope(entry, state.entity_namespace));
            let ranked = rank_entries(entries, &state.query);
            let total_matches = ranked.len();
            let visible_len = total_matches.min(MAX_VISIBLE_RESULTS);
            if visible_len == 0 {
                state.selected = 0;
            } else if state.selected >= visible_len {
                state.selected = visible_len - 1;
            }

            if visible_len > 0 && (down_steps > 0 || up_steps > 0) {
                for _ in 0..down_steps {
                    state.selected = (state.selected + 1) % visible_len;
                }
                for _ in 0..up_steps {
                    state.selected = if state.selected == 0 {
                        visible_len - 1
                    } else {
                        state.selected - 1
                    };
                }
                state.scroll_to_selected = true;
                ui.memory_mut(|mem| mem.move_focus(egui::FocusDirection::None));
            }

            if enter_pressed && let Some(chosen) = ranked.get(state.selected) && enabled(&chosen.entry.command) {
                activated = Some(chosen.entry.command.clone());
            }

            ui.add_space(4.0);
            ui.separator();
            ui.add_space(4.0);

            // Results list.
            if visible_len == 0 {
                ui.add_space(20.0);
                ui.vertical_centered(|ui| {
                    let message = if state.query.trim().is_empty() {
                        "No commands available."
                    } else if coverage.has_entities {
                        "No matches in loaded entities."
                    } else {
                        "No loaded entities in this scope."
                    };
                    ui.label(RichText::new(message).strong());
                    ui.add_space(4.0);
                    if coverage.has_unloaded_branches() {
                        ui.label(RichText::new(
                            "Expand a topic in the namespace tree to load its subscriptions.",
                        ).small().weak());
                    }
                    ui.label(
                        RichText::new(
                            "Try a queue, topic, subscription, namespace, environment, or action name.",
                        )
                        .weak()
                        .small(),
                    );
                });
                ui.add_space(20.0);
            } else {
                let grouped = state.query.trim().is_empty();
                let scroll_to_selected = state.scroll_to_selected;
                state.scroll_to_selected = false;
                let max_list_height = (ctx.content_rect().height() - 230.0).clamp(180.0, 390.0);

                egui::ScrollArea::vertical()
                    .id_salt("command-palette-results")
                    .max_height(max_list_height)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        let mut last_section: Option<PaletteKind> = None;
                        for (index, item) in ranked.iter().take(visible_len).enumerate() {
                            if grouped && last_section != Some(item.entry.kind) {
                                if last_section.is_some() {
                                    ui.add_space(6.0);
                                }
                                ui.label(
                                    RichText::new(item.entry.kind.section_label())
                                        .small()
                                        .strong()
                                        .weak(),
                                );
                                ui.add_space(2.0);
                                last_section = Some(item.entry.kind);
                            }

                            let is_selected = index == state.selected;
                            let row = if enabled(&item.entry.command) {
                                render_row(ui, &item.entry, is_selected)
                            } else {
                                ui.add_enabled_ui(false, |ui| render_row(ui, &item.entry, is_selected))
                                    .inner.on_disabled_hover_text("Acknowledge the Receive and Delete warning before peeking.")
                            };
                            if is_selected && scroll_to_selected {
                                row.scroll_to_me(None);
                            }
                            if row.clicked() {
                                state.selected = index;
                                activated = Some(item.entry.command.clone());
                            }
                        }

                        if total_matches > visible_len {
                            ui.add_space(6.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Showing top {visible_len} of {total_matches} matches — type more to narrow"
                                    ))
                                    .small()
                                    .weak(),
                                );
                            });
                        }
                    });
            }

            ui.add_space(4.0);
            ui.separator();
            ui.add_space(2.0);

            if let Some(item) = ranked.get(state.selected) {
                show_destination(ui, &item.entry, palette_ctx);
            }

            // Footer hints + count.
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "{} Navigate   {} Open   Esc Close",
                        icon(Icon::ArrowUpDown),
                        icon(Icon::CornerDownLeft),
                    ))
                    .small()
                    .weak(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let count_text = if state.query.trim().is_empty() {
                        format!("{total_matches} items")
                    } else if total_matches == 1 {
                        "1 match".to_owned()
                    } else {
                        format!("{total_matches} matches")
                    };
                    ui.label(RichText::new(count_text).small().weak());
                });
            });
        });

    if let Some(command) = activated {
        state.close();
        return Some(command);
    }

    if modal.should_close() {
        state.dismiss(ctx);
    }

    None
}

struct RowColors {
    fill: Color32,
    stroke: Stroke,
    title: Color32,
    muted: Color32,
}

fn row_colors(ui: &egui::Ui, is_selected: bool, hovered: bool) -> RowColors {
    use super::theme::{current, rgb};
    let active = current(ui.ctx());
    let p = active.palette();
    let (fill, stroke) = if is_selected {
        (
            ui.visuals().selection.bg_fill,
            Stroke::new(1.0, rgb(p.selection_border)),
        )
    } else if hovered {
        (ui.visuals().widgets.hovered.bg_fill, Stroke::NONE)
    } else {
        (Color32::TRANSPARENT, Stroke::NONE)
    };
    let (title, muted) = if is_selected {
        (rgb(p.selection_fg), rgb(p.selection_muted))
    } else {
        (ui.visuals().text_color(), ui.visuals().weak_text_color())
    };
    RowColors {
        fill,
        stroke,
        title,
        muted,
    }
}

fn render_row(ui: &mut egui::Ui, entry: &PaletteEntry, is_selected: bool) -> egui::Response {
    let row_id = ui.make_persistent_id(("palette-row", &entry.id));
    let clip_rect = ui.clip_rect();
    let hover_pos = ui.ctx().input(|input| input.pointer.hover_pos());
    let prev_rect = ui.data(|data| data.get_temp::<egui::Rect>(row_id));
    let hovered = hover_pos
        .zip(prev_rect)
        .is_some_and(|(pos, rect)| rect.intersect(clip_rect).contains(pos));
    let colors = row_colors(ui, is_selected, hovered);

    let inner = egui::Frame::NONE
        .fill(colors.fill)
        .stroke(colors.stroke)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(0.0));
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(icon(entry.icon))
                        .color(colors.title)
                        .size(14.0),
                );
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(entry.kind.badge_label())
                                .small()
                                .color(colors.muted),
                        );
                        if let Some(badge) = &entry.badge {
                            let badge_color = if !is_selected && badge.ends_with("DLQ") {
                                ui.visuals().warn_fg_color
                            } else {
                                colors.muted
                            };
                            ui.label(
                                RichText::new(format!("[{badge}]"))
                                    .small()
                                    .color(badge_color),
                            );
                        }
                        if let Some(ns_name) = &entry.namespace_name {
                            ui.label(RichText::new(ns_name).small().color(colors.muted));
                            environment_badge::badge(ui, entry.environment);
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&entry.title).strong().color(colors.title),
                                )
                                .truncate(),
                            );
                        });
                    });
                    if !entry.subtitle.is_empty() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&entry.subtitle).small().color(colors.muted),
                            )
                            .truncate(),
                        );
                    }
                });
            });
        });

    let rect = inner.response.rect;
    ui.data_mut(|data| data.insert_temp(row_id, rect));
    let response = ui.interact(rect, row_id, egui::Sense::click());
    let accessible = match &entry.namespace_name {
        Some(ns) => format!("{} ({ns}) — {}", entry.title, entry.kind.badge_label()),
        None => format!("{} — {}", entry.title, entry.kind.badge_label()),
    };
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            response.enabled(),
            accessible.clone(),
        )
    });
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use sift_mgmt::{
        EntityRuntimeInfo, NamespaceInfo, QueueInfo, QueueProperties, SubscriptionInfo,
        SubscriptionProperties, TopicInfo, TopicProperties,
    };
    use uuid::Uuid;

    const EAST: NamespaceId = Uuid::from_u128(1);
    const WEST: NamespaceId = Uuid::from_u128(2);

    fn queue(name: &str, active: i64, dead_letter: i64) -> QueueInfo {
        QueueInfo {
            properties: QueueProperties {
                name: name.to_owned(),
                ..QueueProperties::default()
            },
            runtime: EntityRuntimeInfo {
                count_details: MessageCountDetails {
                    active,
                    dead_letter,
                    ..MessageCountDetails::default()
                },
                ..EntityRuntimeInfo::default()
            },
        }
    }

    fn topic(name: &str, subs: i64) -> TopicInfo {
        TopicInfo {
            properties: TopicProperties {
                name: name.to_owned(),
                ..TopicProperties::default()
            },
            subscription_count: subs,
            size_in_bytes: 0,
            scheduled_message_count: 0,
            missing: sift_mgmt::model::MissingTopicFields::default(),
            created_at: None,
            updated_at: None,
            accessed_at: None,
        }
    }

    fn subscription(
        topic_name: &str,
        name: &str,
        active: i64,
        dead_letter: i64,
    ) -> SubscriptionInfo {
        SubscriptionInfo {
            properties: SubscriptionProperties {
                topic: topic_name.to_owned(),
                name: name.to_owned(),
                ..SubscriptionProperties::default()
            },
            runtime: EntityRuntimeInfo {
                count_details: MessageCountDetails {
                    active,
                    dead_letter,
                    ..MessageCountDetails::default()
                },
                ..EntityRuntimeInfo::default()
            },
        }
    }

    fn sample_connections() -> Vec<Connection> {
        let mut east_subs = HashMap::new();
        east_subs.insert(
            "order-events".to_owned(),
            Loadable::Loaded(vec![
                subscription("order-events", "fulfillment", 9, 2),
                subscription("order-events", "analytics", 4, 0),
            ]),
        );

        vec![
            Connection {
                scope: None,
                scoped_session_required: false,
                profile_id: EAST,
                name: "East".to_owned(),
                environment: Some(ProfileEnvironment::Prod),
                generation: sift_backend::RequestId(0),
                info: Some(NamespaceInfo {
                    name: "orders-east".to_owned(),
                    ..NamespaceInfo::default()
                }),
                tree: crate::state::EntityTree {
                    queues: Loadable::Loaded(vec![
                        queue("orders", 14, 3),
                        queue("orders-archive", 0, 0),
                        queue("billing-retry", 2, 1),
                    ]),
                    topics: Loadable::Loaded(vec![topic("order-events", 2)]),
                    subscriptions: east_subs,
                    ..Default::default()
                },
            },
            Connection {
                scope: None,
                scoped_session_required: false,
                profile_id: WEST,
                name: "West".to_owned(),
                environment: Some(ProfileEnvironment::Staging),
                generation: sift_backend::RequestId(0),
                info: Some(NamespaceInfo {
                    name: "orders-west".to_owned(),
                    ..NamespaceInfo::default()
                }),
                tree: crate::state::EntityTree {
                    queues: Loadable::Loaded(vec![queue("orders", 1, 5)]),
                    ..Default::default()
                },
            },
        ]
    }

    #[test]
    fn field_scoring_orders_exact_prefix_word_substring_then_fuzzy() {
        let exact = match_field("orders", "orders").expect("exact");
        let prefix = match_field("orders-archive", "orders").expect("prefix");
        let word = match_field("retry-orders", "orders").expect("word boundary");
        let substr = match_field("reorders-queue", "orders").expect("interior substring");
        let fuzzy = match_field("o-r-d-e-r-s-queue", "orders").expect("fuzzy subsequence");

        assert!(
            exact > prefix,
            "exact ({exact}) must beat prefix ({prefix})"
        );
        assert!(
            prefix > word,
            "prefix ({prefix}) must beat word boundary ({word})"
        );
        assert!(
            word > substr,
            "word ({word}) must beat substring ({substr})"
        );
        assert!(
            substr > fuzzy,
            "substring ({substr}) must beat fuzzy ({fuzzy})"
        );
        assert_eq!(match_field("invoices", "orders"), None);
    }

    #[test]
    fn ranking_boosts_recent_targets_without_overriding_stronger_match_tiers() {
        let config = AppConfig::default();
        let connections = sample_connections();
        let dock = DockState::new(vec![TabId::Welcome]);
        let open_entities = HashMap::new();
        let mut state = CommandPaletteState::default();
        // Make `orders-archive` (prefix match for "orders") more recent than `orders` (exact match).
        state.record_entity_visit(
            &ScopedEntity::new(EAST, EntityPath::Queue("orders-archive".into())),
            EntityPage::Overview,
        );

        let ctx = PaletteContext {
            config: &config,
            connections: &connections,
            dock: &dock,
            popped_out: &[],
            open_entities: &open_entities,
            active_tab: Some(TabId::Welcome),
            active_entity: None,
        };
        let ranked = rank_entries(build_entries(&ctx, &state), "orders");
        assert_eq!(ranked[0].entry.title, "orders");

        // Between two exact matches (`East/orders` vs `West/orders`), MRU promotes West.
        state.record_entity_visit(
            &ScopedEntity::new(WEST, EntityPath::Queue("orders".into())),
            EntityPage::Overview,
        );
        let ranked = rank_entries(build_entries(&ctx, &state), "orders");
        assert_eq!(ranked[0].entry.title, "orders");
        assert_eq!(ranked[0].entry.namespace_name.as_deref(), Some("West"));
    }

    #[test]
    fn multi_token_query_disambiguates_namespaces_and_entity_pages() {
        let config = AppConfig::default();
        let connections = sample_connections();
        let dock = DockState::new(vec![TabId::Welcome]);
        let open_entities = HashMap::new();
        let state = CommandPaletteState::default();
        let ctx = PaletteContext {
            config: &config,
            connections: &connections,
            dock: &dock,
            popped_out: &[],
            open_entities: &open_entities,
            active_tab: Some(TabId::Welcome),
            active_entity: None,
        };

        let west_dlq = rank_entries(build_entries(&ctx, &state), "west orders dlq");
        assert!(!west_dlq.is_empty());
        assert_eq!(west_dlq[0].entry.namespace_name.as_deref(), Some("West"));
        assert_eq!(
            west_dlq[0].entry.command,
            PaletteCommand::OpenEntity {
                scoped: ScopedEntity::new(WEST, EntityPath::Queue("orders".into())),
                page: Some(EntityPage::DeadLetter),
            }
        );

        let prod_sub = rank_entries(build_entries(&ctx, &state), "prod fulfill msg");
        assert!(!prod_sub.is_empty());
        assert_eq!(prod_sub[0].entry.namespace_name.as_deref(), Some("East"));
        assert_eq!(
            prod_sub[0].entry.command,
            PaletteCommand::OpenEntity {
                scoped: ScopedEntity::new(
                    EAST,
                    EntityPath::Subscription {
                        topic: "order-events".into(),
                        name: "fulfillment".into(),
                    },
                ),
                page: Some(EntityPage::Messages),
            }
        );
    }

    #[test]
    fn mru_deduplicates_bounds_capacity_and_prunes_removed_targets() {
        let mut state = CommandPaletteState::default();
        for idx in 0..(MAX_RECENT_TARGETS + 5) {
            state.record_entity_visit(
                &ScopedEntity::new(EAST, EntityPath::Queue(format!("q-{idx}"))),
                EntityPage::Overview,
            );
        }
        assert_eq!(state.recent().len(), MAX_RECENT_TARGETS);
        assert_eq!(
            state.recent()[0],
            RecentTarget::Entity {
                scoped: ScopedEntity::new(
                    EAST,
                    EntityPath::Queue(format!("q-{}", MAX_RECENT_TARGETS + 4))
                ),
                page: EntityPage::Overview,
            }
        );

        // Re-visiting an existing entity promotes it to index 0 and updates its page without duplicating.
        let revisited = ScopedEntity::new(EAST, EntityPath::Queue("q-10".into()));
        state.record_entity_visit(&revisited, EntityPage::DeadLetter);
        assert_eq!(state.recent().len(), MAX_RECENT_TARGETS);
        assert_eq!(
            state.recent()[0],
            RecentTarget::Entity {
                scoped: revisited.clone(),
                page: EntityPage::DeadLetter,
            }
        );
        assert_eq!(
            state
                .recent()
                .iter()
                .filter(|item| matches!(item, RecentTarget::Entity { scoped, .. } if scoped == &revisited))
                .count(),
            1
        );

        // Removing a single entity or an entire namespace clears stale entries.
        state.record_entity_visit(
            &ScopedEntity::new(WEST, EntityPath::Queue("west-q".into())),
            EntityPage::Overview,
        );
        state.remove_entity(&revisited);
        assert!(state.mru_rank_for_entity(&revisited).is_none());

        state.remove_namespace(EAST);
        assert_eq!(state.recent().len(), 1);
        assert!(matches!(
            &state.recent()[0],
            RecentTarget::Entity { scoped, .. } if scoped.ns == WEST
        ));
    }

    #[test]
    fn empty_query_and_no_match_states_behave_cleanly() {
        let config = AppConfig::default();
        let connections = sample_connections();
        let east_orders = ScopedEntity::new(EAST, EntityPath::Queue("orders".into()));
        let dock = DockState::new(vec![TabId::Entity(east_orders.clone())]);
        let mut open_entities = HashMap::new();
        open_entities.insert(east_orders.clone(), EntityTabState::new(20));
        let mut state = CommandPaletteState::default();
        state.record_entity_visit(
            &ScopedEntity::new(EAST, EntityPath::Queue("billing-retry".into())),
            EntityPage::Messages,
        );
        state.record_entity_visit(&east_orders, EntityPage::Overview);

        let ctx = PaletteContext {
            config: &config,
            connections: &connections,
            dock: &dock,
            popped_out: &[],
            open_entities: &open_entities,
            active_tab: Some(TabId::Entity(east_orders.clone())),
            active_entity: Some(east_orders),
        };
        let empty_ranked = rank_entries(build_entries(&ctx, &state), "");
        assert!(!empty_ranked.is_empty());
        assert_eq!(empty_ranked[0].entry.kind, PaletteKind::OpenTab);
        assert!(
            empty_ranked
                .iter()
                .any(|m| m.entry.kind == PaletteKind::RecentTarget)
        );
        assert!(
            empty_ranked
                .iter()
                .any(|m| m.entry.kind == PaletteKind::Action)
        );
        assert!(
            empty_ranked
                .iter()
                .any(|m| m.entry.kind == PaletteKind::Entity)
        );

        // No duplicate `(East/orders, Overview)` row when already open as a tab.
        let east_orders_overview = empty_ranked
            .iter()
            .filter(|m| {
                m.entry.title == "orders" && m.entry.namespace_name.as_deref() == Some("East")
            })
            .count();
        assert_eq!(east_orders_overview, 1);

        let none = rank_entries(build_entries(&ctx, &state), "zzzz-nonexistent-target");
        assert!(none.is_empty());
    }

    #[test]
    fn disconnected_workspace_keeps_connect_and_hides_connected_only_actions() {
        let config = AppConfig {
            custom_themes: vec![sift_core::theme::CustomTheme {
                id: "dark".to_owned(),
                name: "Evening".to_owned(),
                mode: sift_core::theme::ThemeMode::Dark,
                palette: sift_core::theme::builtin_theme("sift-dark")
                    .unwrap()
                    .palette,
            }],
            ..AppConfig::default()
        };
        let dock = DockState::new(vec![TabId::Welcome]);
        let open_entities = HashMap::new();
        let state = CommandPaletteState::default();
        let ctx = PaletteContext {
            config: &config,
            connections: &[],
            dock: &dock,
            popped_out: &[],
            open_entities: &open_entities,
            active_tab: Some(TabId::Welcome),
            active_entity: None,
        };
        let ranked = rank_entries(build_entries(&ctx, &state), "");
        let commands: Vec<PaletteCommand> =
            ranked.iter().map(|m| m.entry.command.clone()).collect();
        assert_eq!(
            commands,
            vec![
                PaletteCommand::OpenConnectDialog,
                PaletteCommand::OpenSettings,
            ]
        );
        // Active theme is marked with the Active badge.
        let ranked = rank_entries(build_entries(&ctx, &state), "theme");
        let system_row = ranked
            .iter()
            .find(|m| m.entry.command == PaletteCommand::SetTheme(ThemePreference::System))
            .unwrap();
        assert_eq!(system_row.entry.badge.as_deref(), Some("Active"));
        let dark_row = ranked
            .iter()
            .find(|m| m.entry.command == PaletteCommand::SetTheme(ThemePreference::Dark))
            .unwrap();
        assert_eq!(dark_row.entry.badge, None);
        let custom = ranked
            .iter()
            .find(|m| m.entry.title == "Theme: Evening")
            .unwrap();
        assert_ne!(custom.entry.id, dark_row.entry.id);

        // Searching directly for theme or settings ranks the matching action first.
        let light = rank_entries(build_entries(&ctx, &state), "theme light");
        assert_eq!(
            light[0].entry.command,
            PaletteCommand::SetTheme(ThemePreference::Light)
        );
        let settings = rank_entries(build_entries(&ctx, &state), "settings");
        assert_eq!(settings[0].entry.command, PaletteCommand::OpenSettings);
    }

    #[test]
    fn context_actions_match_active_entity_capabilities() {
        let config = AppConfig::default();
        let connections = sample_connections();
        let sub = ScopedEntity::new(
            EAST,
            EntityPath::Subscription {
                topic: "order-events".into(),
                name: "fulfillment".into(),
            },
        );
        let dock = DockState::new(vec![TabId::Entity(sub.clone())]);
        let mut open_entities = HashMap::new();
        let mut sub_state = EntityTabState::new(20);
        sub_state.page = EntityPage::DeadLetter;
        open_entities.insert(sub.clone(), sub_state);
        let state = CommandPaletteState::default();
        let ctx = PaletteContext {
            config: &config,
            connections: &connections,
            dock: &dock,
            popped_out: &[],
            open_entities: &open_entities,
            active_tab: Some(TabId::Entity(sub.clone())),
            active_entity: Some(sub.clone()),
        };

        let entries = build_entries(&ctx, &state);
        // Active subscription on Dead-letter peeks DLQ and composes to its parent topic.
        assert!(entries.iter().any(|e| {
            e.command
                == PaletteCommand::PeekMessages {
                    ns: EAST,
                    source: MessageSource::dead_letter(sub.path.clone()),
                }
        }));
        assert!(entries.iter().any(|e| {
            e.command
                == PaletteCommand::ComposeMessage {
                    ns: EAST,
                    target: EntityPath::Topic("order-events".into()),
                }
        }));

        // Active topic cannot peek messages, only compose.
        let topic_entity = ScopedEntity::new(EAST, EntityPath::Topic("order-events".into()));
        let topic_dock = DockState::new(vec![TabId::Entity(topic_entity.clone())]);
        let topic_ctx = PaletteContext {
            config: &config,
            connections: &connections,
            dock: &topic_dock,
            popped_out: &[],
            open_entities: &open_entities,
            active_tab: Some(TabId::Entity(topic_entity.clone())),
            active_entity: Some(topic_entity),
        };
        let topic_entries = build_entries(&topic_ctx, &state);
        assert!(
            !topic_entries
                .iter()
                .any(|e| matches!(e.command, PaletteCommand::PeekMessages { .. }))
        );
        assert!(topic_entries.iter().any(|e| {
            e.command
                == PaletteCommand::ComposeMessage {
                    ns: EAST,
                    target: EntityPath::Topic("order-events".into()),
                }
        }));
    }

    #[test]
    fn fuzzy_subsequence_finds_feasible_matches_without_false_negatives() {
        for (haystack, needle) in [
            ("order-events", "oer"),
            ("notifications", "nit"),
            ("subscriptions", "sit"),
            ("payment-capture", "ptc"),
            ("analytics-engine", "aic"),
        ] {
            let score = match_field(haystack, needle)
                .unwrap_or_else(|| panic!("expected fuzzy match for ({haystack:?}, {needle:?})"));
            assert!(
                score < SUBSTRING_FLOOR,
                "fuzzy match ({score}) for ({haystack:?}, {needle:?}) must stay below substring floor"
            );
        }
        assert_eq!(match_field("order-events", "z"), None);
        assert_eq!(match_field("abc", "abcd"), None);
    }

    #[test]
    fn mru_and_kind_boosts_never_invert_match_tiers_and_normalize_phrase_spaces() {
        let make =
            |id: &str, title: &str, kind: PaletteKind, mru_rank: Option<usize>| PaletteEntry {
                id: id.into(),
                kind,
                title: title.into(),
                subtitle: String::new(),
                namespace_name: None,
                environment: None,
                icon: Icon::Inbox,
                badge: None,
                keywords: Vec::new(),
                command: PaletteCommand::OpenConnectDialog,
                show_when_empty: true,
                mru_rank,
                sort_order: 0,
            };

        // MRU-0 OpenTab with fuzzy match must NOT outrank non-recent interior substring.
        let ranked = rank_entries(
            vec![
                make("fuzzy", "o-r-d-e-r-s", PaletteKind::OpenTab, Some(0)),
                make("substr", "xxordersyy", PaletteKind::Entity, None),
            ],
            "orders",
        );
        assert_eq!(ranked[0].entry.id, "substr");

        // MRU-0 OpenTab with interior substring must NOT outrank non-recent word-boundary.
        let ranked = rank_entries(
            vec![
                make("substr", "xorders", PaletteKind::OpenTab, Some(0)),
                make("word", "retry-orders", PaletteKind::Entity, None),
            ],
            "orders",
        );
        assert_eq!(ranked[0].entry.id, "word");

        // MRU-0 OpenTab with word-boundary must NOT outrank non-recent prefix.
        let ranked = rank_entries(
            vec![
                make("word", "retry-orders", PaletteKind::OpenTab, Some(0)),
                make(
                    "prefix",
                    "orders-archive-long-name",
                    PaletteKind::Entity,
                    None,
                ),
            ],
            "orders",
        );
        assert_eq!(ranked[0].entry.id, "prefix");

        // Multi-space phrase matches exact title cleanly; weak fuzzy does not get phrase bonus.
        let ranked = rank_entries(
            vec![
                make("exact-phrase", "Open Dashboard", PaletteKind::Action, None),
                make(
                    "fuzzy-phrase",
                    "open-orders · dead-letter",
                    PaletteKind::Entity,
                    None,
                ),
            ],
            "open   dashboard",
        );
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].entry.id, "exact-phrase");
    }

    #[test]
    fn hierarchical_queue_and_subscription_with_same_display_have_distinct_ids() {
        let mut subs = HashMap::new();
        subs.insert(
            "orders".to_owned(),
            Loadable::Loaded(vec![subscription("orders", "retry", 1, 0)]),
        );
        let connections = vec![Connection {
            scope: None,
            scoped_session_required: false,
            profile_id: EAST,
            name: "East".to_owned(),
            environment: None,
            generation: sift_backend::RequestId(0),
            info: Some(NamespaceInfo::default()),
            tree: crate::state::EntityTree {
                queues: Loadable::Loaded(vec![queue("orders/retry", 2, 0)]),
                topics: Loadable::Loaded(vec![topic("orders", 1)]),
                subscriptions: subs,
                ..Default::default()
            },
        }];
        let config = AppConfig::default();
        let dock = DockState::new(vec![TabId::Welcome]);
        let open_entities = HashMap::new();
        let state = CommandPaletteState::default();
        let ctx = PaletteContext {
            config: &config,
            connections: &connections,
            dock: &dock,
            popped_out: &[],
            open_entities: &open_entities,
            active_tab: Some(TabId::Welcome),
            active_entity: None,
        };
        let entries = build_entries(&ctx, &state);
        let ids: HashSet<&str> = entries.iter().map(|e| e.id.as_str()).collect();
        assert!(ids.contains(format!("entity:{EAST}:queue:orders/retry:overview").as_str()));
        assert!(ids.contains(format!("entity:{EAST}:subscription:orders/retry:overview").as_str()));
        assert_eq!(
            ids.len(),
            entries.len(),
            "every indexed entry must have a unique id even when queue and subscription share Display text"
        );
    }

    #[test]
    fn deleting_topic_prunes_child_subscriptions_from_recent_and_popped_focus() {
        let mut state = CommandPaletteState::default();
        let sub = ScopedEntity::new(
            EAST,
            EntityPath::Subscription {
                topic: "order-events".into(),
                name: "fulfillment".into(),
            },
        );
        let other_sub = ScopedEntity::new(
            EAST,
            EntityPath::Subscription {
                topic: "inventory-events".into(),
                name: "allocation".into(),
            },
        );
        state.record_entity_visit(&other_sub, EntityPage::Overview);
        state.record_popped_focus(&sub, EntityPage::Messages);

        state.remove_entity(&ScopedEntity::new(
            EAST,
            EntityPath::Topic("order-events".into()),
        ));
        assert!(state.mru_rank_for_entity(&sub).is_none());
        assert!(state.last_popped_entity().is_none());
        assert_eq!(state.mru_rank_for_entity(&other_sub), Some(0));
    }

    fn sample_config_with_triage_views() -> (AppConfig, Uuid, Uuid, Uuid) {
        use sift_core::config::{
            MessageTableSettings, NamespaceProfile, TriageViewEdit, TriageViewSettings,
        };

        let mut config = AppConfig::default();

        let mut east = NamespaceProfile::new_connection_string("East".into());
        east.id = EAST;
        east.environment = Some(ProfileEnvironment::Prod);
        let east_priority = east
            .edit_triage_view(TriageViewEdit::Save {
                name: "Priority orders".into(),
                settings: TriageViewSettings {
                    table: MessageTableSettings {
                        hidden: vec![MessageColumn::Size, MessageColumn::Deliveries],
                        query: "Priority".into(),
                        scope: Some(MessageColumn::Subject),
                        ..MessageTableSettings::default()
                    },
                    peek_count: 37,
                },
            })
            .expect("save east priority")
            .expect("east priority id");
        let east_clamped = east
            .edit_triage_view(TriageViewEdit::Save {
                name: "Bulk audit".into(),
                settings: TriageViewSettings {
                    table: MessageTableSettings::default(),
                    peek_count: 5000,
                },
            })
            .expect("save east bulk")
            .expect("east bulk id");
        config.upsert_profile(east);

        let mut west = NamespaceProfile::new_connection_string("West".into());
        west.id = WEST;
        west.environment = Some(ProfileEnvironment::Staging);
        let west_priority = west
            .edit_triage_view(TriageViewEdit::Save {
                name: "Priority orders".into(),
                settings: TriageViewSettings {
                    table: MessageTableSettings {
                        hidden: vec![MessageColumn::Size],
                        query: "timeout".into(),
                        scope: Some(MessageColumn::DeadLetterReason),
                        ..MessageTableSettings::default()
                    },
                    peek_count: 25,
                },
            })
            .expect("save west priority")
            .expect("west priority id");
        config.upsert_profile(west);

        // Disconnected profile views must not be indexed.
        let mut offline = NamespaceProfile::new_connection_string("Offline".into());
        offline.id = Uuid::from_u128(3);
        offline
            .edit_triage_view(TriageViewEdit::Save {
                name: "Hidden offline view".into(),
                settings: TriageViewSettings {
                    table: MessageTableSettings::default(),
                    peek_count: 50,
                },
            })
            .expect("save offline view");
        config.upsert_profile(offline);

        (config, east_priority, east_clamped, west_priority)
    }

    #[test]
    fn saved_triage_views_index_connected_profiles_summarize_loaded_filters_and_mark_active() {
        let (config, east_priority, east_clamped, west_priority) =
            sample_config_with_triage_views();
        let connections = sample_connections();
        let west_orders = ScopedEntity::new(WEST, EntityPath::Queue("orders".into()));
        let dock = DockState::new(vec![TabId::Entity(west_orders.clone())]);
        let mut open_entities = HashMap::new();
        let mut west_tab = EntityTabState::new(20);
        west_tab.page = EntityPage::Messages;
        west_tab.main.active_triage_view = Some(west_priority);
        open_entities.insert(west_orders.clone(), west_tab);

        let state = CommandPaletteState::default();
        let ctx = PaletteContext {
            config: &config,
            connections: &connections,
            dock: &dock,
            popped_out: &[],
            open_entities: &open_entities,
            active_tab: Some(TabId::Entity(west_orders.clone())),
            active_entity: Some(west_orders.clone()),
        };

        let entries = build_entries(&ctx, &state);
        let saved: Vec<&PaletteEntry> = entries
            .iter()
            .filter(|e| e.kind == PaletteKind::SavedView)
            .collect();
        assert_eq!(saved.len(), 3, "disconnected profile views must be omitted");

        // Active namespace (West) views appear ahead of other connected namespaces.
        assert_eq!(saved[0].namespace_name.as_deref(), Some("West"));
        assert_eq!(saved[0].environment, Some(ProfileEnvironment::Staging));
        assert_eq!(saved[0].badge.as_deref(), Some("Active"));
        assert_eq!(
            saved[0].subtitle,
            "Loaded messages · DLQ reason contains \"timeout\" · 1 hidden col · count 25"
        );
        assert_eq!(
            saved[0].command,
            PaletteCommand::ApplySavedTriageView {
                ns: WEST,
                view_id: west_priority,
            }
        );

        let east_prio = saved
            .iter()
            .find(|e| {
                e.command
                    == PaletteCommand::ApplySavedTriageView {
                        ns: EAST,
                        view_id: east_priority,
                    }
            })
            .expect("east priority view");
        assert_eq!(east_prio.namespace_name.as_deref(), Some("East"));
        assert_eq!(east_prio.environment, Some(ProfileEnvironment::Prod));
        assert_eq!(east_prio.badge, None);
        assert_eq!(
            east_prio.subtitle,
            "Loaded messages · Subject contains \"Priority\" · 2 hidden cols · count 37"
        );

        let east_bulk = saved
            .iter()
            .find(|e| {
                e.command
                    == PaletteCommand::ApplySavedTriageView {
                        ns: EAST,
                        view_id: east_clamped,
                    }
            })
            .expect("east bulk view");
        assert_eq!(east_bulk.subtitle, "Loaded messages · count 1000");

        // Active badge disappears when the active entity is on Overview rather than Messages/DLQ.
        open_entities.get_mut(&west_orders).expect("west tab").page = EntityPage::Overview;
        let overview_ctx = PaletteContext {
            config: &config,
            connections: &connections,
            dock: &dock,
            popped_out: &[],
            open_entities: &open_entities,
            active_tab: Some(TabId::Entity(west_orders.clone())),
            active_entity: Some(west_orders),
        };
        let overview_west = build_entries(&overview_ctx, &state)
            .into_iter()
            .find(|e| {
                e.command
                    == PaletteCommand::ApplySavedTriageView {
                        ns: WEST,
                        view_id: west_priority,
                    }
            })
            .expect("west priority view on overview");
        assert_eq!(overview_west.badge, None);
    }

    #[test]
    fn saved_triage_views_rank_and_disambiguate_across_namespaces() {
        let (config, east_priority, _, west_priority) = sample_config_with_triage_views();
        let connections = sample_connections();
        let dock = DockState::new(vec![TabId::Welcome]);
        let open_entities = HashMap::new();
        let state = CommandPaletteState::default();
        let ctx = PaletteContext {
            config: &config,
            connections: &connections,
            dock: &dock,
            popped_out: &[],
            open_entities: &open_entities,
            active_tab: Some(TabId::Welcome),
            active_entity: None,
        };

        let west = rank_entries(build_entries(&ctx, &state), "west priority");
        assert!(!west.is_empty());
        assert_eq!(
            west[0].entry.command,
            PaletteCommand::ApplySavedTriageView {
                ns: WEST,
                view_id: west_priority,
            }
        );

        let prod = rank_entries(build_entries(&ctx, &state), "prod priority");
        assert!(!prod.is_empty());
        assert_eq!(
            prod[0].entry.command,
            PaletteCommand::ApplySavedTriageView {
                ns: EAST,
                view_id: east_priority,
            }
        );

        let by_filter = rank_entries(build_entries(&ctx, &state), "saved timeout");
        assert!(!by_filter.is_empty());
        assert_eq!(
            by_filter[0].entry.command,
            PaletteCommand::ApplySavedTriageView {
                ns: WEST,
                view_id: west_priority,
            }
        );
    }
}
