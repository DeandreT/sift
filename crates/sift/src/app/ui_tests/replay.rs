use super::*;
use sift_backend::{ReplayEntry, ReplayOutcome};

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
    ui.click(Role::CheckBox, "Select message #103 for replay");
    assert_eq!(ui.app.open_entities[&scoped].dead_letter.selected, Some(0));
    key(&mut ui, Key::ArrowDown);
    assert_eq!(ui.app.open_entities[&scoped].dead_letter.selected, Some(1));
    ui.click(Role::CheckBox, "Select message #102 for replay");
    assert!(ui.node(Role::Button, "Replay selected (2)…").is_some());
    ui.button("Select by reason");
    assert!(ui.node(Role::Button, "No reason recorded (1)").is_some());
    assert!(ui.node(Role::Button, "Expired (1)").is_none());
    ui.button("Invalid schema (2)");
    assert!(ui.node(Role::Button, "Replay selected (3)…").is_some());
    ui.button("Select all");
    assert!(ui.node(Role::Button, "Replay selected (4)…").is_some());
    ui.button("Clear selection");
    assert!(
        ui.node(Role::Button, "Replay selected (0)…")
            .expect("replay button")
            .is_disabled()
    );
    assert_eq!(ui.app.open_entities[&scoped].dead_letter.selected, Some(1));
    ui.assert_no_commands();

    ui.click(Role::CheckBox, "Select message #102 for replay");
    ui.button("Abandon");
    let Command::SettleMessage {
        req,
        ns,
        source,
        lock_token,
        disposition,
    } = ui.one_command()
    else {
        panic!("expected abandon of the inspected row");
    };
    assert_eq!(disposition, Disposition::Abandon);
    ui.events
        .send(Event::Settled {
            req,
            ns,
            source,
            lock_token,
            disposition,
            result: Ok(()),
        })
        .expect("broker releases the lock");
    ui.idle();
    assert!(
        ui.app.open_entities[&scoped]
            .dead_letter
            .replay_tokens
            .is_empty()
    );
    assert!(
        ui.node(Role::Button, "Replay selected (0)…")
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
    ui.button("Select all");
    ui.button("Replay selected (4)…");
    for label in [
        "Source: sales/orders-sub/$DeadLetterQueue",
        "Destination: sales (topic)",
        "Messages to replay: 4",
        "2 × Invalid schema",
        "1 × Timeout",
        "1 × No reason recorded",
        "Topic fan-out: replay republishes to the parent topic. Matching sibling subscriptions may also receive these messages.",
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
    ui.button("Replay selected (4)…");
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
    assert!(source.dead_letter);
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
            }),
        })
        .expect("synthetic replay event");
    ui.idle();
    assert!(
        matches!(ui.one_command(), Command::GetEntity { ns: FIRST, path, .. } if path == scoped.path)
    );
    for label in [
        "Replay outcome report",
        "1 completed · 1 published · 1 failed · 1 ambiguous",
        "#101 · Completed — Original completed. Replay ID: copy-101",
        "#102 · Published — Destination accepted the replay. The lock expired before completion was attempted. Replay ID: copy-102",
        "#103 · Failed — No publish attempted. Unsupported data section.",
        "#104 · Ambiguous — Destination accepted the replay; original completion unconfirmed. Settlement timed out. Replay ID: copy-104",
    ] {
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
    assert!(view.replay_tokens.is_empty());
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
    ui.button("Select all");
    ui.button("Replay selected (4)…");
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
