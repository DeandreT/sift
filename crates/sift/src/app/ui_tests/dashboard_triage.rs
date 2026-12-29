use sift_core::config::{MessageColumn, MessageSort, ProfileEnvironment, SortDirection};
use sift_mgmt::{
    EntityRuntimeInfo, MessageCountDetails, QueueInfo, QueueProperties, SubscriptionInfo,
    SubscriptionProperties, TopicInfo, TopicProperties,
};

use super::*;
use crate::state::{DashboardEnvFilter, DashboardSortColumn, EntityPage, Loadable};

fn make_queue(
    name: &str,
    active: i64,
    dead_letter: i64,
    scheduled: i64,
    size_bytes: i64,
    max_mb: i64,
) -> QueueInfo {
    QueueInfo {
        properties: QueueProperties {
            name: name.to_owned(),
            max_size_in_megabytes: max_mb,
            ..QueueProperties::default()
        },
        runtime: EntityRuntimeInfo {
            message_count: active + dead_letter + scheduled,
            size_in_bytes: size_bytes,
            count_details: MessageCountDetails {
                active,
                dead_letter,
                scheduled,
                ..MessageCountDetails::default()
            },
            ..EntityRuntimeInfo::default()
        },
    }
}

fn make_sub(topic: &str, name: &str, active: i64, dead_letter: i64) -> SubscriptionInfo {
    SubscriptionInfo {
        properties: SubscriptionProperties {
            topic: topic.to_owned(),
            name: name.to_owned(),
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
    }
}

fn desktop_for_dashboard() -> Desktop {
    let mut ui = Desktop::new();
    let third = Uuid::from_u128(3);
    ui.app.connections[0].environment = Some(ProfileEnvironment::Prod);
    ui.app.connections[0].tree.queues = Loadable::Loaded(vec![
        make_queue("orders", 120, 42, 3, 850 * 1024 * 1024, 1024),
        make_queue("billing", 15, 0, 8, 12 * 1024 * 1024, 1024),
    ]);
    ui.app.connections[0].tree.subscriptions.insert(
        "events".into(),
        Loadable::Loaded(vec![make_sub("events", "audit", 9, 95)]),
    );

    ui.app.connections[1].environment = Some(ProfileEnvironment::Staging);
    ui.app.connections[1].tree.queues =
        Loadable::Loaded(vec![make_queue("shipments", 500, 7, 0, 256 * 1024, 2048)]);

    let mut dev = Connection::connecting(third, "Dev".into(), Some(ProfileEnvironment::Dev));
    dev.info = Some(NamespaceInfo {
        name: "dev-ns".into(),
        ..NamespaceInfo::default()
    });
    dev.tree.queues = Loadable::Loaded(vec![make_queue("sandbox", 4, 0, 0, 0, 1024)]);
    ui.app.connections.push(dev);

    ui.app.dock.push_to_focused_leaf(TabId::Dashboard);
    if let Some(location) = ui.app.dock.find_tab(&TabId::Dashboard) {
        let _ = ui.app.dock.set_active_tab(location);
        ui.app
            .dock
            .set_focused_node_and_surface(location.node_path());
    }
    ui.idle();
    ui
}

#[test]
fn saved_trace_reviews_bindings_and_restores_without_dispatch() {
    use sift_backend::investigation::saved::Settings;
    use sift_backend::investigation::search::{Mode, Query};
    use sift_backend::investigation::{Limits, Target};
    use sift_core::message::PropertyValue;
    let mut ui = Desktop::new();
    let mut profile = NamespaceProfile::new_connection_string("East".into());
    profile.id = FIRST;
    profile.endpoint = Some(
        "sb://sample.servicebus.windows.net/"
            .parse()
            .expect("endpoint"),
    );
    ui.app.config.upsert_profile(profile);
    let query = Query {
        version: 1,
        mode: Mode::Trace,
        id: PropertyValue::Ulong(42),
        targets: vec![Target {
            profile: FIRST,
            host: "sample.servicebus.windows.net".into(),
            source: MessageSource::main(EntityPath::Queue(QUEUE.into())),
            broker_count: None,
        }],
        limits: Limits {
            total: 17,
            ..Limits::default()
        },
    };
    let settings = Settings {
        name: "Audit".into(),
        include_values: true,
        selected_only: true,
    };
    let plan = settings
        .search(&ui.app.config, &query, "orders")
        .expect("plan");
    let dir = tempfile::tempdir().expect("directory");
    let file = dir.path().join("trace.json");
    plan.save(&file).expect("save");
    ui.app.review_saved(&file);
    ui.idle();
    ui.assert_no_commands();
    ui.button("Refresh local bindings");
    ui.button("Review sources and criteria");
    ui.idle();
    let dialog = ui.app.search.as_ref().expect("review opened");
    let (restored, filter, selected_only) = dialog.reviewed_settings();
    assert_eq!(filter, "orders");
    assert!(selected_only);
    assert_eq!(restored.mode, Mode::Trace);
    assert_eq!(restored.limits.total, 17);
    assert_eq!(restored.targets.len(), 1);
    assert_eq!(restored.targets[0].source, query.targets[0].source);
    assert_eq!(restored.id, PropertyValue::Ulong(42));
    ui.assert_no_commands();
    ui.button("Close search");
    check_cli_trace_handoff(&mut ui, dir.path());
    ui.app.config.profiles.clear();
    ui.app.review_saved(&file);
    ui.idle();
    assert!(ui.node(Role::Label, "Missing profile").is_some());
    ui.assert_no_commands();
}

// CLI process coverage compares its actual --save-as output to this fixture.
fn check_cli_trace_handoff(ui: &mut Desktop, dir: &std::path::Path) {
    use sift_backend::investigation::search::Mode;
    use sift_core::message::PropertyValue;
    let path = dir.join("from-cli.json");
    let bytes = include_bytes!("../../../../cli/tests/support/desktop-trace-v1.json");
    std::fs::write(&path, bytes).expect("CLI fixture");
    ui.app.review_saved(&path);
    ui.idle();
    assert!(ui.app.search.is_none());
    ui.assert_no_commands();
    ui.button("Review sources and criteria");
    ui.idle();
    let dialog = ui.app.search.as_ref().expect("CLI trace review");
    let (query, filter, selected_only) = dialog.reviewed_settings();
    assert_eq!(query.mode, Mode::Trace);
    assert_eq!(query.id, PropertyValue::Ulong(42));
    assert_eq!(filter, "orders");
    assert!(selected_only);
    assert_eq!(query.targets.len(), 2);
    // The ordinary picker sorts DLQ before Main. Restore the CLI order instead.
    for (target, expected) in query.targets.iter().zip([
        MessageSource::main(EntityPath::Queue(QUEUE.into())),
        MessageSource::dead_letter(EntityPath::Queue(QUEUE.into())),
    ]) {
        assert_eq!(target.profile, FIRST);
        assert_eq!(target.host, "sample.servicebus.windows.net");
        assert_eq!(target.source, expected);
    }
    let limits = query.limits;
    assert_eq!((limits.per_source, limits.total), (9, 17));
    assert_eq!(
        (limits.source_bytes, limits.total_bytes),
        (524_289, 1_048_579)
    );
    assert_eq!((limits.source_ms, limits.total_ms), (1234, 4321));
    replay::inspect_and_preview_order(&query.targets, &query.id);
    ui.assert_no_commands();
    ui.button("Close search");
    ui.app.review_saved(&path);
    ui.idle();
    // Even a change after successful local resolution must stop restoration.
    let profile = ui
        .app
        .config
        .profiles
        .iter_mut()
        .find(|p| p.id == FIRST)
        .expect("profile");
    profile.endpoint = Some(
        "sb://rebound.servicebus.windows.net/"
            .parse()
            .expect("host"),
    );
    ui.button("Review sources and criteria");
    ui.idle();
    assert!(ui.app.search.is_none());
    assert!(
        ui.node(Role::Label, "Namespace host changed or missing")
            .is_some()
    );
    ui.button("Close saved review");
    assert_eq!(
        std::fs::read(&path).expect("unchanged file"),
        bytes.as_slice()
    );
    ui.assert_no_commands();
}

#[test]
fn trace_from_selected_typed_id_opens_review_without_dispatch() {
    use sift_core::message::{BrokerIds, PropertyValue};
    let mut ui = Desktop::new();
    ui.button("Messages");
    let mut row = locked_message(1, "order-001", Uuid::from_u128(10));
    row.broker_ids = Some(Box::new(BrokerIds {
        message: Some(PropertyValue::String("not-correlation".into())),
        correlation: Some(PropertyValue::Ulong(42)),
        data_sections: 1,
    }));
    let grid = &mut ui.app.tab_state(&scoped_queue(FIRST)).main;
    grid.rows = vec![row];
    grid.selected = Some(0);
    ui.idle();
    ui.button("View");
    ui.button("Trace selected message’s correlation…");
    assert!(ui.app.search.is_some());
    ui.assert_no_commands();
    ui.button("Close search");
    ui.assert_no_commands();
}

#[test]
fn investigation_expands_a_completed_group_in_place() {
    use sift_backend::archive::reader::Stop;
    use sift_backend::investigation::{Coverage, Detail, Finding, Group, Limits, Report, Target};

    let mut ui = desktop_for_dashboard();
    ui.button("Investigate dead letters…");
    let mut group = Group::default();
    group.reason = Some("Expired".into());
    group.messages.push(Detail {
        sequence: "42".into(),
        enqueued: None,
        description: Some("Synthetic sample".into()),
    });
    let target = Target {
        profile: FIRST,
        host: "sample.servicebus.windows.net".into(),
        source: MessageSource::dead_letter(EntityPath::Queue("orders".into())),
        broker_count: Some(2),
    };
    let finding = Finding {
        target,
        coverage: Coverage::Complete,
        stop: Stop::EmptyPage,
        inspected: 1,
        body_bytes: 10,
        groups: vec![group],
    };
    ui.app.investigation.as_mut().unwrap().report = Some(Report {
        progress_stop: None,
        limits: Limits::default(),
        inspected: 1,
        body_bytes: 10,
        sources: vec![finding],
    });
    ui.idle();
    let detail = "#42 · Enqueued unknown · Synthetic sample";
    assert!(ui.node(Role::Label, detail).is_none());
    ui.button("1 × Expired · property — · unknown → unknown");
    ui.idle();
    assert!(ui.node(Role::Label, detail).is_some());
    ui.assert_no_commands();
}

#[test]
fn investigation_selects_explicit_cross_profile_targets_without_browse_actions() {
    let mut ui = desktop_for_dashboard();
    let tabs = ui.app.open_entities.len();
    ui.button("Investigate dead letters…");
    ui.assert_no_commands();
    for (ns, name, path) in [
        (FIRST, "East", "subscription events/audit"),
        (SECOND, "West", "queue shipments"),
    ] {
        let label =
            format!("{name} · sample.servicebus.windows.net · {ns} · {path}/$DeadLetterQueue");
        ui.click(Role::CheckBox, &label);
    }
    ui.assert_no_commands();
    ui.button("Start read-only scan");
    let start = std::time::Instant::now();
    while ui
        .node(Role::Button, "Export investigation JSON…")
        .is_none()
    {
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        ui.idle();
        std::thread::yield_now();
    }
    ui.button("Close investigation");
    assert_eq!(ui.app.open_entities.len(), tabs);
    ui.assert_no_commands();
}

#[test]
fn dashboard_sorts_filters_and_opens_entity_directly_on_dead_letter_tab() {
    let mut ui = desktop_for_dashboard();

    // Sort by Dead-letter -> immediately sorts descending (hot DLQs first).
    ui.button("Dead-letter");
    assert_eq!(
        ui.app.dashboard.sort_column,
        DashboardSortColumn::DeadLetter
    );
    assert_eq!(ui.app.dashboard.sort_direction, SortDirection::Descending);
    assert!(ui.node(Role::Button, "Dead-letter ↓").is_some());
    assert!(ui.node(Role::Label, "5 loaded rows").is_some());

    // Toggle DLQ > 0 only -> hides zero-DLQ entities.
    ui.button("DLQ > 0 only");
    assert!(ui.app.dashboard.dlq_only);
    assert!(ui.node(Role::Label, "3 of 5 loaded rows").is_some());

    // Narrow by environment: Prod -> keeps orders (42) and events/audit (95).
    ui.button("Prod");
    assert_eq!(ui.app.dashboard.env_filter, DashboardEnvFilter::Prod);
    assert!(ui.node(Role::Label, "2 of 5 loaded rows").is_some());

    // Narrow by name search -> keeps only orders.
    ui.type_confirmation("Filter entities", "ord");
    assert!(ui.node(Role::Label, "1 of 5 loaded rows").is_some());

    // Fast DLQ navigation: clicking the Dead-letter count cell opens the entity directly on Dead-letter.
    ui.button("Open Dead-letter for East · orders (42)");
    let target = scoped_queue(FIRST);
    assert_eq!(ui.app.open_entities[&target].page, EntityPage::DeadLetter);
    assert_eq!(ui.app.active_dock_tab(), Some(TabId::Entity(target)));

    // Switch back to the Dashboard tab and verify Clear filters restores all 5 entities.
    ui.button("Dashboard");
    ui.button("Clear filters");
    assert!(!ui.app.dashboard.has_active_filters());
    assert!(ui.node(Role::Label, "5 loaded rows").is_some());
    ui.assert_no_commands();
}

pub(super) fn topic(name: &str) -> TopicInfo {
    TopicInfo {
        missing: sift_mgmt::model::MissingTopicFields::default(),
        properties: TopicProperties {
            name: name.into(),
            ..TopicProperties::default()
        },
        subscription_count: 1,
        size_in_bytes: 0,
        scheduled_message_count: 0,
        created_at: None,
        updated_at: None,
        accessed_at: None,
    }
}

#[test]
fn dashboard_distinguishes_partial_counts_and_preserves_the_last_good_branch() {
    const INCOMPLETE: &str = "Incomplete coverage — counts may be missing";
    let mut ui = desktop_for_dashboard();
    ui.app.connections.truncate(1);
    ui.app.connections[0].tree.topics = Loadable::Loaded(vec![topic("events"), topic("unopened")]);
    ui.idle();
    ui.button("DLQ > 0 only");
    assert!(ui.node(Role::Label, "2 of 3 loaded rows").is_some());
    assert!(ui.node(Role::Label, INCOMPLETE).is_some());
    ui.button("Coverage details");
    assert!(
        ui.node(Role::Label, "East · unopened subscriptions — Not loaded")
            .is_some()
    );
    ui.assert_no_commands();

    let request = |ui: &mut Desktop| {
        ui.app.run_action(AppAction::LoadSubscriptions {
            ns: FIRST,
            topic: "events".into(),
        });
        let Command::ListSubscriptions {
            req,
            ns: FIRST,
            topic,
        } = ui.one_command()
        else {
            panic!("expected the existing subscriptions request");
        };
        assert_eq!(topic, "events");
        ui.idle();
        req
    };
    let respond = |ui: &mut Desktop, req, result| {
        ui.events
            .send(Event::Subscriptions {
                req,
                ns: FIRST,
                topic: "events".into(),
                result,
            })
            .expect("fixture replies");
        ui.idle();
    };
    let req = request(&mut ui);
    respond(&mut ui, req, Ok(vec![make_sub("events", "audit", 9, 95)]));

    let req = request(&mut ui);
    let stale_count = "Visible loaded rows (partial coverage; includes stale values) — active 129, dead-letter 137, scheduled 3";
    assert!(ui.node(Role::Label, stale_count).is_some());
    respond(
        &mut ui,
        req,
        Err(sift_backend::BackendError::new("Denied in the fixture")),
    );
    assert!(ui.node(Role::Label, stale_count).is_some());
    assert!(ui.nodes.iter().filter_map(control_text).any(|text| {
        text.starts_with("East · events subscriptions — Refresh failed · Stale · Last good: 1")
    }));

    let req = request(&mut ui);
    respond(&mut ui, req, Ok(vec![make_sub("events", "audit", 9, 0)]));
    assert!(ui.node(Role::Label, "1 of 3 loaded rows").is_some());
    assert!(ui.node(Role::Label, stale_count).is_none());
    assert!(ui.node(Role::Label, INCOMPLETE).is_some());
    ui.assert_no_commands();
}

#[test]
fn dashboard_palette_refresh_preserves_old_counts_until_topic_fanout() {
    let mut ui = desktop_for_dashboard();
    ui.app.connections.truncate(1);
    let tree = &mut ui.app.connections[0].tree;
    tree.topics = Loadable::Loaded(vec![topic("events")]);
    tree.subscriptions.insert(
        "removed".into(),
        Loadable::Loaded(vec![make_sub("removed", "obsolete", 100, 100)]),
    );
    ui.idle();
    ui.button("Coverage details");
    let refresh = |ui: &mut Desktop| {
        ui.app.refresh_palette_entities(Some(FIRST));
        let Command::ListQueues { req, ns: FIRST } = ui.commands.try_recv().unwrap() else {
            panic!("queue refresh");
        };
        ui.events
            .send(Event::Queues {
                req,
                ns: FIRST,
                result: Ok(Vec::new()),
            })
            .unwrap();
        let Command::ListTopics { req, ns: FIRST } = ui.one_command() else {
            panic!("topic refresh");
        };
        ui.idle();
        req
    };
    let req = refresh(&mut ui);
    let stale = "Visible loaded rows (partial coverage; includes stale values) — active 9, dead-letter 95, scheduled 0";
    assert!(ui.node(Role::Label, stale).is_some());
    ui.events
        .send(Event::Topics {
            req,
            ns: FIRST,
            result: Err(sift_backend::BackendError::new("Denied")),
        })
        .unwrap();
    ui.idle();
    assert!(ui.node(Role::Label, stale).is_some());
    ui.assert_no_commands();
    let req = refresh(&mut ui);
    ui.events
        .send(Event::Topics {
            req,
            ns: FIRST,
            result: Ok(vec![topic("events")]),
        })
        .unwrap();
    ui.idle();
    assert!(
        matches!(ui.one_command(), Command::ListSubscriptions { ns: FIRST, topic, .. } if topic == "events")
    );
    assert!(ui.node(Role::Label, stale).is_some());
}

fn refresh_counts(ui: &mut Desktop, result: Result<Vec<QueueInfo>, sift_backend::BackendError>) {
    ui.button(&format!("{} Refresh", icon(Icon::RefreshCw)));
    let Command::ListQueues { req, ns: FIRST } = ui.commands.try_recv().unwrap() else {
        panic!("expected only queue and topic lists");
    };
    let Command::ListTopics {
        req: topics,
        ns: FIRST,
    } = ui.one_command()
    else {
        panic!("expected topic list");
    };
    ui.events
        .send(Event::Queues {
            req,
            ns: FIRST,
            result,
        })
        .unwrap();
    ui.events
        .send(Event::Topics {
            req: topics,
            ns: FIRST,
            result: Ok(vec![]),
        })
        .unwrap();
    ui.idle();
    ui.assert_no_commands();
}

#[test]
fn dashboard_missing_metrics_stay_unknown_through_refresh_filter_and_dlq_navigation() {
    let mut ui = desktop_for_dashboard();
    ui.app.connections.truncate(1);
    ui.app.connections[0].tree.subscriptions.clear();
    ui.idle();
    refresh_counts(
        &mut ui,
        Ok(vec![make_queue("partial", 4, 5, 0, 1024, 1024)]),
    );
    assert!(ui.node(Role::Label, "Complete count coverage").is_some());
    let mut explicit = make_queue("explicit", 0, 0, 0, 0, 1024);
    explicit.runtime.missing.queue_quota = true;
    let mut absent = make_queue("absent", 0, 0, 0, 0, 1024);
    absent.runtime.missing = sift_mgmt::model::MissingRuntimeFields {
        active: true,
        dead_letter: true,
        scheduled: true,
        transfer: true,
        size_in_bytes: true,
        message_count: true,
        queue_quota: true,
    };
    let mut partial = make_queue("partial", 7, 0, 0, 128, 1024);
    partial.runtime.message_count = 9;
    partial.runtime.missing.dead_letter = true;
    partial.runtime.missing.queue_quota = true;
    refresh_counts(&mut ui, Ok(vec![explicit, absent, partial]));
    ui.button("Coverage details");
    assert!(
        ui.nodes
            .iter()
            .filter_map(control_text)
            .any(|text| text.contains("Partial metrics · Last good:")
                && text.ends_with("active 4, dead-letter 5, scheduled 0"))
    );
    assert!(ui.node(Role::Label, "Complete count coverage").is_none());
    assert!(
        ui.node(
            Role::Label,
            "Visible loaded rows (partial coverage) — active —, dead-letter —, scheduled —"
        )
        .is_some()
    );
    assert!(
        ui.node(Role::Button, "Open Dead-letter for absent (—)")
            .is_some()
    );
    assert!(
        ui.node(Role::Button, "Open Dead-letter for explicit (0)")
            .is_some()
    );
    assert!(ui.node(Role::Label, "0 B").is_some());
    ui.button("Dead-letter");
    ui.button("DLQ > 0 only");
    assert!(ui.node(Role::Label, "0 of 3 loaded rows").is_some());
    ui.button("DLQ > 0 only");
    ui.type_confirmation("Filter entities", "partial");
    assert!(
        ui.node(
            Role::Label,
            "Visible loaded rows (partial coverage) — active 7, dead-letter —, scheduled 0"
        )
        .is_some()
    );
    assert!(ui.node(Role::Label, "128 B").is_some());
    ui.type_confirmation("Filter entities", "explicit");
    assert!(
        ui.node(
            Role::Label,
            "Visible loaded rows (partial coverage) — active 0, dead-letter 0, scheduled 0"
        )
        .is_some()
    );
    ui.button("Clear filters");
    ui.assert_no_commands();
    ui.button("Open Dead-letter for partial (—)");
    let target = ScopedEntity::new(FIRST, EntityPath::Queue("partial".into()));
    assert_eq!(ui.app.open_entities[&target].page, EntityPage::DeadLetter);
    ui.button("Dashboard");
    ui.assert_no_commands();
    refresh_counts(&mut ui, Err(sift_backend::BackendError::new("Denied")));
    assert!(ui.node(Role::Label,"Visible loaded rows (partial coverage; includes stale values) — active 4, dead-letter 5, scheduled 0").is_some());
    refresh_counts(&mut ui, Ok(vec![make_queue("partial", 8, 0, 0, 128, 1024)]));
    assert!(ui.node(Role::Label, "Complete count coverage").is_some());
    assert!(
        ui.node(Role::Button, "Open Dead-letter for partial (0)")
            .is_some()
    );
    ui.assert_no_commands();
}

#[test]
fn dashboard_zero_is_only_complete_after_successful_empty_subscription_read() {
    let mut ui = desktop_for_dashboard();
    ui.app.connections.truncate(1);
    let tree = &mut ui.app.connections[0].tree;
    tree.queues = Loadable::Loaded(vec![make_queue("orders", 0, 0, 0, 0, 1024)]);
    tree.topics = Loadable::Loaded(vec![topic("events")]);
    tree.subscriptions.clear();
    let start = |ui: &mut Desktop| {
        ui.app.run_action(AppAction::LoadSubscriptions {
            ns: FIRST,
            topic: "events".into(),
        });
        let Command::ListSubscriptions { req, .. } = ui.one_command() else {
            panic!("expected subscriptions request");
        };
        ui.idle();
        req
    };
    let finish = |ui: &mut Desktop, req, result| {
        ui.events
            .send(Event::Subscriptions {
                req,
                ns: FIRST,
                topic: "events".into(),
                result,
            })
            .unwrap();
        ui.idle();
    };
    let partial = "Visible loaded rows (partial coverage) — active 0, dead-letter 0, scheduled 0";
    let req = start(&mut ui);
    assert!(ui.node(Role::Label, partial).is_some());
    assert!(ui.node(Role::Label, "Complete count coverage").is_none());
    finish(&mut ui, req, Err(sift_backend::BackendError::new("Denied")));
    assert!(ui.node(Role::Label, partial).is_some());
    assert!(ui.node(Role::Label, "Complete count coverage").is_none());

    let req = start(&mut ui);
    finish(&mut ui, req, Ok(Vec::new()));
    assert!(ui.node(Role::Label, partial).is_none());
    assert!(ui.node(Role::Label, "Complete count coverage").is_some());
}

#[test]
fn dashboard_identifies_messaging_only_and_opens_the_known_target_without_a_probe() {
    let mut ui = desktop_for_dashboard();
    let scoped = scoped_queue(FIRST);
    ui.app.connections.truncate(1);
    let mut profile = NamespaceProfile::new_connection_string("East".into());
    profile.id = FIRST;
    ui.app.start_connect(
        profile,
        SecretString::from(
            "Endpoint=sb://fixture.invalid/;SharedAccessKeyName=fixture;SharedAccessKey=dGVzdA==;EntityPath=orders",
        ),
    );
    let Command::Connect { req, .. } = ui.one_command() else {
        panic!("expected scoped connection request");
    };
    ui.idle();
    assert!(
        ui.node(Role::Label, "East · Connecting — counts not loaded")
            .is_some()
    );
    assert!(ui.node(Role::Button, "Open orders").is_none());
    ui.app.run_action(AppAction::RefreshDashboard);
    ui.assert_no_commands();

    ui.events
        .send(Event::ConnectedEntity {
            req,
            ns: FIRST,
            host: "fixture.invalid".into(),
            entity: scoped.path.clone(),
            session_id: None,
            requires_session: false,
        })
        .expect("return the confirmed synthetic scope");
    ui.idle();
    ui.button("Dashboard");
    assert!(
        ui.node(Role::Label, "East · Messaging only — counts unavailable")
            .is_some()
    );
    assert!(ui.node(Role::Label, "0 loaded rows").is_none());
    assert!(
        ui.node(Role::Button, &format!("{} Refresh", icon(Icon::RefreshCw)))
            .is_none()
    );

    ui.app.run_action(AppAction::RefreshDashboard);
    ui.app.run_action(AppAction::LoadQueues(FIRST));
    ui.app.run_action(AppAction::LoadTopics(FIRST));
    ui.app.run_action(AppAction::LoadSubscriptions {
        ns: FIRST,
        topic: "events".into(),
    });
    ui.assert_no_commands();

    ui.button("Open orders");
    assert_eq!(ui.app.active_dock_tab(), Some(TabId::Entity(scoped)));
    ui.assert_no_commands();
}

fn seed_triage_messages() -> (Desktop, ScopedEntity) {
    let mut ui = Desktop::new();
    let mut profile = NamespaceProfile::new_connection_string("East".into());
    profile.id = FIRST;
    ui.app.config.upsert_profile(profile);

    ui.button("Messages");
    let scoped = scoped_queue(FIRST);
    let base = time::OffsetDateTime::UNIX_EPOCH + time::Duration::hours(24);
    let make_row = |seq: i64,
                    id: &str,
                    dlv: u32,
                    session: Option<&str>,
                    sched: Option<time::OffsetDateTime>,
                    props: Vec<(&str, &str)>,
                    body: &str| {
        let mut msg = locked_message(seq, id, Uuid::new_v4());
        msg.lock_token = None;
        msg.delivery_count = Some(dlv);
        msg.session_id = session.map(str::to_owned);
        msg.correlation_id = Some(format!("corr-{seq}"));
        msg.content_type = Some("application/json".into());
        msg.scheduled_enqueue_time = sched;
        msg.application_properties = props
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.into()))
            .collect();
        msg.body = sift_core::body::decode(body.as_bytes().to_vec());
        msg
    };
    ui.app.tab_state(&scoped).main.replace_rows(vec![
        make_row(
            101,
            "ord-101",
            2,
            Some("sess-b"),
            None,
            vec![("tenant", "globex")],
            r#"{"status":"ok"}"#,
        ),
        make_row(
            102,
            "ord-102",
            9,
            Some("sess-a"),
            Some(base + time::Duration::minutes(30)),
            vec![("tenant", "acme"), ("region", "us-west")],
            r#"{"error":"checkout_timeout"}"#,
        ),
        make_row(
            103,
            "ord-103",
            5,
            None,
            Some(base + time::Duration::minutes(5)),
            vec![("tenant", "acme")],
            r#"{"status":"pending"}"#,
        ),
    ]);
    ui.idle();
    (ui, scoped)
}

#[test]
fn message_table_sorting_opt_in_columns_prop_body_filter_and_triage_view_persistence() {
    let (mut ui, scoped) = seed_triage_messages();

    // Opt-in columns stay hidden by default.
    assert!(ui.node(Role::Label, "Session id").is_none());
    assert!(ui.node(Role::Label, "Scheduled (UTC)").is_none());

    // Opt in to Session id and Scheduled (UTC) via Columns menu.
    ui.click(Role::ComboBox, "Columns");
    ui.click(Role::CheckBox, "Session id");
    ui.click(Role::CheckBox, "Scheduled (UTC)");
    key(&mut ui, Key::Escape);
    assert!(ui.node(Role::Label, "Session id").is_some());
    assert!(ui.node(Role::Label, "Scheduled (UTC)").is_some());
    assert!(ui.node(Role::Label, "sess-a").is_some());

    // Click Dlv header -> Descending (9, 5, 2) -> click row & press ArrowDown navigates sorted order.
    ui.click(Role::Label, "Dlv");
    assert_eq!(
        ui.app.tab_state(&scoped).main.table.sort,
        Some(MessageSort {
            column: MessageColumn::Deliveries,
            direction: SortDirection::Descending,
        })
    );
    assert!(ui.node(Role::Label, "Dlv ↓").is_some());
    assert_eq!(
        ui.app.tab_state(&scoped).main.row_cache.visible_rows(),
        &[1, 2, 0]
    );
    ui.click(Role::Label, "ord-102");
    assert_eq!(ui.app.tab_state(&scoped).main.selected, Some(1));
    key(&mut ui, Key::ArrowDown);
    assert_eq!(
        ui.app.tab_state(&scoped).main.selected,
        Some(2),
        "ArrowDown must step to the next row in sorted order, not raw index order"
    );

    // Filter by custom property + body substring + Body toggle, then save a triage view.
    ui.button("+ Body");
    assert!(ui.app.tab_state(&scoped).main.table.search_body);
    ui.type_confirmation("Search messages", "prop:tenant=acme body:checkout_timeout");
    assert!(
        ui.node(Role::Label, "Showing 1 of 3 loaded messages")
            .is_some()
    );
    assert!(ui.node(Role::Label, "ord-102").is_some());
    assert!(ui.node(Role::Label, "ord-101").is_none());

    ui.button("Save view…");
    ui.type_confirmation("View name", "Acme timeouts");
    ui.button("Save new view");
    assert!(ui.node(Role::ComboBox, "Acme timeouts").is_some());

    // Clear search, reset sort and columns, save baseline view, then switch back to "Acme timeouts".
    ui.button("Clear search");
    ui.button("+ Body");
    ui.click(Role::Label, "Dlv ↓"); // toggles to Asc
    ui.click(Role::Label, "Dlv ↑"); // clears sort
    assert_eq!(ui.app.tab_state(&scoped).main.table.sort, None);
    ui.click(Role::ComboBox, "Columns");
    ui.button("Default columns");
    assert!(ui.node(Role::Label, "Session id").is_none());

    ui.button("Save view…");
    ui.type_confirmation("View name", "Default view");
    ui.button("Save new view");

    ui.click(Role::ComboBox, "Default view");
    ui.button("Acme timeouts");
    let table = &ui.app.tab_state(&scoped).main.table;
    assert_eq!(table.query, "prop:tenant=acme body:checkout_timeout");
    assert!(table.search_body);
    assert_eq!(
        table.sort,
        Some(MessageSort {
            column: MessageColumn::Deliveries,
            direction: SortDirection::Descending,
        })
    );
    assert!(table.is_column_visible(MessageColumn::SessionId));
    assert!(table.is_column_visible(MessageColumn::ScheduledEnqueueTime));
    assert!(ui.node(Role::Label, "Dlv ↓").is_some());
    assert!(
        ui.node(Role::Label, "Showing 1 of 3 loaded messages")
            .is_some()
    );
    ui.assert_no_commands();
}

#[test]
fn dashboard_dlq_click_preserves_popped_out_window_and_releases_active_session() {
    let mut ui = desktop_for_dashboard();
    let target = scoped_queue(FIRST);
    let lease_id = Uuid::new_v4();
    {
        let tab = ui.app.tab_state(&target);
        tab.page = EntityPage::Sessions;
        tab.sessions.snapshot = Some(sift_backend::SessionSnapshot {
            lease_id,
            session_id: "sess-1".into(),
            locked_until: time::OffsetDateTime::now_utc() + time::Duration::minutes(1),
            state: sift_backend::SessionState::Missing,
            messages: Vec::new(),
        });
    }
    ui.app.popped_out.push(target.clone());
    ui.idle();

    ui.button("Open Dead-letter for East · orders (42)");
    assert!(
        ui.app.popped_out.contains(&target),
        "fast DLQ navigation must keep a popped-out entity window detached"
    );
    assert_eq!(ui.app.open_entities[&target].page, EntityPage::DeadLetter);
    assert!(ui.app.open_entities[&target].sessions.snapshot.is_none());
    assert!(matches!(
        ui.one_command(),
        Command::ReleaseSession { ns, source, lease_id: released }
            if ns == FIRST && source.entity == target.path && source.sub_queue == sift_backend::MessageSubQueue::Main && released == lease_id
    ));
}
