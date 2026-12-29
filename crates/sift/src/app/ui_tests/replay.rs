use super::*;
use sift_backend::{ReplayEntry, ReplayOutcome, ReplaySelection};

fn subscription_dlq(ui: &mut Desktop, production: bool) -> ScopedEntity {
    ui.app.connections[0].environment = production.then_some(ProfileEnvironment::Prod);
    let scoped = ScopedEntity::new(
        FIRST,
        EntityPath::Subscription {
            topic: "sales".into(),
            name: "orders-sub".into(),
        },
    );
    let tab = ui.app.tab_state(&scoped);
    tab.info = Loadable::Loaded(EntityInfo::Subscription(sift_mgmt::SubscriptionInfo {
        properties: sift_mgmt::SubscriptionProperties {
            topic: "sales".into(),
            name: "orders-sub".into(),
            ..Default::default()
        },
        runtime: sift_mgmt::EntityRuntimeInfo::default(),
    }));
    for (sequence, reason) in [
        (101, Some("Invalid schema")),
        (102, Some("Timeout")),
        (103, Some("Invalid schema")),
        (104, None),
        (105, Some("Expired")),
    ] {
        let mut message = locked_message(
            sequence,
            &format!("order-{sequence}"),
            Uuid::from_u128(u128::try_from(sequence).expect("positive")),
        );
        message.dead_letter_reason = reason.map(str::to_owned);
        if sequence == 105 {
            message.locked_until = Some(time::OffsetDateTime::UNIX_EPOCH);
        }
        tab.dead_letter.rows.push(message);
    }
    ui.app.open_entity_tab(&scoped);
    ui.idle();
    ui.button("Dead-letter (0)");
    scoped
}

#[test]
fn selective_dlq_replay_groups_reasons_without_changing_inspection_or_arrow_navigation() {
    let mut ui = Desktop::new();
    let scoped = subscription_dlq(&mut ui, false);
    ui.click(Role::Label, "order-101");
    ui.click(Role::CheckBox, "Check #103 for action");
    assert_eq!(ui.app.open_entities[&scoped].dead_letter.selected, Some(0));
    key(&mut ui, Key::ArrowDown);
    assert_eq!(ui.app.open_entities[&scoped].dead_letter.selected, Some(1));
    ui.click(Role::CheckBox, "Check #102 for action");
    assert!(ui.node(Role::Button, "Replay checked (2)…").is_some());
    ui.button("Check by reason");
    assert!(ui.node(Role::Button, "No reason recorded (1)").is_some());
    assert!(ui.node(Role::Button, "Expired (1)").is_none());
    ui.button("Invalid schema (2)");
    assert!(ui.node(Role::Button, "Replay checked (3)…").is_some());
    ui.button("Check all");
    assert!(ui.node(Role::Button, "Replay checked (4)…").is_some());
    ui.button("Clear checks");
    assert!(
        ui.node(Role::Button, "Replay checked (0)…")
            .expect("replay button")
            .is_disabled()
    );
    assert_eq!(ui.app.open_entities[&scoped].dead_letter.selected, Some(1));
    ui.assert_no_commands();

    ui.click(Role::CheckBox, "Check #102 for action");
    ui.button("Abandon");
    let Command::ActOnLocks {
        req,
        ns,
        source,
        selected,
        action,
    } = ui.one_command()
    else {
        panic!("expected abandon of the inspected row");
    };
    assert_eq!(action, LockAction::Settle(Disposition::Abandon));
    ui.events
        .send(Event::LocksFinished {
            req,
            ns,
            source,
            report: lock_report(action, selected, [LockOutcome::Settled]),
        })
        .expect("broker releases the lock");
    ui.idle();
    assert!(
        ui.app.open_entities[&scoped]
            .dead_letter
            .checked_locks
            .is_empty()
    );
    assert!(
        ui.node(Role::Button, "Replay checked (0)…")
            .expect("replay button")
            .is_disabled()
    );
    assert!(matches!(
        ui.one_command(),
        Command::GetEntity { ns: FIRST, .. }
    ));
}

#[test]
#[allow(clippy::too_many_lines)] // one real UI workflow with a mixed report from the broker fixture
fn production_subscription_preview_and_report_keep_the_confirmed_scope() {
    let mut ui = Desktop::new();
    let scoped = subscription_dlq(&mut ui, true);
    ui.app.config.ui.confirm_delete_typed_name = false;
    ui.button("Check all");
    ui.button("Replay checked (4)…");
    for label in [
        "Source: sales/orders-sub/$DeadLetterQueue",
        "Destination: sales (topic)",
        "Messages to replay: 4",
        "2 × Invalid schema",
        "1 × Timeout",
        "1 × No reason recorded",
        "Topic fan-out: replay republishes to the parent topic. Matching subscriptions may receive a copy, and a message may match none.",
    ] {
        assert!(
            ui.node(Role::Label, label).is_some(),
            "missing preview label: {label}"
        );
    }
    ui.button("Replay");
    ui.assert_no_commands();
    ui.type_confirmation("orders-sub", "sales");
    ui.button("Replay");
    ui.assert_no_commands();
    ui.type_confirmation("orders-sub", "orders-sub");
    ui.button("Cancel");
    ui.assert_no_commands();
    ui.button("Replay checked (4)…");
    ui.button("Replay");
    ui.assert_no_commands();
    ui.type_confirmation("orders-sub", "orders-sub");
    ui.button("Replay");
    let Command::ReplaySelected {
        op,
        ns,
        source,
        selected,
    } = ui.one_command()
    else {
        panic!("expected selective replay");
    };
    assert_eq!(ns, FIRST);
    assert_eq!(source.entity, scoped.path);
    assert!(source.is_dead_letter());
    assert_eq!(
        selected
            .iter()
            .map(|entry| entry.sequence_number)
            .collect::<Vec<_>>(),
        [101, 102, 103, 104]
    );
    assert!(ui.app.open_entities[&scoped].dead_letter.replay_pending);
    assert!(close_deferred(&mut ui));
    assert!(matches!(ui.one_command(), Command::CancelOp(cancelled) if cancelled == op));
    let outcomes = [
        ReplayOutcome::Completed {
            destination_id: "copy-101".into(),
        },
        ReplayOutcome::Published {
            destination_id: "copy-102".into(),
            completion_requested: false,
        },
        ReplayOutcome::Failed {
            reason: "Unsupported data section.".into(),
        },
        ReplayOutcome::Ambiguous {
            destination_id: Some("copy-104".into()),
            publication_confirmed: true,
            reason: "Settlement timed out.".into(),
        },
    ];
    let entries = selected
        .into_iter()
        .zip(outcomes)
        .map(|(selection, outcome)| ReplayEntry { selection, outcome })
        .collect();
    ui.events
        .send(Event::ReplayFinished {
            op,
            ns,
            result: Ok(ReplayReport {
                source,
                destination: EntityPath::Topic("sales".into()),
                entries,
                stopped: None,
            }),
        })
        .expect("synthetic replay event");
    ui.idle();
    assert!(
        matches!(ui.one_command(), Command::GetEntity { ns: FIRST, path, .. } if path == scoped.path)
    );
    assert!(ui.node(Role::Label, "Replay outcome report").is_some());
    assert!(
        ui.node(
            Role::Label,
            "Destination publish: 3 confirmed · 1 not sent · 0 unknown"
        )
        .is_some()
    );
    for (sequence, label) in [
        (
            "#101",
            "#101 · Completed — Original completed. Replay ID: copy-101",
        ),
        (
            "#102",
            "#102 · Published — Destination accepted the replay. The lock expired before completion was attempted. Replay ID: copy-102",
        ),
        (
            "#103",
            "#103 · Failed — No publish attempted. Unsupported data section.",
        ),
        (
            "#104",
            "#104 · Ambiguous — Destination accepted the replay; original completion unconfirmed. Settlement timed out. Replay ID: copy-104",
        ),
    ] {
        ui.button(sequence);
        assert!(
            ui.node(Role::Label, label).is_some(),
            "missing report label: {label}"
        );
    }
    assert!(close_deferred(&mut ui));
    ui.idle();
    ui.assert_no_commands();
    ui.button("Copy report");
    ui.button("Dismiss report");
    assert!(ui.app.replay_report.is_none());
    let diagnostics = ui.app.log.diagnostic_report();
    assert_eq!(
        diagnostics.matches("Replay confirmation missing").count(),
        1
    );
    assert!(!diagnostics.contains("Settlement timed out"));
    assert!(!diagnostics.contains("copy-104"));
    let view = &ui.app.open_entities[&scoped].dead_letter;
    assert!(!view.replay_pending);
    assert!(view.checked_locks.is_empty());
    assert_eq!(
        view.rows
            .iter()
            .map(|row| (row.sequence_number, row.lock_token.is_some()))
            .collect::<Vec<_>>(),
        [(102, false), (103, true), (104, false), (105, true)]
    );
    ui.assert_no_commands();
}

#[test]
fn backend_disconnect_clears_pending_replay_and_unblocks_close() {
    let mut ui = Desktop::new();
    let scoped = subscription_dlq(&mut ui, false);
    ui.button("Check all");
    ui.button("Replay checked (4)…");
    ui.button("Replay");
    assert!(matches!(ui.one_command(), Command::ReplaySelected { .. }));
    assert!(ui.app.open_entities[&scoped].dead_letter.replay_pending);
    assert!(close_deferred(&mut ui));
    assert!(matches!(ui.one_command(), Command::CancelOp(_)));

    // Drop the backend event sender so drain_events observes Disconnected.
    let (detached_tx, _detached_rx) = unbounded();
    ui.events = detached_tx;
    ui.idle();
    assert!(!ui.app.open_entities[&scoped].dead_letter.replay_pending);
    assert!(ui.app.pending_replay.is_none());
    assert!(!close_deferred(&mut ui));
}

fn repair_namespace(ui: &Desktop) -> String {
    format!(
        "{} ({})",
        ui.app.connections[1].name,
        ui.app.connections[1].info.as_ref().unwrap().name
    )
}

// Join the real saved review to independently loaded messages, never to a
// synthetic write handle on a hit. Use separate grids for Peek and PeekLock.
pub(super) fn inspect_and_preview_order(
    targets: &[sift_backend::investigation::Target],
    correlation: &sift_core::message::PropertyValue,
) {
    let order: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../cli/tests/support/order-flow.json"
    ))
    .unwrap();
    assert_eq!(
        serde_json::to_value(correlation).unwrap(),
        order["correlation"]
    );
    assert_eq!(targets[0].source, message_source(false));
    assert_eq!(targets[1].source, message_source(true));
    inspect_order_layer(&order);
    let mut ui = Desktop::new();
    // Both destination catalogs are already loaded. Choosing the route should
    // not need a topic discovery request or any other backend command.
    ui.app.connections[1].tree.topics = Loadable::Loaded(vec![dashboard_triage::topic("events")]);
    let scoped = scoped_queue(targets[1].profile);
    ui.button("Dead-letter (0)");
    let mut peeked = order_row(&order, "dlq", None);
    peeked.dead_letter_reason = Some("Rejected".into());
    ui.app.tab_state(&scoped).dead_letter.rows = vec![peeked];
    ui.idle();
    assert!(ui.node(Role::Button, "Replay checked to…").is_none());
    assert!(
        ui.node(Role::CheckBox, "Check #22 for action")
            .is_none_or(Node::is_disabled)
    );
    ui.assert_no_commands();
    // Only an independently held row can be checked for correction.
    let mut held = order_row(&order, "dlq", Some(Uuid::from_u128(222)));
    held.dead_letter_reason = Some("Rejected".into());
    ui.app.tab_state(&scoped).dead_letter.rows = vec![held];
    ui.idle();
    ui.click(Role::CheckBox, "Check #22 for action");
    ui.button("Replay checked to…");
    ui.click(Role::ComboBox, "Choose connected namespace");
    ui.button(&repair_namespace(&ui));
    ui.click(Role::ComboBox, "Choose a queue or topic");
    ui.button("orders (queue)");
    ui.button("Correct individual bodies");
    ui.click(Role::CheckBox, "Edit #22");
    ui.click(Role::MultilineTextInput, "Replacement UTF-8");
    let select = |pressed| InputEvent::Key {
        key: Key::A,
        physical_key: Some(Key::A),
        pressed,
        repeat: false,
        modifiers: Modifiers::COMMAND,
    };
    ui.frame(vec![
        select(true),
        select(false),
        InputEvent::Text(order["replacement"].as_str().unwrap().into()),
    ]);
    ui.idle();
    assert_eq!(
        ui.node(Role::MultilineTextInput, "Replacement UTF-8")
            .unwrap()
            .value(),
        Some("repaired")
    );
    ui.button("Correct individual bodies");
    ui.button("Review replay");
    ui.button("#22 · body changed · before / outgoing");
    assert!(ui.nodes.iter().any(|node| {
        node.value()
            .is_some_and(|text| text.contains("incorrect") && text.contains("repaired"))
    }));
    assert_eq!(
        ui.app.open_entities[&scoped].dead_letter.rows[0].body.bytes,
        b"incorrect"
    );
    assert!(ui.app.pending_replay.is_none());
    ui.assert_no_commands();
}

fn order_row(order: &serde_json::Value, source: &str, lock: Option<Uuid>) -> SiftMessage {
    let mut row = locked_message(
        order[source]["sequence"].as_i64().unwrap(),
        order["message"]["value"].as_str().unwrap(),
        lock.unwrap_or_default(),
    );
    if lock.is_none() {
        row.lock_token = None;
        row.locked_until = None;
    }
    row.correlation_id = Some("42".into());
    row.broker_ids = Some(Box::new(sift_core::message::BrokerIds {
        message: Some(serde_json::from_value(order["message"].clone()).unwrap()),
        correlation: Some(serde_json::from_value(order["correlation"].clone()).unwrap()),
        data_sections: 1,
    }));
    row.body = sift_core::body::decode(order[source]["body"].as_str().unwrap().as_bytes().to_vec());
    row
}

fn inspect_order_layer(order: &serde_json::Value) {
    let mut ui = Desktop::new();
    ui.button("Messages");
    let scoped = scoped_queue(FIRST);
    let grid = &mut ui.app.tab_state(&scoped).main;
    grid.rows = vec![order_row(order, "main", None)];
    grid.selected = Some(0);
    ui.idle();
    ui.button("View");
    ui.button("Trace selected message’s correlation…");
    let (trace, _, _) = ui.app.search.as_ref().unwrap().reviewed_settings();
    assert_eq!(
        serde_json::to_value(trace.id).unwrap(),
        order["correlation"]
    );
    ui.button("Close search");
    ui.button("Layers & nodes");
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while ui.node(Role::Button, "Decode Base64").is_none() {
        assert!(std::time::Instant::now() < until, "original layer");
        ui.idle();
    }
    ui.button("Decode Base64");
    while !ui.nodes.iter().any(|node| {
        control_text(node)
            .is_some_and(|text| text.starts_with("Base64 · ") && text.ends_with("9 B"))
    }) {
        assert!(std::time::Instant::now() < until, "decoded layer");
        ui.idle();
    }
    assert_eq!(
        ui.app.open_entities[&scoped].main.rows[0].body.bytes,
        order["main"]["body"].as_str().unwrap().as_bytes()
    );
    ui.assert_no_commands();
}

fn mixed_correction_editor() -> (Desktop, ScopedEntity) {
    let mut ui = Desktop::new();
    let scoped = subscription_dlq(&mut ui, true);
    ui.app.config.ui.confirm_delete_typed_name = false;
    ui.app.connections[0].generation = RequestId(22);
    ui.app.connections[1].generation = RequestId(42);
    ui.app.connections[1].environment = Some(ProfileEnvironment::Prod);
    ui.app.connections[1].tree.topics = Loadable::Loaded(vec![sift_mgmt::TopicInfo {
        properties: sift_mgmt::TopicProperties {
            name: "repair-events".into(),
            ..Default::default()
        },
        subscription_count: 2,
        size_in_bytes: 0,
        scheduled_message_count: 0,
        missing: sift_mgmt::model::MissingTopicFields::default(),
        created_at: None,
        updated_at: None,
        accessed_at: None,
    }]);
    let label = repair_namespace(&ui);
    let rows = &mut ui
        .app
        .open_entities
        .get_mut(&scoped)
        .unwrap()
        .dead_letter
        .rows;
    rows[0].body = sift_core::body::decode(Vec::new());
    rows[0].correlation_id = Some("42".into());
    rows[0].broker_ids = Some(Box::new(sift_core::message::BrokerIds {
        message: None,
        correlation: Some(sift_core::message::PropertyValue::Ulong(42)),
        data_sections: 1,
    }));
    rows[1].body = sift_core::body::decode(vec![0xff, 0]);
    rows[0]
        .application_properties
        .push(("attempt".into(), "1".into()));
    ui.click(Role::CheckBox, "Check #101 for action");
    ui.click(Role::CheckBox, "Check #102 for action");
    ui.button("Replay checked to…");
    assert!(
        ui.node(Role::Button, "Review replay")
            .unwrap()
            .is_disabled()
    );
    ui.click(Role::ComboBox, "Choose connected namespace");
    ui.button(&label);
    ui.click(Role::ComboBox, "Choose a queue or topic");
    ui.button("repair-events (topic)");
    ui.button("Correct individual bodies");
    ui.click(Role::CheckBox, "Edit #101");
    ui.click(Role::MultilineTextInput, "Replacement UTF-8");
    ui.frame(vec![InputEvent::Text("repaired".into())]);
    ui.idle();
    ui.button("Correct individual bodies");
    ui.button("Optional overrides");
    (ui, scoped)
}

#[test]
fn correction_review_shows_typed_id_change_and_blocks_an_expired_second_lock() {
    let (mut ui, scoped) = mixed_correction_editor();
    ui.click(Role::CheckBox, "Correlation ID");
    ui.type_confirmation("Correlation ID", "42");
    ui.button("Review replay");
    for (text, expected) in [
        ("Before: Unsigned long: \"42\"", 1),
        ("After: String: \"42\"", 2),
    ] {
        assert_eq!(
            ui.nodes
                .iter()
                .filter(|node| node.role() == Role::Label && node.value() == Some(text))
                .count(),
            expected,
            "{text}"
        );
    }
    ui.type_confirmation("repair-events", "repair-events");
    ui.type_confirmation("orders-sub", "orders-sub");
    ui.app
        .open_entities
        .get_mut(&scoped)
        .unwrap()
        .dead_letter
        .rows[1]
        .locked_until = Some(time::OffsetDateTime::UNIX_EPOCH);
    ui.button("Copy messages");
    ui.assert_no_commands();
    assert!(!ui.app.open_entities[&scoped].dead_letter.replay_pending);
}

fn reviewed_copy() -> (Desktop, ScopedEntity) {
    let (mut ui, scoped) = mixed_correction_editor();
    ui.button("Add property");
    ui.type_confirmation("key", "attempt");
    ui.click(Role::ComboBox, "String");
    ui.button("Int");
    ui.type_confirmation("value", "9");
    ui.button("Review replay");
    for text in [
        "Before: String: \"1\"",
        "Topic fan-out: matching subscriptions may receive a copy. If none match, the topic can accept the replay without delivering a copy. A replay cannot target one subscription.",
    ] {
        assert!(ui.node(Role::Label, text).is_some(), "missing {text}");
    }
    assert_eq!(
        ui.nodes
            .iter()
            .filter(|node| {
                node.role() == Role::Label && node.value() == Some("After: Int: \"9\"")
            })
            .count(),
        2
    );
    assert!(
        ui.node(Role::Button, "Copy messages")
            .unwrap()
            .is_disabled()
    );
    ui.type_confirmation("repair-events", "repair-events");
    assert!(
        ui.node(Role::Button, "Copy messages")
            .unwrap()
            .is_disabled()
    );
    ui.type_confirmation("orders-sub", "orders-sub");
    assert!(
        !ui.node(Role::Button, "Copy messages")
            .unwrap()
            .is_disabled()
    );
    ui.assert_no_commands();
    (ui, scoped)
}

#[test]
fn routed_replay_requires_both_production_confirmations_and_preserves_receipt_scope() {
    let (mut ui, scoped) = reviewed_copy();
    let label = repair_namespace(&ui);
    ui.button("Copy messages");
    let Command::ReplayRouted {
        op, source, plan, ..
    } = ui.one_command()
    else {
        panic!("expected routed replay")
    };
    assert_eq!(plan.mode, sift_backend::ReplayMode::Copy);
    assert_eq!(plan.source_connection.ns, FIRST);
    assert_eq!(plan.source_connection.generation, RequestId(22));
    assert_eq!(plan.target.connection.ns, SECOND);
    assert_eq!(plan.target.connection.generation, RequestId(42));
    assert_eq!(
        plan.target.entity,
        EntityPath::Topic("repair-events".into())
    );
    assert_eq!(
        plan.patch.application_properties,
        [("attempt".into(), sift_core::message::PropertyValue::Int(9))]
    );
    let sift_backend::ReplayScope::Selected(selected) = plan.scope else {
        panic!("expected exact locks")
    };
    assert_eq!(
        plan.patch.replacement(&selected[0], &[]),
        Ok(Some("repaired"))
    );
    assert_eq!(plan.patch.replacement(&selected[1], &[0xff, 0]), Ok(None));
    assert!(plan.patch.replacement(&selected[1], &[0]).is_err());
    assert!(
        plan.patch
            .validate_scope(&sift_backend::ReplayScope::All)
            .is_err()
    );
    let outcomes = [
        ReplayOutcome::Copied {
            destination_id: "actual-copy".into(),
        },
        ReplayOutcome::PublishUncertain {
            destination_id: "check-destination".into(),
            reason: "Publish timeout.".into(),
            original_lock_retained: true,
        },
    ];
    ui.events
        .send(Event::ReplayFinished {
            op,
            ns: FIRST,
            result: Ok(ReplayReport {
                source,
                destination: plan.target.entity,
                entries: selected
                    .into_iter()
                    .zip(outcomes)
                    .map(|(selection, outcome)| ReplayEntry { selection, outcome })
                    .collect(),
                stopped: None,
            }),
        })
        .unwrap();
    ui.idle();
    assert!(matches!(
        ui.one_command(),
        Command::GetEntity { ns: FIRST, .. }
    ));
    ui.button("#101");
    assert!(
        ui.node(
            Role::Label,
            "#101 · Copied — Original untouched. Replay ID: actual-copy"
        )
        .is_some()
    );
    assert!(
        ui.node(Role::Label, "Destination publish: Confirmed")
            .is_some()
    );
    ui.button("#102");
    assert!(
        ui.node(
            Role::Label,
            "#102 · Publish unconfirmed — Publish timeout. Replay ID: check-destination"
        )
        .is_some()
    );
    assert!(
        ui.node(
            Role::Label,
            &format!("Destination: {label} / repair-events (topic)")
        )
        .is_some()
    );
    let rows = &ui.app.open_entities[&scoped].dead_letter.rows;
    assert_eq!(rows.len(), 5);
    assert!(rows.iter().all(|row| row.lock_token.is_some()));
}

fn mixed_replay_receipt() -> Desktop {
    let mut ui = Desktop::new();
    let source = scoped_queue(FIRST);
    let destination = scoped_queue(SECOND);
    ui.app.set_entity_page(&source, EntityPage::DeadLetter);
    let generations = [RequestId(12), RequestId(34)];
    for (connection, generation) in ui.app.connections.iter_mut().zip(generations) {
        connection.generation = generation;
    }
    let op = ui.app.backend.next_op();
    ui.app.pending_replay = Some(PendingReplay {
        op,
        scoped: source.clone(),
        namespace: "North".into(),
        destination_namespace: Some("Recovery".into()),
        route: [
            sift_backend::RouteConnection {
                ns: FIRST,
                generation: generations[0],
            },
            sift_backend::RouteConnection {
                ns: SECOND,
                generation: generations[1],
            },
        ],
    });
    let outcomes = [
        ReplayOutcome::Published {
            destination_id: "accepted-701".into(),
            completion_requested: true,
        },
        ReplayOutcome::PublishUncertain {
            destination_id: "unconfirmed-702".into(),
            reason: "No publish acknowledgment.".into(),
            original_lock_retained: false,
        },
        ReplayOutcome::Failed {
            reason: "No publish attempted.".into(),
        },
    ];
    ui.events
        .send(Event::ReplayFinished {
            op,
            ns: FIRST,
            result: Ok(ReplayReport {
                source: MessageSource::dead_letter(source.path.clone()),
                destination: destination.path.clone(),
                entries: (701..)
                    .zip(outcomes)
                    .map(|(sequence_number, outcome)| ReplayEntry {
                        selection: ReplaySelection {
                            sequence_number,
                            lock_token: format!("fixture-{sequence_number}"),
                        },
                        outcome,
                    })
                    .collect(),
                stopped: None,
            }),
        })
        .unwrap();
    ui.idle();
    assert!(matches!(
        ui.one_command(),
        Command::GetEntity { ns: FIRST, .. }
    ));
    ui
}

#[test]
fn mixed_replay_receipt_reopens_and_checks_the_exact_destination_without_writes() {
    let mut ui = mixed_replay_receipt();
    let source = scoped_queue(FIRST);
    let destination = scoped_queue(SECOND);
    for label in [
        "Source completion: Submitted",
        "Destination publish: Unknown",
        "Destination publish: Not sent",
    ] {
        assert!(ui.node(Role::Label, label).is_some(), "missing {label}");
    }
    ui.button("#702");
    ui.button("View destination");
    ui.assert_no_commands();
    let target = &ui.app.open_entities[&destination];
    assert_eq!(target.page, EntityPage::Messages);
    assert_eq!(target.main.table.query, "unconfirmed-702");
    assert_eq!(ui.app.open_entities[&source].main.table.query, "");
    ui.button(&format!("{} Peek from front", icon(Icon::Search)));
    let Command::PeekMessages {
        req,
        ns,
        source: checked,
        from_seq,
        ..
    } = ui.one_command()
    else {
        panic!("the receipt check must use the read-only peek command");
    };
    assert_eq!(
        (ns, &checked.entity, from_seq),
        (SECOND, &destination.path, None)
    );
    ui.events
        .send(Event::Messages {
            completed_at: time::OffsetDateTime::UNIX_EPOCH,
            req,
            ns,
            source: checked,
            from_seq,
            received: false,
            result: Ok(Vec::new()),
        })
        .unwrap();
    ui.idle();

    ui.app.open_entity_tab(&source);
    ui.idle();
    ui.assert_no_commands();
    ui.button("Reopen replay report");
    assert!(
        ui.node(Role::Label, "Destination publish: Unknown")
            .is_some()
    );
    ui.button("#702");
    ui.button("View original");
    assert_eq!(
        ui.app.open_entities[&source].dead_letter.sequence_input,
        "702"
    );
    ui.assert_no_commands();
}

#[test]
fn replay_receipt_does_not_open_a_replaced_destination_connection() {
    let mut ui = mixed_replay_receipt();
    ui.app.connections[1].generation = RequestId(35);
    ui.button("#702");
    ui.button("View destination");
    assert_eq!(
        ui.app.active_dock_tab(),
        Some(TabId::Entity(scoped_queue(FIRST)))
    );
    let replacement = &ui.app.open_entities[&scoped_queue(SECOND)];
    assert_eq!(replacement.page, EntityPage::Overview);
    assert_eq!(replacement.main.table.query, "");
    assert!(ui.app.replay_report.is_some());
    assert!(
        ui.node(Role::Label, "Destination publish: Unknown")
            .is_some()
    );
    ui.assert_no_commands();
}

#[test]
fn replay_receipt_copies_only_the_requested_identifier() {
    let mut ui = mixed_replay_receipt();
    ui.button("#702");
    ui.button("Copy source sequence");
    assert!(
        matches!(ui.output_commands.pop(), Some(egui::OutputCommand::CopyText(text)) if text == "702")
    );
    ui.button("Copy destination ID");
    assert!(
        matches!(ui.output_commands.pop(), Some(egui::OutputCommand::CopyText(text)) if text == "unconfirmed-702")
    );
    ui.assert_no_commands();
}

#[test]
fn routed_move_receiver_loss_clears_other_locks_without_removing_rows() {
    let mut ui = Desktop::new();
    let scoped = subscription_dlq(&mut ui, false);
    let view = &mut ui.app.tab_state(&scoped).dead_letter;
    let row = &view.rows[0];
    let selection = ReplaySelection {
        sequence_number: row.sequence_number,
        lock_token: row.lock_token.clone().unwrap(),
    };
    view.checked_locks
        .insert(view.rows[1].lock_token.clone().unwrap());
    view.apply_replay_report(&ReplayReport {
        source: MessageSource::dead_letter(scoped.path),
        destination: EntityPath::Queue("repair".into()),
        entries: vec![ReplayEntry {
            selection,
            outcome: ReplayOutcome::PublishedNotCompleted {
                destination_id: "published-copy".into(),
                reason: "The source receiver was closed.".into(),
                source_receiver_lost: true,
            },
        }],
        stopped: None,
    });
    assert_eq!(view.rows.len(), 5);
    assert!(view.rows.iter().all(|row| row.lock_token.is_none()));
    assert!(view.checked_locks.is_empty());
}

fn close_deferred(ui: &mut Desktop) -> bool {
    let mut input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            Pos2::ZERO,
            egui::vec2(1280.0, 900.0),
        )),
        time: Some(ui.time + 0.1),
        ..Default::default()
    };
    let viewport = input
        .viewports
        .get_mut(&egui::ViewportId::ROOT)
        .expect("main viewport");
    viewport.minimized = Some(true);
    viewport.events.push(egui::ViewportEvent::Close);
    let output = ui.ctx.run_ui(input, |root| ui.app.run_logic(root.ctx()));
    ui.time += 0.1;
    output.viewport_output[&egui::ViewportId::ROOT]
        .commands
        .iter()
        .any(|command| matches!(command, egui::ViewportCommand::CancelClose))
}
