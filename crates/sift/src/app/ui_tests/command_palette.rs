use super::*;
use crate::ui::command_palette::SEARCH_PLACEHOLDER;
use sift_mgmt::{
    EntityRuntimeInfo, MessageCountDetails, SubscriptionInfo, SubscriptionProperties, TopicInfo,
    TopicProperties,
};

fn press_ctrl_k(ui: &mut Desktop) {
    for pressed in [true, false] {
        ui.frame(vec![InputEvent::Key {
            key: Key::K,
            physical_key: Some(Key::K),
            pressed,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        }]);
    }
    ui.idle();
}

fn type_query(ui: &mut Desktop, text: &str) {
    ui.frame(vec![InputEvent::Text(text.to_owned())]);
    ui.idle();
}

fn press_key(ui: &mut Desktop, target: Key) {
    for pressed in [true, false] {
        ui.frame(vec![InputEvent::Key {
            key: target,
            physical_key: Some(target),
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        }]);
    }
}

fn seed_rich_workspace() -> Desktop {
    let mut ui = Desktop::new();
    ui.app.connections[0].environment = Some(ProfileEnvironment::Prod);
    ui.app.connections[1].environment = Some(ProfileEnvironment::Staging);

    // Add a second queue, a topic, and a subscription to East.
    if let Loadable::Loaded(queues) = &mut ui.app.connections[0].tree.queues {
        queues.push(QueueInfo {
            properties: QueueProperties {
                name: "billing-retry".into(),
                ..Default::default()
            },
            runtime: EntityRuntimeInfo {
                count_details: MessageCountDetails {
                    active: 4,
                    dead_letter: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
        });
    }
    ui.app.connections[0].tree.topics = Loadable::Loaded(vec![TopicInfo {
        properties: TopicProperties {
            name: "order-events".into(),
            ..Default::default()
        },
        subscription_count: 1,
        size_in_bytes: 0,
        scheduled_message_count: 0,
        missing: sift_mgmt::model::MissingTopicFields::default(),
        created_at: None,
        updated_at: None,
        accessed_at: None,
    }]);
    ui.app.connections[0].tree.subscriptions.insert(
        "order-events".into(),
        Loadable::Loaded(vec![SubscriptionInfo {
            properties: SubscriptionProperties {
                topic: "order-events".into(),
                name: "fulfillment".into(),
                ..Default::default()
            },
            runtime: EntityRuntimeInfo {
                count_details: MessageCountDetails {
                    active: 7,
                    dead_letter: 3,
                    ..Default::default()
                },
                ..Default::default()
            },
        }]),
    );
    ui.idle();
    ui
}

#[test]
fn ctrl_k_opens_focuses_search_toggles_and_closes_cleanly_on_escape_and_backdrop() {
    let mut ui = seed_rich_workspace();

    // Open via Ctrl+K; search field is immediately focused so typed text lands in it.
    press_ctrl_k(&mut ui);
    assert!(ui.app.command_palette.is_open());
    assert!(ui.node(Role::TextInput, SEARCH_PLACEHOLDER).is_some());

    type_query(&mut ui, "billing");
    assert_eq!(ui.app.command_palette.query(), "billing");

    // Single Escape closes without executing anything.
    press_key(&mut ui, Key::Escape);
    ui.idle();
    assert!(!ui.app.command_palette.is_open());
    assert_eq!(ui.app.command_palette.query(), "");
    ui.assert_no_commands();
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(TabId::Entity(scoped_queue(FIRST)))
    );

    // Ctrl+K opens and a second Ctrl+K toggles it closed.
    press_ctrl_k(&mut ui);
    assert!(ui.app.command_palette.is_open());
    press_ctrl_k(&mut ui);
    assert!(!ui.app.command_palette.is_open());

    // Clicking outside the modal closes without executing.
    press_ctrl_k(&mut ui);
    assert!(ui.app.command_palette.is_open());
    ui.click_at(Pos2::new(20.0, 20.0));
    assert!(!ui.app.command_palette.is_open());
    ui.assert_no_commands();

    // View menu trigger opens the palette cleanly too.
    let shortcut = ui.ctx.format_shortcut(&COMMAND_PALETTE_SHORTCUT);
    ui.button("View");
    ui.button(&format!("Command palette… {shortcut}"));
    assert!(ui.app.command_palette.is_open());
    press_key(&mut ui, Key::Escape);
    ui.idle();
    assert!(!ui.app.command_palette.is_open());
}

#[test]
fn ctrl_k_arrows_wrap_and_enter_navigates_entities_and_pages() {
    let mut ui = seed_rich_workspace();

    // Open palette, filter to `billing-retry`, move with Up/Down arrows, and open Dead-letter.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "billing-retry");
    assert_eq!(ui.app.command_palette.selected_index(), 0);
    // Transfer dead-letter follows the existing three pages.
    press_key(&mut ui, Key::ArrowDown);
    ui.idle();
    assert_eq!(ui.app.command_palette.selected_index(), 1);
    press_key(&mut ui, Key::ArrowDown);
    ui.idle();
    assert_eq!(ui.app.command_palette.selected_index(), 2);
    press_key(&mut ui, Key::ArrowDown);
    ui.idle();
    assert_eq!(ui.app.command_palette.selected_index(), 3);
    // Wrap to the first page and back to the last.
    press_key(&mut ui, Key::ArrowDown);
    ui.idle();
    assert_eq!(ui.app.command_palette.selected_index(), 0);
    press_key(&mut ui, Key::ArrowUp);
    ui.idle();
    assert_eq!(ui.app.command_palette.selected_index(), 3);
    press_key(&mut ui, Key::ArrowUp);
    ui.idle();
    assert_eq!(ui.app.command_palette.selected_index(), 2);

    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert!(!ui.app.command_palette.is_open());

    let billing = ScopedEntity::new(FIRST, EntityPath::Queue("billing-retry".into()));
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(TabId::Entity(billing.clone()))
    );
    assert_eq!(ui.app.open_entities[&billing].page, EntityPage::DeadLetter);

    // Navigating directly to a subscription's Messages page works end-to-end.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "fulfillment msg");
    press_key(&mut ui, Key::Enter);
    ui.idle();

    let sub = ScopedEntity::new(
        FIRST,
        EntityPath::Subscription {
            topic: "order-events".into(),
            name: "fulfillment".into(),
        },
    );
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(TabId::Entity(sub.clone()))
    );
    assert_eq!(ui.app.open_entities[&sub].page, EntityPage::Messages);

    // Navigating away from Sessions releases the held session receiver.
    let lease_id = Uuid::from_u128(99);
    {
        let tab = ui.app.tab_state(&sub);
        tab.page = EntityPage::Sessions;
        tab.sessions.snapshot = Some(sift_backend::SessionSnapshot {
            lease_id,
            session_id: "sess-1".into(),
            locked_until: time::OffsetDateTime::now_utc() + time::Duration::minutes(1),
            state: sift_backend::SessionState::Missing,
            messages: Vec::new(),
        });
    }
    ui.idle();
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "fulfillment dlq");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert_eq!(ui.app.open_entities[&sub].page, EntityPage::DeadLetter);
    assert!(matches!(
        ui.one_command(),
        Command::ReleaseSession {
            ns: FIRST,
            lease_id: released,
            ..
        } if released == lease_id
    ));
}

#[test]
fn ctrl_k_focuses_docked_and_popped_out_tabs_and_reopens_recent_targets() {
    let mut ui = seed_rich_workspace();

    // Open West/orders and Dashboard alongside East/orders.
    let west_orders = scoped_queue(SECOND);
    ui.app.open_entity_tab(&west_orders);
    ui.app.run_action(AppAction::OpenDashboard);
    // Drain dashboard refresh commands.
    while ui.commands.try_recv().is_ok() {}
    ui.idle();
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(TabId::Dashboard)
    );

    // Focus existing docked East/orders tab via Ctrl+K.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "east orders");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(TabId::Entity(scoped_queue(FIRST)))
    );

    // Pop out West/orders and East/billing-retry, then focus West/orders from Ctrl+K
    // without redocking it and verify its window layer rises above East/billing-retry.
    let east_billing = ScopedEntity::new(FIRST, EntityPath::Queue("billing-retry".into()));
    ui.app
        .run_action(AppAction::PopOutEntity(west_orders.clone()));
    ui.app
        .run_action(AppAction::PopOutEntity(east_billing.clone()));
    ui.idle();
    assert!(ui.app.popped_out.contains(&west_orders));
    assert!(ui.app.popped_out.contains(&east_billing));

    let west_layer = egui::LayerId::new(
        egui::Order::Middle,
        egui::Id::new(SiftApp::entity_viewport_id(&west_orders)),
    );
    let billing_layer = egui::LayerId::new(
        egui::Order::Middle,
        egui::Id::new(SiftApp::entity_viewport_id(&east_billing)),
    );
    let layer_pos = |ui: &Desktop, target: egui::LayerId| {
        ui.ctx
            .memory(|mem| mem.layer_ids().position(|id| id == target))
            .expect("popped window layer present")
    };
    assert!(
        layer_pos(&ui, billing_layer) > layer_pos(&ui, west_layer),
        "billing-retry was popped out second and starts above west/orders"
    );

    press_ctrl_k(&mut ui);
    type_query(&mut ui, "west orders");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert!(
        ui.app.popped_out.contains(&west_orders),
        "focusing a popped-out tab must keep it detached"
    );
    assert_eq!(
        ui.app.command_palette.last_popped_entity(),
        Some(&west_orders)
    );
    assert_eq!(
        ui.app.command_palette.mru_rank_for_entity(&west_orders),
        Some(0)
    );
    assert!(
        layer_pos(&ui, west_layer) > layer_pos(&ui, billing_layer),
        "focusing west/orders via Ctrl+K must raise its detached window above billing-retry"
    );

    // Close Dashboard tab; it stays in Recent targets and reopens via Ctrl+K.
    if let Some(loc) = ui.app.dock.find_tab(&TabId::Dashboard) {
        ui.app.dock.remove_tab(loc);
    }
    ui.idle();
    assert!(ui.app.dock.find_tab(&TabId::Dashboard).is_none());

    press_ctrl_k(&mut ui);
    type_query(&mut ui, "dashboard");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(TabId::Dashboard)
    );
}

#[test]
fn ctrl_k_dispatches_peek_and_compose_for_active_entity() {
    let mut ui = seed_rich_workspace();

    // 1. Peek messages on active entity (`East/orders`).
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "peek");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert_eq!(
        ui.app.open_entities[&scoped_queue(FIRST)].page,
        EntityPage::Messages
    );
    assert!(matches!(
        ui.one_command(),
        Command::PeekMessages {
            ns: FIRST,
            source: MessageSource {
                entity: EntityPath::Queue(ref name),
                sub_queue: sift_backend::MessageSubQueue::Main,
            },
            ..
        } if name == QUEUE
    ));

    // Switch to Dead-letter page; Peek now peeks the DLQ.
    ui.app.tab_state(&scoped_queue(FIRST)).page = EntityPage::DeadLetter;
    ui.idle();
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "peek");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert!(matches!(
        ui.one_command(),
        Command::PeekMessages {
            ns: FIRST,
            source: MessageSource {
                entity: EntityPath::Queue(ref name),
                sub_queue: sift_backend::MessageSubQueue::DeadLetter,
            },
            ..
        } if name == QUEUE
    ));

    // 2. Compose / Send message opens the SendDialog for the active queue.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "compose");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    let send = ui.app.send_dialog.as_ref().expect("send dialog opened");
    assert_eq!(send.ns, FIRST);
    assert_eq!(send.target, EntityPath::Queue(QUEUE.into()));
    ui.app.send_dialog = None;
    ui.idle();

    // On a subscription, Compose targets its parent topic.
    let sub = ScopedEntity::new(
        FIRST,
        EntityPath::Subscription {
            topic: "order-events".into(),
            name: "fulfillment".into(),
        },
    );
    ui.app.open_entity_tab(&sub);
    ui.idle();
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "compose");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    let send = ui.app.send_dialog.as_ref().expect("topic composer opened");
    assert_eq!(send.ns, FIRST);
    assert_eq!(send.target, EntityPath::Topic("order-events".into()));
}

#[test]
fn ctrl_k_dispatches_dashboard_refresh_and_connect_actions() {
    let mut ui = seed_rich_workspace();

    // Open Dashboard opens Dashboard tab and dispatches queue/topic refreshes.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "open dashboard");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(TabId::Dashboard)
    );
    let dash_cmds: Vec<_> = ui.commands.try_iter().collect();
    assert!(
        dash_cmds
            .iter()
            .any(|c| matches!(c, Command::ListQueues { ns: FIRST, .. }))
    );
    assert!(
        dash_cmds
            .iter()
            .any(|c| matches!(c, Command::ListTopics { ns: SECOND, .. }))
    );

    // Refresh entities dispatches ListQueues + ListTopics for all connected namespaces.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "refresh entities");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    let refresh_cmds: Vec<_> = ui.commands.try_iter().collect();
    assert!(
        refresh_cmds
            .iter()
            .any(|c| matches!(c, Command::ListQueues { ns: FIRST, .. }))
    );
    assert!(
        refresh_cmds
            .iter()
            .any(|c| matches!(c, Command::ListTopics { ns: FIRST, .. }))
    );
    assert!(
        refresh_cmds
            .iter()
            .any(|c| matches!(c, Command::ListQueues { ns: SECOND, .. }))
    );
    assert!(
        refresh_cmds
            .iter()
            .any(|c| matches!(c, Command::ListTopics { ns: SECOND, .. }))
    );

    // Connect / Manage profiles opens ConnectDialog.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "connect");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert!(ui.app.connect_dialog.is_some());
}

#[test]
fn ctrl_k_disambiguates_namespaces_and_renders_badges_in_both_themes() {
    let mut ui = seed_rich_workspace();

    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        ui.system_theme = Some(theme);
        ui.idle();
        press_ctrl_k(&mut ui);
        type_query(&mut ui, "orders");
        assert!(
            ui.nodes
                .iter()
                .any(|node| node.role() == Role::Label && node.value() == Some(" Prod "))
        );
        assert!(
            ui.nodes
                .iter()
                .any(|node| node.role() == Role::Label && node.value() == Some(" Staging "))
        );
        assert!(ui.node(Role::Button, "orders (East) — Tab").is_some());
        assert!(ui.node(Role::Button, "orders (West) — Entity").is_some());
        press_key(&mut ui, Key::Escape);
        ui.idle();
    }

    // Disambiguate identically named `orders` queue by environment (`staging orders`).
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "staging orders");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(TabId::Entity(scoped_queue(SECOND)))
    );
}

#[test]
fn namespace_scope_searches_loaded_branches_without_listing_and_opens_exact_subscription() {
    let mut ui = seed_rich_workspace();
    let west_topics = ui.app.connections[0].tree.topics.clone();
    let west_subscriptions = ui.app.connections[0].tree.subscriptions.clone();
    let Loadable::Loaded(topics) = &mut ui.app.connections[0].tree.topics else {
        panic!("fixture requires order-events");
    };
    let mut unloaded = topics[0].clone();
    unloaded.properties.name = "inventory-events".into();
    topics.push(unloaded);
    ui.app.connections[1].tree.topics = west_topics;
    ui.app.connections[1].tree.subscriptions = west_subscriptions;
    ui.idle();

    press_ctrl_k(&mut ui);
    ui.button("Current namespace: East");
    type_query(&mut ui, "staging fulfillment dlq");
    assert_eq!(ui.app.command_palette.query(), "staging fulfillment dlq");
    assert!(
        ui.node(Role::Label, "1 of 2 topic branches loaded")
            .is_some()
    );
    assert!(
        ui.node(Role::Label, "No matches in loaded entities.")
            .is_some()
    );
    assert!(
        ui.node(
            Role::Label,
            "Expand a topic in the namespace tree to load its subscriptions."
        )
        .is_some()
    );
    ui.assert_no_commands();
    ui.button("All connections");
    let exact = "Open Dead-letter · West / order-events/fulfillment";
    assert!(ui.node(Role::Label, exact).is_some());
    ui.assert_no_commands();
    press_key(&mut ui, Key::Enter);
    ui.idle();
    let target = ScopedEntity::new(
        SECOND,
        EntityPath::Subscription {
            topic: "order-events".into(),
            name: "fulfillment".into(),
        },
    );
    assert_eq!(
        ui.app.active_dock_tab(),
        Some(TabId::Entity(target.clone()))
    );
    assert_eq!(ui.app.open_entities[&target].page, EntityPage::DeadLetter);

    // A scoped entity search must not remove global commands.
    let _ = ui.commands.try_iter().count();
    press_ctrl_k(&mut ui);
    ui.button("Current namespace: West");
    type_query(&mut ui, "connect");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert!(ui.app.connect_dialog.is_some());
    ui.assert_no_commands();
}

#[test]
fn scoped_palette_distinguishes_unavailable_lists_from_unloaded_branches() {
    let mut ui = seed_rich_workspace();
    ui.app.connections[0].scope = Some(scoped_queue(FIRST).path);
    ui.app.connections[0].tree = EntityTree::default();
    ui.idle();

    press_ctrl_k(&mut ui);
    ui.button("Current namespace: East");
    type_query(&mut ui, "missing-topic");
    assert!(
        ui.node(
            Role::Label,
            "Namespace lists are unavailable on messaging-only connections."
        )
        .is_some()
    );
    assert!(
        ui.node(Role::Label, "Some queue or topic lists are not loaded.")
            .is_none()
    );
    assert!(
        ui.node(
            Role::Label,
            "Expand a topic in the namespace tree to load its subscriptions."
        )
        .is_none()
    );
    ui.assert_no_commands();
}

#[test]
fn tree_filter_waits_for_explicit_topic_expansion_then_palette_finds_loaded_subscription() {
    let mut ui = seed_rich_workspace();
    let header = format!("{} East", icon(Icon::Cable));
    // Use the unbadged header label for the tree fixture.
    ui.app.connections[0].environment = None;
    ui.app.connections[0].tree.subscriptions.clear();
    ui.idle();
    ui.button(&header);
    ui.button(&format!("{} Topics (1)", icon(Icon::Radio)));
    ui.click(Role::TextInput, "Filter (Ctrl+F)");
    type_query(&mut ui, "jetstream");
    ui.idle();
    assert!(ui.app.filter.is_active());
    assert!(
        ui.node(
            Role::Button,
            &format!("{} Topics (1/1 loaded)", icon(Icon::Radio))
        )
        .is_some()
    );
    ui.assert_no_commands();
    let branch = format!(
        "{} order-events (1) · subscriptions not loaded",
        icon(Icon::Radio)
    );
    ui.button(&branch);
    let Command::ListSubscriptions { req, ns, topic } = ui.one_command() else {
        panic!("the topic disclosure must load exactly its own branch");
    };
    assert_eq!(ns, FIRST);
    assert_eq!(topic, "order-events");
    ui.events
        .send(Event::Subscriptions {
            req,
            ns,
            topic: topic.clone(),
            result: Ok(vec![SubscriptionInfo {
                properties: SubscriptionProperties {
                    topic,
                    name: "jetstream".into(),
                    ..Default::default()
                },
                runtime: EntityRuntimeInfo::default(),
            }]),
        })
        .unwrap();
    ui.idle();
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "jetstream dlq");
    assert!(
        ui.node(
            Role::Label,
            "Open Dead-letter · East / order-events/jetstream"
        )
        .is_some()
    );
    ui.assert_no_commands();
}

#[test]
fn enter_on_clear_refocuses_search_without_dispatching() {
    let mut ui = seed_rich_workspace();
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "refresh entities");
    press_key(&mut ui, Key::Tab);
    ui.idle();
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert!(ui.app.command_palette.is_open());
    assert_eq!(ui.app.command_palette.query(), "");
    type_query(&mut ui, "orders");
    assert_eq!(ui.app.command_palette.query(), "orders");
    ui.assert_no_commands();
}

#[test]
fn enter_on_focused_scope_does_not_run_the_highlighted_refresh_action() {
    let mut ui = seed_rich_workspace();
    ui.app.connections[1].tree.topics = ui.app.connections[0].tree.topics.clone();
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "refresh entities");
    assert!(
        ui.node(Role::Label, "1 of 2 topic branches loaded")
            .is_some()
    );
    // The clear button follows the populated search, then the two scope controls.
    for _ in 0..3 {
        press_key(&mut ui, Key::Tab);
        ui.idle();
    }
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert!(ui.app.command_palette.is_open());
    assert!(
        ui.node(Role::Label, "1 of 1 topic branches loaded")
            .is_some()
    );
    type_query(&mut ui, " extra");
    assert_eq!(ui.app.command_palette.query(), "refresh entities extra");
    ui.assert_no_commands();
}

#[test]
fn ctrl_k_respects_blocking_modals_and_never_hijacks_destructive_confirmation() {
    let mut ui = seed_rich_workspace();

    // Open a destructive Purge confirmation on Prod (`East/orders`).
    ui.button("Messages");
    ui.button(&format!("{} Purge", icon(Icon::Trash2)));
    assert!(ui.app.confirm.is_some());
    ui.assert_no_commands();

    // Ctrl+K must NOT open the palette while confirmation is active.
    press_ctrl_k(&mut ui);
    assert!(!ui.app.command_palette.is_open());
    assert!(ui.app.confirm.is_some());

    // Typing the confirmation name and cancelling with Escape still belong to the confirm modal.
    ui.type_name(QUEUE);
    press_key(&mut ui, Key::Escape);
    ui.idle();
    assert!(ui.app.confirm.is_none());
    assert!(!ui.app.command_palette.is_open());
    ui.assert_no_commands();

    // Active SendDialog blocks Ctrl+K, but a parked send draft allows Ctrl+K.
    ui.app.run_action(AppAction::OpenSendDialog {
        ns: FIRST,
        target: EntityPath::Queue(QUEUE.into()),
        prefill: None,
    });
    ui.idle();
    press_ctrl_k(&mut ui);
    assert!(!ui.app.command_palette.is_open());

    ui.button("Set draft aside");
    assert!(ui.app.parked_send_draft.is_some());
    press_ctrl_k(&mut ui);
    assert!(ui.app.command_palette.is_open());
    press_key(&mut ui, Key::Escape);
    ui.idle();
    assert!(!ui.app.command_palette.is_open());
}

#[test]
fn ctrl_k_single_frame_clear_same_frame_text_enter_pointer_click_and_horizontal_arrows() {
    let mut ui = seed_rich_workspace();

    // 1. Horizontal arrow keys edit inside the search box without losing focus.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "ordrs");
    press_key(&mut ui, Key::ArrowLeft);
    press_key(&mut ui, Key::ArrowLeft);
    type_query(&mut ui, "e");
    assert_eq!(ui.app.command_palette.query(), "orders");
    press_key(&mut ui, Key::ArrowRight);
    press_key(&mut ui, Key::ArrowRight);

    // 2. Single-frame Clear (`X`) after a no-match query immediately repopulates
    // results and schedules a repaint without showing "No commands available.".
    type_query(&mut ui, "zzzz-no-match");
    assert!(
        ui.node(Role::Label, "No matches in loaded entities.")
            .is_some()
    );
    let clear_bounds = ui
        .node(Role::Button, &icon(Icon::X))
        .and_then(Node::bounds)
        .expect("clear button bounds");
    #[allow(clippy::cast_possible_truncation)]
    let clear_pos = Pos2::new(
        f64::midpoint(clear_bounds.x0, clear_bounds.x1) as f32,
        f64::midpoint(clear_bounds.y0, clear_bounds.y1) as f32,
    );
    ui.frame(vec![InputEvent::PointerMoved(clear_pos)]);
    ui.frame(vec![InputEvent::PointerButton {
        pos: clear_pos,
        button: PointerButton::Primary,
        pressed: true,
        modifiers: Modifiers::NONE,
    }]);
    let repaint_delay = ui.frame(vec![InputEvent::PointerButton {
        pos: clear_pos,
        button: PointerButton::Primary,
        pressed: false,
        modifiers: Modifiers::NONE,
    }]);
    assert_eq!(ui.app.command_palette.query(), "");
    assert!(ui.node(Role::Label, "No commands available.").is_none());
    assert!(ui.node(Role::Button, "orders (East) — Tab").is_some());
    assert!(
        repaint_delay.is_zero(),
        "clear must request an immediate repaint to refocus the search box"
    );
    ui.idle();

    // 3. Same-frame Text + Enter dispatches the newly typed query, not stale pre-edit results.
    ui.frame(vec![
        InputEvent::Text("billing-retry".into()),
        InputEvent::Key {
            key: Key::Enter,
            physical_key: Some(Key::Enter),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        },
        InputEvent::Key {
            key: Key::Enter,
            physical_key: Some(Key::Enter),
            pressed: false,
            repeat: false,
            modifiers: Modifiers::NONE,
        },
    ]);
    ui.idle();
    assert!(!ui.app.command_palette.is_open());
    let billing = ScopedEntity::new(FIRST, EntityPath::Queue("billing-retry".into()));
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(TabId::Entity(billing))
    );

    // 4. Pointer-clicking a palette row dispatches and closes the modal.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "west orders");
    ui.button("orders (West) — Entity");
    assert!(!ui.app.command_palette.is_open());
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(TabId::Entity(scoped_queue(SECOND)))
    );
}

#[test]
fn ctrl_k_focuses_tabs_across_split_panes() {
    let mut ui = seed_rich_workspace();
    let east_tab = TabId::Entity(scoped_queue(FIRST));
    let west_tab = TabId::Entity(scoped_queue(SECOND));

    let east_loc = ui.app.dock.find_tab(&east_tab).expect("east tab docked");
    ui.app.dock.split(
        east_loc.node_path(),
        egui_dock::Split::Right,
        0.5,
        egui_dock::Node::leaf(west_tab.clone()),
    );
    let west_loc = ui.app.dock.find_tab(&west_tab).expect("west tab docked");
    ui.app
        .dock
        .set_focused_node_and_surface(west_loc.node_path());
    ui.idle();
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(west_tab.clone())
    );

    // Jump from the right split leaf back to East/orders in the left split leaf.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "east orders");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(east_tab)
    );

    // And jump back to West/orders in the right split leaf.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "west orders");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert_eq!(
        ui.app
            .dock
            .find_active_focused()
            .map(|(_, tab)| tab.clone()),
        Some(west_tab)
    );
}

#[test]
fn ctrl_k_isolates_background_message_table_arrows_and_ctrl_f() {
    let mut ui = seed_rich_workspace();
    ui.button("Messages");
    let scoped = scoped_queue(FIRST);
    ui.app.tab_state(&scoped).main.rows = vec![
        locked_message(1, "order-001", Uuid::from_u128(10)),
        locked_message(2, "order-002", Uuid::from_u128(11)),
    ];
    ui.idle();

    // Focus the message grid on row 0.
    let row = ui
        .node(Role::Label, "order-001")
        .and_then(Node::bounds)
        .expect("row bounds");
    #[allow(clippy::cast_possible_truncation)]
    let pos = Pos2::new(
        f64::midpoint(row.x0, row.x1) as f32,
        f64::midpoint(row.y0, row.y1) as f32,
    );
    ui.click_at(pos);
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(0));

    // Same-frame Ctrl+K + ArrowDown must NOT move the background message grid.
    ui.frame(vec![
        InputEvent::Key {
            key: Key::K,
            physical_key: Some(Key::K),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        },
        InputEvent::Key {
            key: Key::ArrowDown,
            physical_key: Some(Key::ArrowDown),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        },
    ]);
    ui.idle();
    assert!(ui.app.command_palette.is_open());
    assert_eq!(ui.app.command_palette.selected_index(), 1);
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(0));

    // Subsequent ArrowDown and Ctrl+F while open must stay inside the palette.
    press_key(&mut ui, Key::ArrowDown);
    ui.frame(vec![InputEvent::Key {
        key: Key::F,
        physical_key: Some(Key::F),
        pressed: true,
        repeat: false,
        modifiers: Modifiers::COMMAND,
    }]);
    ui.idle();
    assert_eq!(ui.app.open_entities[&scoped].main.selected, Some(0));
    assert!(!ui.app.filter.focus_requested);
}

#[test]
fn destructive_warning_disables_fetch_until_acknowledged_without_retrying() {
    let mut ui = Desktop::new();
    ui.button("Messages");
    let view = &mut ui.app.tab_state(&scoped_queue(FIRST)).main;
    let mut row = locked_message(101, "sample", Uuid::nil());
    row.lock_token = None;
    row.locked_until = None;
    row.state = MessageState::Deferred;
    view.replace_rows(vec![row]);
    view.selected = Some(0);
    view.deferred_seqs.push(101);
    ui.app.receive_messages(
        FIRST,
        message_source(false),
        ReceiveMode::ReceiveAndDelete,
        1,
    );
    let Command::ReceiveMessages {
        req, ns, source, ..
    } = ui.one_command()
    else {
        panic!("expected receive");
    };
    ui.events
        .send(Event::Messages {
            req,
            ns,
            source,
            from_seq: None,
            received: true,
            completed_at: time::OffsetDateTime::UNIX_EPOCH,
            result: Err(sift_backend::BackendError::new("timeout")),
        })
        .unwrap();
    ui.idle();
    let controls = [
        format!("{} Peek from front", icon(Icon::Search)),
        "Load more".into(),
        "By sequence…".into(),
        "Retrieve selected deferred".into(),
        format!("{} Retrieve deferred (1)", icon(Icon::ArchiveRestore)),
        format!("{} Receive with lock", icon(Icon::Download)),
        "Receive and delete…".into(),
    ];
    for label in &controls {
        assert!(
            ui.node(Role::Button, label).unwrap().is_disabled(),
            "{label}"
        );
    }
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "peek messages");
    assert!(
        ui.node(Role::Button, "Peek messages (East) — Action")
            .unwrap()
            .is_disabled()
    );
    press_key(&mut ui, Key::Enter);
    assert!(ui.app.command_palette.is_open());
    press_key(&mut ui, Key::Escape);
    ui.idle();
    ui.assert_no_commands();
    ui.button("Acknowledge warning");
    ui.idle();
    for label in &controls {
        assert!(
            !ui.node(Role::Button, label).unwrap().is_disabled(),
            "{label}"
        );
    }
    ui.assert_no_commands();
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "peek messages");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert!(matches!(
        ui.one_command(),
        Command::PeekMessages { ns: FIRST, .. }
    ));
}

#[test]
fn ctrl_k_peek_respects_busy_view_guards_and_custom_fetch_count() {
    let mut ui = seed_rich_workspace();
    let scoped = scoped_queue(FIRST);
    ui.app.tab_state(&scoped).main.fetch_count = 37;
    ui.idle();

    press_ctrl_k(&mut ui);
    type_query(&mut ui, "peek");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    assert!(matches!(
        ui.one_command(),
        Command::PeekMessages {
            ns: FIRST,
            count: 37,
            ..
        }
    ));
    assert!(ui.app.open_entities[&scoped].main.loading);

    // While loading is in flight, Peek from Ctrl+K must not clobber pending_fetch.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "peek");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    ui.assert_no_commands();

    // While a selective DLQ replay is pending, Peek on DLQ must not clear checked locks.
    {
        let tab = ui.app.tab_state(&scoped);
        tab.page = EntityPage::DeadLetter;
        tab.dead_letter.replay_pending = true;
        tab.dead_letter.checked_locks.insert("lock-1".into());
    }
    ui.idle();
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "peek");
    press_key(&mut ui, Key::Enter);
    ui.idle();
    ui.assert_no_commands();
    assert!(
        ui.app.open_entities[&scoped]
            .dead_letter
            .checked_locks
            .contains("lock-1")
    );
}

#[test]
fn ctrl_k_blocked_by_connect_create_edit_and_replay_modals() {
    let mut ui = seed_rich_workspace();
    let shortcut = ui.ctx.format_shortcut(&COMMAND_PALETTE_SHORTCUT);
    let top_trigger = format!("{} Command palette {shortcut}", icon(Icon::Search));

    let assert_blocked = |ui: &mut Desktop| {
        ui.idle();
        assert!(
            ui.node(Role::Button, &top_trigger)
                .expect("top trigger")
                .is_disabled()
        );
        press_ctrl_k(ui);
        assert!(!ui.app.command_palette.is_open());
    };

    // ConnectDialog
    ui.app.run_action(AppAction::OpenConnectDialog);
    assert_blocked(&mut ui);
    ui.app.connect_dialog = None;

    // CreateDialog
    ui.app.run_action(AppAction::OpenCreateDialog {
        ns: FIRST,
        kind: crate::state::CreateKind::Queue,
    });
    assert_blocked(&mut ui);
    ui.app.create_dialog = None;

    // EditDialog
    let info = match &ui.app.open_entities[&scoped_queue(FIRST)].info {
        Loadable::Loaded(info) => info.clone(),
        _ => panic!("expected loaded queue info"),
    };
    ui.app.run_action(AppAction::OpenEditDialog {
        ns: FIRST,
        info: Box::new(info),
    });
    assert_blocked(&mut ui);
    ui.app.edit_dialog = None;

    // ReplayDialog
    ui.app.replay_report = Some(crate::ui::replay::ReplayDialog::new(
        ReplayReport {
            source: message_source(true),
            destination: EntityPath::Queue(QUEUE.into()),
            entries: Vec::new(),
            stopped: None,
        },
        "East".into(),
    ));
    assert_blocked(&mut ui);
    ui.app.replay_report = None;
    ui.idle();
    assert!(
        !ui.node(Role::Button, &top_trigger)
            .expect("top trigger re-enabled")
            .is_disabled()
    );
}

fn make_loaded_message(seq: i64, id: &str, subject: &str, dlq_reason: Option<&str>) -> SiftMessage {
    let mut msg = locked_message(seq, id, Uuid::new_v4());
    msg.lock_token = None;
    msg.subject = Some(subject.into());
    msg.dead_letter_reason = dlq_reason.map(str::to_owned);
    msg
}

fn seed_workspace_with_saved_views() -> (Desktop, Uuid, Uuid, Uuid) {
    use sift_core::config::{
        MessageColumn, MessageTableSettings, TriageViewEdit, TriageViewSettings,
    };

    let mut ui = seed_rich_workspace();

    let mut east = NamespaceProfile::new_connection_string("East".into());
    east.id = FIRST;
    east.environment = Some(ProfileEnvironment::Prod);
    let east_priority = east
        .edit_triage_view(TriageViewEdit::Save {
            name: "Priority orders".into(),
            settings: TriageViewSettings {
                table: MessageTableSettings {
                    hidden: vec![MessageColumn::Size],
                    query: "Priority".into(),
                    scope: Some(MessageColumn::Subject),
                    ..MessageTableSettings::default()
                },
                peek_count: 37,
            },
        })
        .expect("save east priority")
        .expect("east priority id");
    let east_dlq = east
        .edit_triage_view(TriageViewEdit::Save {
            name: "Stalled DLQ".into(),
            settings: TriageViewSettings {
                table: MessageTableSettings {
                    hidden: Vec::new(),
                    query: "MaxDeliveryCountExceeded".into(),
                    scope: Some(MessageColumn::DeadLetterReason),
                    ..MessageTableSettings::default()
                },
                peek_count: 25,
            },
        })
        .expect("save east dlq")
        .expect("east dlq id");
    ui.app.config.upsert_profile(east);

    let mut west = NamespaceProfile::new_connection_string("West".into());
    west.id = SECOND;
    west.environment = Some(ProfileEnvironment::Staging);
    let west_priority = west
        .edit_triage_view(TriageViewEdit::Save {
            name: "Priority orders".into(),
            settings: TriageViewSettings {
                table: MessageTableSettings {
                    hidden: vec![MessageColumn::Deliveries],
                    query: "WestOnly".into(),
                    scope: Some(MessageColumn::Subject),
                    ..MessageTableSettings::default()
                },
                peek_count: 15,
            },
        })
        .expect("save west priority")
        .expect("west priority id");
    ui.app.config.upsert_profile(west);

    let east_tab = ui.app.tab_state(&scoped_queue(FIRST));
    east_tab.main.rows = vec![
        make_loaded_message(101, "order-101", "Priority", None),
        make_loaded_message(102, "order-102", "Standard", None),
    ];
    east_tab.dead_letter.rows = vec![
        make_loaded_message(201, "dlq-201", "Order", Some("MaxDeliveryCountExceeded")),
        make_loaded_message(202, "dlq-202", "Order", Some("TTLExpiredException")),
    ];
    ui.idle();

    (ui, east_priority, east_dlq, west_priority)
}

#[test]
fn ctrl_k_applies_saved_triage_view_to_active_entity_and_preserves_dlq_page() {
    use sift_core::config::MessageColumn;

    let (mut ui, east_priority, east_dlq, _) = seed_workspace_with_saved_views();
    let east_orders = scoped_queue(FIRST);
    assert_eq!(
        ui.app.open_entities[&east_orders].page,
        EntityPage::Overview
    );

    // Apply "Priority orders" from Overview -> switches to Messages without fetching.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "east priority orders");
    press_key(&mut ui, Key::Enter);
    ui.idle();

    assert!(!ui.app.command_palette.is_open());
    ui.assert_no_commands();
    let tab = &ui.app.open_entities[&east_orders];
    assert_eq!(tab.page, EntityPage::Messages);
    assert_eq!(tab.main.active_triage_view, Some(east_priority));
    assert_eq!(tab.main.fetch_count, 37);
    assert_eq!(tab.main.table.query, "Priority");
    assert_eq!(tab.main.table.scope, Some(MessageColumn::Subject));
    assert_eq!(tab.main.table.hidden, vec![MessageColumn::Size]);
    assert!(ui.node(Role::ComboBox, "Priority orders").is_some());
    assert!(ui.node(Role::Label, "order-101").is_some());
    assert!(ui.node(Role::Label, "order-102").is_none());
    assert!(
        ui.node(Role::Label, "Showing 1 of 2 loaded messages")
            .is_some()
    );

    // Reopening Ctrl+K on Messages shows the [Active] badge on the applied saved view.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "east priority orders");
    assert!(ui.node(Role::Label, "[Active]").is_some());
    press_key(&mut ui, Key::Escape);
    ui.idle();

    // When already on Dead-letter, applying a saved view stays on Dead-letter and leaves main intact.
    ui.button("Dead-letter (0)");
    assert_eq!(
        ui.app.open_entities[&east_orders].page,
        EntityPage::DeadLetter
    );
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "stalled dlq");
    press_key(&mut ui, Key::Enter);
    ui.idle();

    ui.assert_no_commands();
    let tab = &ui.app.open_entities[&east_orders];
    assert_eq!(tab.page, EntityPage::DeadLetter);
    assert_eq!(tab.dead_letter.active_triage_view, Some(east_dlq));
    assert_eq!(tab.dead_letter.fetch_count, 25);
    assert_eq!(tab.main.active_triage_view, Some(east_priority));
    assert!(ui.node(Role::Label, "dlq-201").is_some());
    assert!(ui.node(Role::Label, "dlq-202").is_none());
    assert!(
        ui.node(Role::Label, "Showing 1 of 2 loaded messages")
            .is_some()
    );
}

#[test]
fn ctrl_k_saved_triage_view_focuses_other_namespace_tab_and_handles_missing_target() {
    use crate::ui::command_palette::PaletteCommand;
    use sift_core::config::TriageViewEdit;

    let (mut ui, east_priority, _, west_priority) = seed_workspace_with_saved_views();
    let east_orders = scoped_queue(FIRST);
    let west_orders = scoped_queue(SECOND);

    // Open West/orders in the dock with loaded rows, then refocus East/orders.
    ui.app.open_entity_tab(&west_orders);
    ui.app.tab_state(&west_orders).main.rows = vec![
        make_loaded_message(301, "west-301", "WestOnly", None),
        make_loaded_message(302, "west-302", "Other", None),
    ];
    ui.app.open_entity_tab(&east_orders);
    ui.idle();
    assert_eq!(
        ui.app.active_dock_tab(),
        Some(TabId::Entity(east_orders.clone()))
    );

    // Executing West's saved view while East is focused switches to West/orders and applies only there.
    press_ctrl_k(&mut ui);
    type_query(&mut ui, "west priority");
    press_key(&mut ui, Key::Enter);
    ui.idle();

    ui.assert_no_commands();
    assert_eq!(
        ui.app.active_dock_tab(),
        Some(TabId::Entity(west_orders.clone()))
    );
    assert_eq!(
        ui.app.open_entities[&west_orders].page,
        EntityPage::Messages
    );
    assert_eq!(
        ui.app.open_entities[&west_orders].main.active_triage_view,
        Some(west_priority)
    );
    assert_eq!(ui.app.open_entities[&west_orders].main.fetch_count, 15);
    assert!(
        ui.app.open_entities[&east_orders]
            .main
            .active_triage_view
            .is_none()
    );
    assert!(ui.node(Role::Label, "west-301").is_some());
    assert!(ui.node(Role::Label, "west-302").is_none());

    // Close West/orders so West has no open message-capable tab -> shows guidance toast, no commands.
    let west_loc = ui
        .app
        .dock
        .find_tab(&TabId::Entity(west_orders.clone()))
        .expect("west tab in dock");
    ui.app.dock.remove_tab(west_loc);
    ui.app.open_entities.remove(&west_orders);
    ui.app.open_entity_tab(&east_orders);
    ui.idle();

    press_ctrl_k(&mut ui);
    type_query(&mut ui, "west priority");
    press_key(&mut ui, Key::Enter);
    ui.idle();

    ui.assert_no_commands();
    assert_eq!(
        ui.app.active_dock_tab(),
        Some(TabId::Entity(east_orders.clone()))
    );
    assert!(
        ui.app.open_entities[&east_orders]
            .main
            .active_triage_view
            .is_none()
    );
    assert!(
        ui.node(
            Role::Label,
            "Open a queue or subscription on 'West' to apply saved view 'Priority orders'."
        )
        .is_some()
    );

    // Deleting a saved view concurrently handles missing view gracefully without mutating state.
    ui.app
        .config
        .profile_mut(FIRST)
        .expect("east profile")
        .edit_triage_view(TriageViewEdit::Delete(east_priority))
        .expect("delete east priority");
    let ctx = ui.ctx.clone();
    ui.app.run_palette_command(
        &ctx,
        PaletteCommand::ApplySavedTriageView {
            ns: FIRST,
            view_id: east_priority,
        },
    );
    ui.idle();
    ui.assert_no_commands();
    assert!(
        ui.node(
            Role::Label,
            "This triage view no longer exists in this profile."
        )
        .is_some()
    );
}
