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
    for theme in [egui::ThemePreference::Dark, egui::ThemePreference::Light] {
        ui.ctx.set_theme(theme);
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
        tab.main.rows = vec![
            locked_message(10, "msg-alpha", main_lock_a),
            locked_message(11, "msg-beta", main_lock_b),
        ];
        tab.main.selected = Some(1);
        let mut dlq_row = locked_message(201, "dlq-gamma", dlq_lock);
        dlq_row.dead_letter_reason = Some("ValidationFailed".into());
        tab.dead_letter.rows = vec![dlq_row];
        tab.dead_letter.selected = Some(0);
        tab.dead_letter.replay_tokens.insert(dlq_lock.to_string());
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
    assert_eq!(tab.main.body_generation, before_main_gen);
    assert_eq!(lock_snapshot(&tab.main), before_main_locks);
    assert_eq!(tab.dead_letter.selected, Some(0));
    assert_eq!(tab.dead_letter.body_generation, before_dlq_gen);
    assert!(
        tab.dead_letter
            .replay_tokens
            .contains(&dlq_lock.to_string())
    );
    assert_eq!(lock_snapshot(&tab.dead_letter), before_dlq_locks);
}
