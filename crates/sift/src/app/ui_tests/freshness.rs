use std::time::Duration;

use sift_backend::BackendError;
use sift_mgmt::{
    EntityRuntimeInfo, MessageCountDetails, SubscriptionInfo, SubscriptionProperties, TopicInfo,
    TopicProperties,
};

use super::*;
use crate::state::EntityPage;

fn queue_info(active: i64, dead_letter: i64, scheduled: i64) -> EntityInfo {
    EntityInfo::Queue(QueueInfo {
        properties: QueueProperties {
            name: QUEUE.into(),
            ..QueueProperties::default()
        },
        runtime: EntityRuntimeInfo {
            message_count: active + dead_letter + scheduled,
            count_details: MessageCountDetails {
                active,
                dead_letter,
                scheduled,
                ..MessageCountDetails::default()
            },
            ..EntityRuntimeInfo::default()
        },
    })
}

fn subscription_info(topic: &str, name: &str, active: i64, dead_letter: i64) -> EntityInfo {
    EntityInfo::Subscription(SubscriptionInfo {
        properties: SubscriptionProperties {
            topic: topic.into(),
            name: name.into(),
            ..SubscriptionProperties::default()
        },
        runtime: EntityRuntimeInfo {
            message_count: active + dead_letter,
            count_details: MessageCountDetails {
                active,
                dead_letter,
                ..MessageCountDetails::default()
            },
            ..EntityRuntimeInfo::default()
        },
    })
}

fn has_label(ui: &Desktop, needle: &str) -> bool {
    ui.nodes
        .iter()
        .any(|node| node.role() == Role::Label && node.value() == Some(needle))
}

#[test]
fn entity_freshness_defaults_off_and_polls_only_when_opted_in_across_both_themes() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);

    // Off by default: advancing time emits no management polling and settles with no timer repaint.
    assert!(ui.node(Role::ComboBox, "Off").is_some());
    assert_eq!(
        ui.app.open_entities[&scoped].freshness.auto_refresh,
        AutoRefresh::Off
    );
    ui.time += 120.0;
    ui.idle();
    let idle_delay = ui.frame(Vec::new());
    ui.assert_no_commands();
    assert_eq!(idle_delay, Duration::MAX);

    // Opt in to 30s cadence via real ComboBox interaction.
    ui.click(Role::ComboBox, "Off");
    ui.button("30s");
    assert!(ui.node(Role::ComboBox, "30s").is_some());
    assert_eq!(
        ui.app.open_entities[&scoped].freshness.auto_refresh,
        AutoRefresh::Secs30
    );
    ui.assert_no_commands();

    // While enabled at minute-level age (>60s), wakeup is bounded by the 30s poll interval.
    let poll_delay = ui.frame(Vec::new());
    assert!(
        poll_delay <= Duration::from_secs(30),
        "expected poll wakeup within 30s, got {poll_delay:?}"
    );

    // Advance 30s -> triggers exactly one management GetEntity poll.
    ui.time += 30.0;
    ui.frame(Vec::new());
    let Command::GetEntity { req, ns, path } = ui.one_command() else {
        panic!("expected management GetEntity poll");
    };
    assert_eq!((ns, path), (FIRST, scoped.path.clone()));

    // While in flight, advancing further does not stack overlapping requests.
    ui.time += 30.0;
    ui.frame(Vec::new());
    ui.assert_no_commands();

    // Deliver updated counts -> updates active/DLQ counts, trend delta, and resets age.
    ui.events
        .send(Event::Entity {
            req,
            ns: FIRST,
            path: scoped.path.clone(),
            result: Ok(queue_info(9, 3, 1)),
        })
        .expect("deliver fresh counts");
    ui.idle();
    assert!(has_label(&ui, "Updated just now"));
    assert!(has_label(&ui, "+7"));
    assert!(has_label(&ui, "+3"));
    assert!(ui.node(Role::Button, "Dead-letter (3)").is_some());

    // After a fresh update while auto-refresh is enabled, age repaints smoothly every <= 1s.
    let smooth_delay = ui.frame(Vec::new());
    assert!(smooth_delay > Duration::ZERO && smooth_delay <= Duration::from_secs(1));

    // Advance 12s without triggering a 30s poll -> age displays "Updated 12s ago"
    // and renders cleanly in both Dark and Light themes.
    ui.time += 12.0;
    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        ui.system_theme = Some(theme);
        ui.idle();
        assert!(has_label(&ui, "Updated 12s ago"));
        assert!(has_label(&ui, "+7"));
        assert!(has_label(&ui, "+3"));
    }
    ui.assert_no_commands();
}

#[test]
fn entity_refresh_error_preserves_last_known_counts_and_recovers_on_next_success() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);

    // Seed an updated snapshot first (2 -> 14 active, 0 -> 2 DLQ).
    ui.button(&format!("{} Refresh", icon(Icon::RefreshCw)));
    let Command::GetEntity { req, .. } = ui.one_command() else {
        panic!("expected manual GetEntity refresh");
    };
    ui.events
        .send(Event::Entity {
            req,
            ns: FIRST,
            path: scoped.path.clone(),
            result: Ok(queue_info(14, 2, 0)),
        })
        .expect("deliver count snapshot");
    ui.idle();
    assert!(has_label(&ui, "+12"));
    assert!(has_label(&ui, "+2"));

    // Enable 30s polling and advance to trigger a failing poll.
    ui.click(Role::ComboBox, "Off");
    ui.button("30s");
    ui.time += 30.0;
    ui.frame(Vec::new());
    let Command::GetEntity { req: fail_req, .. } = ui.one_command() else {
        panic!("expected scheduled GetEntity poll");
    };
    ui.events
        .send(Event::Entity {
            req: fail_req,
            ns: FIRST,
            path: scoped.path.clone(),
            result: Err(BackendError::new("503 service unavailable")),
        })
        .expect("deliver transient refresh error");
    ui.idle();

    // Last-known counts, tab DLQ badge, and trend samples remain completely intact!
    assert!(matches!(
        ui.app.open_entities[&scoped].info,
        Loadable::Loaded(EntityInfo::Queue(ref q))
            if q.runtime.count_details.active == 14 && q.runtime.count_details.dead_letter == 2
    ));
    assert!(ui.node(Role::Button, "Dead-letter (2)").is_some());
    assert!(has_label(&ui, " Stale · Refresh failed "));
    assert!(has_label(&ui, "503 service unavailable"));
    assert_eq!(ui.app.open_entities[&scoped].freshness.history.len(), 2);

    // Retrying clears the stale badge and appends the new sample.
    ui.button("Retry");
    let Command::GetEntity { req: retry_req, .. } = ui.one_command() else {
        panic!("expected retry GetEntity");
    };
    ui.events
        .send(Event::Entity {
            req: retry_req,
            ns: FIRST,
            path: scoped.path.clone(),
            result: Ok(queue_info(11, 1, 0)),
        })
        .expect("deliver recovery snapshot");
    ui.idle();

    assert!(!has_label(&ui, " Stale · Refresh failed "));
    assert!(ui.node(Role::Button, "Dead-letter (1)").is_some());
    assert!(has_label(&ui, "-3"));
    assert!(has_label(&ui, "-1"));
    assert_eq!(ui.app.open_entities[&scoped].freshness.history.len(), 3);
}

#[test]
fn hidden_tab_pauses_polling_and_subscriptions_poll_while_topics_do_not() {
    let mut ui = Desktop::new();
    let queue_scoped = scoped_queue(FIRST);

    // Enable 30s polling on the focused queue tab.
    ui.click(Role::ComboBox, "Off");
    ui.button("30s");

    // Open a subscription tab and a topic tab.
    let sub_scoped = ScopedEntity::new(
        FIRST,
        EntityPath::Subscription {
            topic: "orders-topic".into(),
            name: "fulfillment".into(),
        },
    );
    ui.app.tab_state(&sub_scoped).info =
        Loadable::Loaded(subscription_info("orders-topic", "fulfillment", 5, 1));
    ui.app.open_entity_tab(&sub_scoped);
    ui.idle();

    // While focus is on the subscription tab (Off), the hidden queue tab does NOT poll.
    ui.time += 60.0;
    ui.frame(Vec::new());
    ui.assert_no_commands();

    // Opt the focused subscription into 30s polling -> only the subscription polls.
    ui.click(Role::ComboBox, "Off");
    ui.button("30s");
    ui.time += 30.0;
    ui.frame(Vec::new());
    let Command::GetEntity { req, ns, path } = ui.one_command() else {
        panic!("expected GetEntity for focused subscription");
    };
    assert_eq!((ns, path), (FIRST, sub_scoped.path.clone()));
    ui.events
        .send(Event::Entity {
            req,
            ns: FIRST,
            path: sub_scoped.path.clone(),
            result: Ok(subscription_info("orders-topic", "fulfillment", 8, 2)),
        })
        .expect("deliver subscription counts");
    ui.idle();
    assert!(has_label(&ui, "+3"));
    assert!(has_label(&ui, "+1"));

    // A topic tab has no message-count freshness selector.
    let topic_scoped = ScopedEntity::new(FIRST, EntityPath::Topic("orders-topic".into()));
    ui.app.tab_state(&topic_scoped).info = Loadable::Loaded(EntityInfo::Topic(TopicInfo {
        properties: TopicProperties {
            name: "orders-topic".into(),
            ..TopicProperties::default()
        },
        subscription_count: 1,
        size_in_bytes: 0,
        scheduled_message_count: 0,
        missing: sift_mgmt::model::MissingTopicFields::default(),
        created_at: None,
        updated_at: None,
        accessed_at: None,
    }));
    ui.app.open_entity_tab(&topic_scoped);
    ui.idle();
    assert!(ui.node(Role::ComboBox, "Off").is_none());
    assert!(ui.node(Role::ComboBox, "30s").is_none());

    // Switching back to the originally opted-in queue resumes polling immediately since >30s elapsed.
    ui.app.open_entity_tab(&queue_scoped);
    ui.frame(Vec::new());
    let Command::GetEntity { path, .. } = ui.one_command() else {
        panic!("expected resumed GetEntity for refocused queue");
    };
    assert_eq!(path, queue_scoped.path);
}

type LockSnapshot = Vec<(i64, Option<String>, Option<time::OffsetDateTime>)>;

fn lock_snapshot(view: &crate::state::MessagesView) -> LockSnapshot {
    view.rows
        .iter()
        .map(|row| {
            (
                row.sequence_number,
                row.lock_token.clone(),
                row.locked_until,
            )
        })
        .collect()
}

#[test]
fn count_polling_never_disturbs_loaded_messages_peek_locks_or_selection() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);

    let main_lock_a = Uuid::from_u128(0xAA01);
    let main_lock_b = Uuid::from_u128(0xAA02);
    let dlq_lock = Uuid::from_u128(0xDD01);

    {
        let tab = ui.app.tab_state(&scoped);
        tab.main.last_peek = Some((
            time::OffsetDateTime::UNIX_EPOCH,
            crate::state::PeekRead {
                from_seq: None,
                count: 10,
                append: false,
            },
        ));
        tab.main.rows = vec![
            locked_message(10, "msg-alpha", main_lock_a),
            locked_message(11, "msg-beta", main_lock_b),
        ];
        tab.main.selected = Some(1);
        let mut dlq_row = locked_message(201, "dlq-gamma", dlq_lock);
        dlq_row.dead_letter_reason = Some("ValidationFailed".into());
        tab.dead_letter.rows = vec![dlq_row];
        tab.dead_letter.selected = Some(0);
        tab.dead_letter.checked_locks.insert(dlq_lock.to_string());
    }

    let before_main_gen = ui.app.open_entities[&scoped].main.body_generation;
    let before_dlq_gen = ui.app.open_entities[&scoped].dead_letter.body_generation;
    let before_main_locks = lock_snapshot(&ui.app.open_entities[&scoped].main);
    let before_dlq_locks = lock_snapshot(&ui.app.open_entities[&scoped].dead_letter);

    // Switch to the Messages page, opt in to 30s polling from the compact bar,
    // trigger both a manual count refresh and an automatic scheduled refresh + error.
    ui.button("Messages");
    assert!(ui.node(Role::ComboBox, "Off").is_some());
    ui.click(Role::ComboBox, "Off");
    ui.button("30s");

    // Manual "Refresh counts" from the compact bar sends ONLY Command::GetEntity.
    ui.button(&format!("{} Refresh counts", icon(Icon::RefreshCw)));
    let Command::GetEntity { req: req1, .. } = ui.one_command() else {
        panic!("expected management-only GetEntity command");
    };
    ui.events
        .send(Event::Entity {
            req: req1,
            ns: FIRST,
            path: scoped.path.clone(),
            result: Ok(queue_info(16, 4, 0)),
        })
        .expect("deliver fresh counts");
    ui.idle();
    assert!(ui.node(Role::Button, "Dead-letter (4)").is_some());
    assert!(has_label(&ui, "+14"));
    assert!(has_label(&ui, "+4"));

    // Scheduled 30s poll also sends ONLY Command::GetEntity (never AMQP Peek/Receive).
    ui.time += 30.0;
    ui.frame(Vec::new());
    let Command::GetEntity { req: req2, .. } = ui.one_command() else {
        panic!("expected scheduled management-only GetEntity command");
    };
    ui.events
        .send(Event::Entity {
            req: req2,
            ns: FIRST,
            path: scoped.path.clone(),
            result: Err(BackendError::new("transient management timeout")),
        })
        .expect("deliver management error");
    ui.idle();
    assert!(has_label(&ui, " Stale · Refresh failed "));

    // Verify loaded messages, active PeekLock tokens/deadlines, body cache
    // generation, row selection, and DLQ replay selection are 100% untouched.
    let tab = &ui.app.open_entities[&scoped];
    assert_eq!(tab.page, EntityPage::Messages);
    assert_eq!(tab.main.selected, Some(1));
    assert_eq!(
        tab.main.last_peek.unwrap().0,
        time::OffsetDateTime::UNIX_EPOCH
    );
    assert_eq!(tab.main.body_generation, before_main_gen);
    assert_eq!(lock_snapshot(&tab.main), before_main_locks);
    assert_eq!(tab.dead_letter.selected, Some(0));
    assert_eq!(tab.dead_letter.body_generation, before_dlq_gen);
    assert!(
        tab.dead_letter
            .checked_locks
            .contains(&dlq_lock.to_string())
    );
    assert_eq!(lock_snapshot(&tab.dead_letter), before_dlq_locks);
}

#[test]
fn reconnect_clears_old_entity_state_without_cross_connection_history_contamination() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);

    // Seed an initial history sample (active=2, dlq=0) and opt in to 30s polling.
    ui.click(Role::ComboBox, "Off");
    ui.button("30s");
    assert_eq!(ui.app.open_entities[&scoped].freshness.history.len(), 1);

    // Reconnect the profile to a replacement endpoint while the tab stays open.
    let mut profile = NamespaceProfile::new_connection_string("East".into());
    profile.id = FIRST;
    ui.app.start_connect(
        profile,
        SecretString::from(
            "Endpoint=sb://east-new.servicebus.windows.net/;SharedAccessKeyName=Root;SharedAccessKey=dGVzdA==",
        ),
    );
    let Command::Connect {
        req: connect_req, ..
    } = ui.one_command()
    else {
        panic!("expected Connect command");
    };
    assert!(matches!(
        ui.app.open_entities[&scoped].info,
        Loadable::NotLoaded
    ));
    assert!(ui.app.open_entities[&scoped].freshness.history.is_empty());

    // Complete connection -> triggers RefreshEntity; run frames BEFORE Event::Entity lands.
    ui.events
        .send(Event::Connected {
            req: connect_req,
            ns: FIRST,
            result: Ok(NamespaceInfo {
                name: "east-new".into(),
                ..NamespaceInfo::default()
            }),
        })
        .expect("deliver reconnect success");
    ui.idle();
    let Command::GetEntity {
        req: entity_req, ..
    } = ui.one_command()
    else {
        panic!("expected post-reconnect GetEntity");
    };
    assert!(matches!(
        ui.app.open_entities[&scoped].info,
        Loadable::Loading
    ));
    assert!(ui.app.open_entities[&scoped].freshness.history.is_empty());

    // New connection returns active=20, dlq=5 -> history has ONLY [20/5], no bogus delta from 2/0.
    ui.events
        .send(Event::Entity {
            req: entity_req,
            ns: FIRST,
            path: scoped.path.clone(),
            result: Ok(queue_info(20, 5, 0)),
        })
        .expect("deliver post-reconnect entity");
    ui.idle();
    let freshness = &ui.app.open_entities[&scoped].freshness;
    assert_eq!(freshness.history.len(), 1);
    assert_eq!(freshness.history.last_delta(), None);
    assert_eq!(freshness.history.active_values(), vec![20]);
    assert_eq!(freshness.history.dead_letter_values(), vec![5]);
}

#[test]
fn out_of_order_entity_responses_ignore_stale_results() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);

    ui.click(Role::ComboBox, "Off");
    ui.button("30s");
    ui.time += 30.0;
    ui.frame(Vec::new());
    let Command::GetEntity { req: stale_req, .. } = ui.one_command() else {
        panic!("expected scheduled GetEntity");
    };

    // Operator triggers a newer manual refresh while the scheduled poll is still in flight.
    ui.button(&format!("{} Refresh", icon(Icon::RefreshCw)));
    let Command::GetEntity {
        req: latest_req, ..
    } = ui.one_command()
    else {
        panic!("expected manual GetEntity");
    };

    // Stale error arrives first -> must NOT clear refreshing or show stale badge.
    ui.events
        .send(Event::Entity {
            req: stale_req,
            ns: FIRST,
            path: scoped.path.clone(),
            result: Err(BackendError::new("stale timeout")),
        })
        .expect("deliver stale error");
    ui.idle();
    assert!(ui.app.open_entities[&scoped].freshness.refreshing);
    assert!(ui.app.open_entities[&scoped].freshness.last_error.is_none());

    // Latest response arrives -> updates counts and history cleanly.
    ui.events
        .send(Event::Entity {
            req: latest_req,
            ns: FIRST,
            path: scoped.path.clone(),
            result: Ok(queue_info(15, 3, 0)),
        })
        .expect("deliver latest snapshot");
    ui.idle();
    assert!(!ui.app.open_entities[&scoped].freshness.refreshing);
    assert_eq!(
        ui.app.open_entities[&scoped]
            .freshness
            .history
            .active_values(),
        vec![2, 15]
    );

    // A duplicate/late stale Ok response must also be ignored.
    ui.events
        .send(Event::Entity {
            req: stale_req,
            ns: FIRST,
            path: scoped.path.clone(),
            result: Ok(queue_info(999, 999, 0)),
        })
        .expect("deliver late stale ok");
    ui.idle();
    assert_eq!(
        ui.app.open_entities[&scoped]
            .freshness
            .history
            .active_values(),
        vec![2, 15]
    );
}

#[test]
fn multi_namespace_same_named_queues_and_tree_sync_stay_isolated() {
    let mut ui = Desktop::new();
    let east = scoped_queue(FIRST);
    let west = scoped_queue(SECOND);

    ui.click(Role::ComboBox, "Off");
    ui.button("30s");
    ui.time += 30.0;
    ui.frame(Vec::new());
    let Command::GetEntity { req, ns, path } = ui.one_command() else {
        panic!("expected GetEntity for East/orders");
    };
    assert_eq!((ns, path), (FIRST, east.path.clone()));

    ui.events
        .send(Event::Entity {
            req,
            ns: FIRST,
            path: east.path.clone(),
            result: Ok(queue_info(18, 4, 1)),
        })
        .expect("deliver East counts");
    ui.idle();

    // East's tree and freshness history updated; West's same-named queue is completely untouched.
    assert!(matches!(
        &ui.app.connections[0].tree.queues,
        Loadable::Loaded(queues) if queues[0].runtime.count_details.active == 18 && queues[0].runtime.count_details.dead_letter == 4
    ));
    assert!(matches!(
        &ui.app.connections[1].tree.queues,
        Loadable::Loaded(queues) if queues[0].runtime.count_details.active == 0 && queues[0].runtime.count_details.dead_letter == 2
    ));
    assert_eq!(ui.app.open_entities[&east].freshness.history.len(), 2);
    assert!(ui.app.open_entities[&west].freshness.history.is_empty());
    assert_eq!(
        ui.app.open_entities[&west].freshness.auto_refresh,
        AutoRefresh::Off
    );
}

#[test]
fn popped_out_entity_polls_while_open_and_backend_disconnect_stops_retries() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);

    // Opt in to 30s polling and pop the entity out into a detached viewport.
    ui.click(Role::ComboBox, "Off");
    ui.button("30s");
    ui.button(&format!("{} Pop out", icon(Icon::ExternalLink)));
    assert!(ui.app.popped_out.contains(&scoped));
    assert!(
        ui.app
            .dock
            .find_tab(&TabId::Entity(scoped.clone()))
            .is_none()
    );

    // Detached entity still polls on schedule while its viewport remains open.
    ui.time += 30.0;
    ui.frame(Vec::new());
    let Command::GetEntity { req, .. } = ui.one_command() else {
        panic!("expected GetEntity for popped-out entity");
    };
    ui.events
        .send(Event::Entity {
            req,
            ns: FIRST,
            path: scoped.path.clone(),
            result: Ok(queue_info(7, 1, 0)),
        })
        .expect("deliver popped-out counts");
    ui.idle();
    assert_eq!(
        ui.app.open_entities[&scoped]
            .freshness
            .history
            .active_values(),
        vec![2, 7]
    );

    // Add a second tab stuck in initial Loadable::Loading and drop the event channel
    // to simulate backend termination: loading tab fails cleanly and all polling stops.
    let pending_tab = ScopedEntity::new(FIRST, EntityPath::Queue("pending-q".into()));
    {
        let tab = ui.app.tab_state(&pending_tab);
        tab.info = Loadable::Loading;
        tab.pending_info = Some(RequestId(999));
        tab.freshness.begin_refresh();
    }
    let (dead_tx, dead_rx) = unbounded();
    drop(dead_tx);
    ui.app.evt_rx = dead_rx;
    ui.idle();

    assert!(matches!(
        ui.app.open_entities[&pending_tab].info,
        Loadable::Failed(ref msg) if msg.contains("backend stopped")
    ));
    assert_eq!(
        ui.app.open_entities[&scoped].freshness.auto_refresh,
        AutoRefresh::Off
    );
    ui.time += 120.0;
    ui.frame(Vec::new());
    ui.assert_no_commands();
}

fn rect_overlaps(a: egui::accesskit::Rect, b: egui::accesskit::Rect) -> bool {
    a.x0 < b.x1 && b.x0 < a.x1 && a.y0 < b.y1 && b.y0 < a.y1
}

fn find_bounds(nodes: &[Node], role: Role, text: &str) -> egui::accesskit::Rect {
    nodes
        .iter()
        .find(|node| node.role() == role && control_text(node) == Some(text))
        .unwrap_or_else(|| panic!("missing {role:?}: {text}"))
        .bounds()
        .expect("node bounds")
}

fn assert_freshness_clear_of_trailing(
    nodes: &[Node],
    viewport_width: f64,
    trailing_button: &str,
    freshness_controls: &[(Role, &str)],
    expect_inline: bool,
) {
    let trailing = find_bounds(nodes, Role::Button, trailing_button);
    assert!(
        trailing.x0 >= 0.0 && trailing.x1 <= viewport_width + 0.5,
        "{trailing_button} clipped outside 0..={viewport_width}: {trailing:?}"
    );
    for &(role, text) in freshness_controls {
        let bounds = find_bounds(nodes, role, text);
        assert!(
            bounds.x0 >= 0.0 && bounds.x1 <= viewport_width + 0.5,
            "{role:?} {text:?} clipped outside 0..={viewport_width}: {bounds:?}"
        );
        assert!(
            !rect_overlaps(bounds, trailing),
            "{role:?} {text:?} ({bounds:?}) overlaps {trailing_button} ({trailing:?})"
        );
        let same_row = bounds.y0 < trailing.y1 && trailing.y0 < bounds.y1;
        if expect_inline {
            assert!(
                same_row && bounds.x1 <= trailing.x0 + 0.5,
                "expected {role:?} {text:?} ({bounds:?}) inline left of {trailing_button} ({trailing:?})"
            );
        } else {
            assert!(
                !same_row && bounds.y0 >= trailing.y1 - 0.5,
                "expected {role:?} {text:?} ({bounds:?}) wrapped below {trailing_button} ({trailing:?})"
            );
        }
    }
}

fn render_at_size(ui: &mut Desktop, size: egui::Vec2) -> Vec<Node> {
    let mut nodes = Vec::new();
    for _ in 0..2 {
        ui.time += 0.1;
        let output = ui.ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, size)),
                time: Some(ui.time),
                ..Default::default()
            },
            |frame_ui| {
                ui.app.run_logic(frame_ui.ctx());
                ui.app.render_frame(frame_ui);
            },
        );
        nodes = output
            .platform_output
            .accesskit_update
            .expect("accessibility tree")
            .nodes
            .into_iter()
            .map(|(_, node)| node)
            .collect();
    }
    nodes
}

fn render_popped_at_size(ui: &mut Desktop, scoped: &ScopedEntity, size: egui::Vec2) -> Vec<Node> {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    crate::icons::install(&ctx);
    let mut nodes = Vec::new();
    for step in 1..=2 {
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, size)),
                time: Some(f64::from(step) * 0.1),
                ..Default::default()
            },
            |frame_ui| {
                let mut actions = Vec::new();
                tabs::render_entity(
                    frame_ui,
                    &ui.app.connections,
                    &mut ui.app.open_entities,
                    &ui.app.config,
                    scoped,
                    true,
                    &mut actions,
                );
            },
        );
        nodes = output
            .platform_output
            .accesskit_update
            .expect("popped accessibility tree")
            .nodes
            .into_iter()
            .map(|(_, node)| node)
            .collect();
    }
    nodes
}

#[test]
fn compact_freshness_never_overlaps_or_clips_pop_out_or_dock_across_sizes() {
    let pop_out = format!("{} Pop out", icon(Icon::ExternalLink));
    let dock = format!("{} Dock", icon(Icon::ArrowDownToLine));
    let refresh_counts = format!("{} Refresh counts", icon(Icon::RefreshCw));

    // 1. Wide main window with the transfer dead-letter tab: fits inline cleanly.
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);
    ui.button("Messages");
    let nodes = render_at_size(&mut ui, egui::vec2(1440.0, 900.0));
    assert_freshness_clear_of_trailing(
        &nodes,
        1440.0,
        &pop_out,
        &[
            (Role::ComboBox, "Off"),
            (Role::Button, &refresh_counts),
            (Role::Label, "Active"),
            (Role::Label, "DLQ"),
        ],
        true,
    );

    // 2. Default 1280x800 with Staging badge, 5-digit counts/deltas, and active refresh spinner:
    // falls back cleanly below the page row with zero overlap or clipping.
    ui.app.connections[0].environment = Some(ProfileEnvironment::Staging);
    {
        let tab = ui.app.tab_state(&scoped);
        tab.info = Loadable::Loaded(queue_info(12_345, 1_234, 0));
        tab.freshness.record_success(
            Some(crate::ui::freshness::CountSample {
                active: 12_100,
                dead_letter: 1_200,
            }),
            1.0,
        );
        tab.freshness.record_success(
            Some(crate::ui::freshness::CountSample {
                active: 12_345,
                dead_letter: 1_234,
            }),
            2.0,
        );
        tab.freshness.begin_refresh();
    }
    let nodes = render_at_size(&mut ui, egui::vec2(1280.0, 800.0));
    assert_freshness_clear_of_trailing(
        &nodes,
        1280.0,
        &pop_out,
        &[
            (Role::ComboBox, "Off"),
            (Role::Button, &refresh_counts),
            (Role::Label, "12345"),
            (Role::Label, "+245"),
            (Role::Label, "1234"),
            (Role::Label, "+34"),
        ],
        false,
    );

    // 3. Narrow 900x600 main window also falls back cleanly with zero overlap or clipping.
    let nodes = render_at_size(&mut ui, egui::vec2(900.0, 600.0));
    assert_freshness_clear_of_trailing(
        &nodes,
        900.0,
        &pop_out,
        &[
            (Role::ComboBox, "Off"),
            (Role::Button, &refresh_counts),
            (Role::Label, "DLQ"),
            (Role::Label, "+34"),
        ],
        false,
    );

    // 4. Default popped-out 900x640 window renders Dock button without overlap or clipping,
    // both for large refreshing counts and for minimal single-digit counts without env badge.
    let popped_nodes = render_popped_at_size(&mut ui, &scoped, egui::vec2(900.0, 640.0));
    assert_freshness_clear_of_trailing(
        &popped_nodes,
        900.0,
        &dock,
        &[
            (Role::ComboBox, "Off"),
            (Role::Button, &refresh_counts),
            (Role::Label, "12345"),
            (Role::Label, "1234"),
            (Role::Label, "+34"),
        ],
        false,
    );

    let mut minimal_ui = Desktop::new();
    minimal_ui.button("Messages");
    let minimal_popped = render_popped_at_size(&mut minimal_ui, &scoped, egui::vec2(900.0, 640.0));
    assert_freshness_clear_of_trailing(
        &minimal_popped,
        900.0,
        &dock,
        &[
            (Role::ComboBox, "Off"),
            (Role::Button, &refresh_counts),
            (Role::Label, "Active"),
            (Role::Label, "DLQ"),
        ],
        false,
    );
}
