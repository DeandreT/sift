//! Left-hand panel: a filter box plus one collapsible section per connected
//! namespace, each showing its lazily-loaded entity tree.

use sift_backend::{EntityPath, NamespaceId};
use sift_mgmt::{MessageCountDetails, QueueInfo, RuleInfo, SubscriptionInfo, TopicInfo};

use crate::icons::{Icon, icon};
use crate::state::{
    AppAction, Connection, CreateKind, EntityTree, Loadable, ScopedEntity, TreeFilter,
};
use crate::ui::environment_badge;

pub fn show(
    ui: &mut egui::Ui,
    connections: &[Connection],
    filter: &mut TreeFilter,
    actions: &mut Vec<AppAction>,
) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        let label = format!("{} Connect…", icon(Icon::Plug));
        if ui.button(label).clicked() {
            actions.push(AppAction::OpenConnectDialog);
        }
        if connections.len() > 1 {
            ui.menu_button("Sort", |ui| {
                for (label, descending) in [("Name A–Z", false), ("Name Z–A", true)] {
                    if ui.button(label).clicked() {
                        let mut sorted: Vec<_> = connections.iter().collect();
                        if descending {
                            sorted.sort_by_cached_key(|conn| {
                                std::cmp::Reverse(conn.name.to_lowercase())
                            });
                        } else {
                            sorted.sort_by_cached_key(|conn| conn.name.to_lowercase());
                        }
                        actions.push(AppAction::OrderConnections(
                            sorted.iter().map(|conn| conn.profile_id).collect(),
                        ));
                        ui.close();
                    }
                }
                ui.separator();
                ui.weak("Right-click a connection to move it up or down.");
                ui.weak("Changes are saved automatically.");
            });
        }
    });

    if connections.is_empty() {
        ui.add_space(8.0);
        ui.vertical_centered(|ui| {
            ui.label(egui::RichText::new("Not connected").weak());
        });
        return;
    }

    filter_box(ui, filter);
    ui.separator();

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // A single connection defaults open; several start collapsed.
            let default_open = connections.len() == 1;
            for index in 0..connections.len() {
                connection_section(ui, connections, index, filter, default_open, actions);
            }
        });
}

fn connection_section(
    ui: &mut egui::Ui,
    connections: &[Connection],
    index: usize,
    filter: &TreeFilter,
    default_open: bool,
    actions: &mut Vec<AppAction>,
) {
    let conn = &connections[index];
    let ns = conn.profile_id;
    let identity = super::connection_label::live(conn, connections, false);
    let mut title = format!("{} {identity}", icon(Icon::Cable));
    match &conn.info {
        Some(_) if conn.scope.is_some() => title.push_str(" · Messaging only"),
        Some(info) => {
            if let Some(sku) = &info.messaging_sku {
                title.push_str(" · ");
                title.push_str(sku);
            }
        }
        None => title.push_str(" · connecting…"),
    }

    let title = match conn.environment {
        Some(environment) => environment_badge::with_badge_for_theme(
            &title,
            environment,
            &super::theme::current(ui.ctx()),
        ),
        None => egui::RichText::new(title).strong().into(),
    };
    let header = egui::CollapsingHeader::new(title)
        .id_salt(("connection", ns))
        .default_open(default_open)
        .show(ui, |ui| {
            if let Some(scope) = conn.scope.as_ref().filter(|_| conn.is_connected()) {
                let label = format!("{}: {scope}", scope.kind());
                if filter.matches(&label) && ui.button(label).clicked() {
                    actions.push(AppAction::OpenEntity(ScopedEntity::new(ns, scope.clone())));
                }
                ui.weak("Namespace browsing and management unavailable");
            } else if conn.can_manage() {
                queues_folder(ui, ns, &conn.tree, filter, actions);
                topics_folder(ui, ns, &conn.tree, filter, actions);
            } else {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Connecting…");
                });
            }
        });

    header
        .header_response
        .on_hover_text(identity)
        .context_menu(|ui| {
            if connections.len() > 1 {
                for (label, next) in [
                    ("Move up", index.checked_sub(1)),
                    ("Move down", Some(index + 1)),
                ] {
                    let target = next.filter(|&i| i < connections.len());
                    if ui
                        .add_enabled(target.is_some(), egui::Button::new(label))
                        .clicked()
                        && let Some(target) = target
                    {
                        let mut order: Vec<_> = connections.iter().map(|c| c.profile_id).collect();
                        order.swap(index, target);
                        actions.push(AppAction::OrderConnections(order));
                        ui.close();
                    }
                }
                ui.separator();
            }
            if conn.can_manage() {
                if ui.button("Refresh").clicked() {
                    actions.push(AppAction::RefreshTree(ns));
                    ui.close();
                }
                if ui.button("Export entities…").clicked() {
                    actions.push(AppAction::ExportNamespace(ns));
                    ui.close();
                }
                if ui.button("Import entities (create missing)…").clicked() {
                    actions.push(AppAction::ImportNamespace {
                        ns,
                        overwrite: false,
                    });
                    ui.close();
                }
                ui.separator();
            }
            if ui.button("Disconnect").clicked() {
                actions.push(AppAction::Disconnect(ns));
                ui.close();
            }
        });
}

/// Filter text box with a clear button; focused on demand (Ctrl+F).
fn filter_box(ui: &mut egui::Ui, filter: &mut TreeFilter) {
    let now = ui.input(|input| input.time);
    ui.horizontal(|ui| {
        ui.label(icon(Icon::Search));
        let show_clear = !filter.text.is_empty();

        // Give the field an explicit finite width. Using `desired_width` of
        // `f32::INFINITY` with a trailing button inside a resizable panel
        // feeds back into the panel width and grows it without bound.
        let reserve = if show_clear { 28.0 } else { 6.0 };
        let width = (ui.available_width() - reserve).max(24.0);
        let response = ui.add_sized(
            [width, ui.spacing().interact_size.y],
            egui::TextEdit::singleline(&mut filter.text).hint_text("Filter (Ctrl+F)"),
        );
        let response =
            response.on_hover_text("Filters entities already loaded in the namespace tree.");
        if response.changed() {
            filter.on_edit(now);
        }
        if filter.focus_requested {
            response.request_focus();
            filter.focus_requested = false;
        }
        if show_clear
            && ui
                .add(egui::Button::new(icon(Icon::X)).frame(false))
                .on_hover_text("Clear filter")
                .clicked()
        {
            filter.clear();
        }
    });
    if let Some(remaining) = filter.tick(now) {
        ui.ctx().request_repaint_after(remaining);
    }
    if filter.is_active() {
        ui.weak("Filtering loaded entities");
    }
}

// ---- folders ----------------------------------------------------------------

fn queues_folder(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    tree: &EntityTree,
    filter: &TreeFilter,
    actions: &mut Vec<AppAction>,
) {
    let count = filtered_suffix(&tree.queues, filter, |q| filter.matches(&q.properties.name));
    let title = format!("{} Queues{count}", icon(Icon::Inbox));
    let header = egui::CollapsingHeader::new(title)
        .id_salt(("queues-folder", ns))
        .show(ui, |ui| match &tree.queues {
            Loadable::NotLoaded => actions.push(AppAction::LoadQueues(ns)),
            Loadable::Loading => {
                ui.spinner();
            }
            Loadable::Failed(e) => failed_row(ui, e, AppAction::LoadQueues(ns), actions),
            Loadable::Loaded(queues) => {
                let visible: Vec<&QueueInfo> = queues
                    .iter()
                    .filter(|q| filter.matches(&q.properties.name))
                    .collect();
                if visible.is_empty() {
                    ui.weak(if filter.is_active() && !queues.is_empty() {
                        "No matching queues"
                    } else {
                        "No queues"
                    });
                }
                for queue in visible {
                    queue_row(ui, ns, queue, actions);
                }
            }
        });
    header.header_response.context_menu(|ui| {
        if ui.button("Create queue…").clicked() {
            actions.push(AppAction::OpenCreateDialog {
                ns,
                kind: CreateKind::Queue,
            });
            ui.close();
        }
        if ui.button("Refresh").clicked() {
            actions.push(AppAction::LoadQueues(ns));
            ui.close();
        }
    });
}

fn topics_folder(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    tree: &EntityTree,
    filter: &TreeFilter,
    actions: &mut Vec<AppAction>,
) {
    let count = filtered_suffix(&tree.topics, filter, |topic| {
        topic_visible(topic, tree, filter)
    });
    let title = format!("{} Topics{count}", icon(Icon::Radio));
    let header = egui::CollapsingHeader::new(title)
        .id_salt(("topics-folder", ns))
        .show(ui, |ui| match &tree.topics {
            Loadable::NotLoaded => actions.push(AppAction::LoadTopics(ns)),
            Loadable::Loading => {
                ui.spinner();
            }
            Loadable::Failed(e) => failed_row(ui, e, AppAction::LoadTopics(ns), actions),
            Loadable::Loaded(topics) => {
                let visible: Vec<&TopicInfo> = topics
                    .iter()
                    .filter(|t| topic_visible(t, tree, filter))
                    .collect();
                if visible.is_empty() {
                    ui.weak(if filter.is_active() && !topics.is_empty() {
                        "No matching topics or loaded subscriptions"
                    } else {
                        "No topics"
                    });
                }
                for topic in visible {
                    topic_node(ui, ns, topic, tree, filter, actions);
                }
            }
        });
    header.header_response.context_menu(|ui| {
        if ui.button("Create topic…").clicked() {
            actions.push(AppAction::OpenCreateDialog {
                ns,
                kind: CreateKind::Topic,
            });
            ui.close();
        }
        if ui.button("Refresh").clicked() {
            actions.push(AppAction::LoadTopics(ns));
            ui.close();
        }
    });
}

// ---- rows ---------------------------------------------------------------------

fn queue_row(ui: &mut egui::Ui, ns: NamespaceId, queue: &QueueInfo, actions: &mut Vec<AppAction>) {
    let path = EntityPath::Queue(queue.properties.name.clone());
    let label = entity_label(
        ui,
        &icon(Icon::Inbox),
        &queue.properties.name,
        Some(&queue.runtime.count_details),
    );
    let response = ui.selectable_label(false, label);
    if response.clicked() {
        actions.push(AppAction::OpenEntity(ScopedEntity::new(ns, path.clone())));
    }
    response.context_menu(|ui| {
        entity_context_menu(ui, ns, &path, AppAction::LoadQueues(ns), actions);
    });
}

fn topic_node(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    topic: &TopicInfo,
    tree: &EntityTree,
    filter: &TreeFilter,
    actions: &mut Vec<AppAction>,
) {
    let name = &topic.properties.name;
    let path = EntityPath::Topic(name.clone());
    let subs = tree.subscriptions.get(name);
    let mut title = format!(
        "{} {name}{}",
        icon(Icon::Radio),
        subs.map_or_else(
            || format!(" ({})", topic.subscription_count),
            |list| {
                filtered_suffix(list, filter, |sub| {
                    filter.matches(name) || filter.matches(&sub.properties.name)
                })
            }
        )
    );

    // Reveal matches already in memory. Unloaded branches keep their own
    // disclosure toggle instead of issuing list requests while typing.
    let topic_matches = filter.matches(name);
    if filter.is_active() && matches!(subs, None | Some(Loadable::NotLoaded)) {
        title.push_str(" · subscriptions not loaded");
    }
    let mut header = egui::CollapsingHeader::new(title).id_salt(("topic", ns, name));
    if filter.is_active() && matches!(subs, Some(Loadable::Loaded(_))) {
        header = header.open(Some(true));
    }
    let header = header.show(ui, |ui| match subs {
        None | Some(Loadable::NotLoaded) => {
            actions.push(load_subs(ns, name));
        }
        Some(Loadable::Loading) => {
            ui.spinner();
        }
        Some(Loadable::Failed(e)) => {
            failed_row(ui, e, load_subs(ns, name), actions);
        }
        Some(Loadable::Loaded(subscriptions)) => {
            let visible: Vec<&SubscriptionInfo> = subscriptions
                .iter()
                .filter(|s| topic_matches || filter.matches(&s.properties.name))
                .collect();
            if visible.is_empty() {
                ui.weak(if filter.is_active() && !subscriptions.is_empty() {
                    "No matching subscriptions"
                } else {
                    "No subscriptions"
                });
            }
            for subscription in visible {
                subscription_node(ui, ns, subscription, tree, actions);
            }
        }
    });
    header.header_response.context_menu(|ui| {
        if ui.button("Open").clicked() {
            actions.push(AppAction::OpenEntity(ScopedEntity::new(ns, path.clone())));
            ui.close();
        }
        if ui.button("Create subscription…").clicked() {
            actions.push(AppAction::OpenCreateDialog {
                ns,
                kind: CreateKind::Subscription {
                    topic: name.clone(),
                },
            });
            ui.close();
        }
        if ui.button("Refresh").clicked() {
            actions.push(load_subs(ns, name));
            ui.close();
        }
        ui.separator();
        if ui.button("Delete…").clicked() {
            actions.push(AppAction::RequestDelete(ScopedEntity::new(
                ns,
                path.clone(),
            )));
            ui.close();
        }
    });
}

fn subscription_node(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    subscription: &SubscriptionInfo,
    tree: &EntityTree,
    actions: &mut Vec<AppAction>,
) {
    let topic = subscription.properties.topic.clone();
    let name = subscription.properties.name.clone();
    let path = EntityPath::Subscription {
        topic: topic.clone(),
        name: name.clone(),
    };
    let key = (topic.clone(), name.clone());
    let rules = tree.rules.get(&key);

    let label = entity_label(
        ui,
        &icon(Icon::Mail),
        &name,
        Some(&subscription.runtime.count_details),
    );

    let load_rules = || AppAction::LoadRules {
        ns,
        topic: topic.clone(),
        subscription: name.clone(),
    };

    // Custom header so the disclosure triangle expands the rules while a
    // click on the name opens the subscription (matches queue behavior).
    let id = ui.make_persistent_id(("subscription", ns, &topic, &name));
    let state =
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, false);
    let was_open = state.is_open();
    let header = state.show_header(ui, |ui| {
        let response = ui
            .selectable_label(false, label)
            .on_hover_text("Click to open");
        if response.clicked() {
            actions.push(AppAction::OpenEntity(ScopedEntity::new(ns, path.clone())));
        }
        response.context_menu(|ui| {
            if ui.button("Open").clicked() {
                actions.push(AppAction::OpenEntity(ScopedEntity::new(ns, path.clone())));
                ui.close();
            }
            if ui.button("Add rule…").clicked() {
                actions.push(AppAction::OpenCreateDialog {
                    ns,
                    kind: CreateKind::Rule {
                        topic: topic.clone(),
                        subscription: name.clone(),
                    },
                });
                ui.close();
            }
            if ui.button("Refresh rules").clicked() {
                actions.push(load_rules());
                ui.close();
            }
            ui.separator();
            if ui.button("Delete…").clicked() {
                actions.push(AppAction::RequestDelete(ScopedEntity::new(
                    ns,
                    path.clone(),
                )));
                ui.close();
            }
        });
    });
    let opened = !was_open && header.is_open();
    header.body(|ui| match rules {
        None | Some(Loadable::NotLoaded) => {
            if opened || ui.small_button("Load rules").clicked() {
                actions.push(load_rules());
            }
        }
        Some(Loadable::Loading) => {
            ui.spinner();
        }
        Some(Loadable::Failed(e)) => {
            failed_row(ui, e, load_rules(), actions);
        }
        Some(Loadable::Loaded(rules)) => {
            for rule in rules {
                rule_row(ui, ns, rule, actions);
            }
        }
    });
}

fn rule_row(ui: &mut egui::Ui, ns: NamespaceId, rule: &RuleInfo, actions: &mut Vec<AppAction>) {
    let path = EntityPath::Rule {
        topic: rule.properties.topic.clone(),
        subscription: rule.properties.subscription.clone(),
        name: rule.properties.name.clone(),
    };
    let label = format!("{} {}", icon(Icon::Filter), rule.properties.name);
    let response = ui
        .selectable_label(false, label)
        .on_hover_text(rule.properties.filter.summary());
    if response.clicked() {
        actions.push(AppAction::OpenEntity(ScopedEntity::new(ns, path.clone())));
    }
    response.context_menu(|ui| {
        if ui.button("Open").clicked() {
            actions.push(AppAction::OpenEntity(ScopedEntity::new(ns, path.clone())));
            ui.close();
        }
        ui.separator();
        if ui.button("Delete…").clicked() {
            actions.push(AppAction::RequestDelete(ScopedEntity::new(
                ns,
                path.clone(),
            )));
            ui.close();
        }
    });
}

// ---- shared helpers -------------------------------------------------------------

fn load_subs(ns: NamespaceId, topic: &str) -> AppAction {
    AppAction::LoadSubscriptions {
        ns,
        topic: topic.to_owned(),
    }
}

/// `name (active, dead-letter, scheduled)`, tinted when the DLQ is non-empty.
fn entity_label(
    ui: &egui::Ui,
    glyph: &str,
    name: &str,
    counts: Option<&MessageCountDetails>,
) -> egui::RichText {
    match counts {
        Some(c) => {
            let text = format!(
                "{glyph} {name} ({}, {}, {})",
                c.active, c.dead_letter, c.scheduled
            );
            if c.dead_letter > 0 {
                egui::RichText::new(text).color(ui.visuals().warn_fg_color)
            } else {
                egui::RichText::new(text)
            }
        }
        None => egui::RichText::new(format!("{glyph} {name}")),
    }
}

fn entity_context_menu(
    ui: &mut egui::Ui,
    ns: NamespaceId,
    path: &EntityPath,
    refresh: AppAction,
    actions: &mut Vec<AppAction>,
) {
    if ui.button("Open").clicked() {
        actions.push(AppAction::OpenEntity(ScopedEntity::new(ns, path.clone())));
        ui.close();
    }
    if ui.button("Refresh").clicked() {
        actions.push(refresh);
        ui.close();
    }
    ui.separator();
    if ui.button("Delete…").clicked() {
        actions.push(AppAction::RequestDelete(ScopedEntity::new(
            ns,
            path.clone(),
        )));
        ui.close();
    }
}

fn failed_row(ui: &mut egui::Ui, error: &str, retry: AppAction, actions: &mut Vec<AppAction>) {
    ui.colored_label(ui.visuals().error_fg_color, error);
    if ui.small_button("Retry").clicked() {
        actions.push(retry);
    }
}

fn filtered_suffix<T>(
    list: &Loadable<Vec<T>>,
    filter: &TreeFilter,
    matches: impl Fn(&T) -> bool,
) -> String {
    if !filter.is_active() {
        return list_suffix(list);
    }
    match list {
        Loadable::Loaded(rows) => format!(
            " ({}/{} loaded)",
            rows.iter().filter(|row| matches(row)).count(),
            rows.len()
        ),
        Loadable::NotLoaded => " · not loaded".into(),
        Loadable::Loading => " · loading…".into(),
        Loadable::Failed(_) => " · unavailable".into(),
    }
}

fn list_suffix<T>(loadable: &Loadable<Vec<T>>) -> String {
    match loadable {
        Loadable::Loaded(items) => format!(" ({})", items.len()),
        _ => String::new(),
    }
}

/// A topic shows when its own name matches, or (once its subscriptions are
/// loaded) when any subscription matches. Unloaded subscriptions can't be
/// tested, so the topic stays visible until they arrive.
fn topic_visible(topic: &TopicInfo, tree: &EntityTree, filter: &TreeFilter) -> bool {
    if !filter.is_active() || filter.matches(&topic.properties.name) {
        return true;
    }
    match tree.subscriptions.get(&topic.properties.name) {
        Some(Loadable::Loaded(subs)) => subs.iter().any(|s| filter.matches(&s.properties.name)),
        _ => true,
    }
}
