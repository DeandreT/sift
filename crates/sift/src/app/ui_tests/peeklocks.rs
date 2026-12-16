use sift_core::config::{MessageColumn, MessageSort, SortDirection};
use time::{Duration, OffsetDateTime};

use super::triage_views::{apply_view, save_view};
use super::*;

fn load_locks(ui: &mut Desktop, rows: Vec<SiftMessage>) {
    ui.button("Messages");
    ui.button(&format!("{} Receive with lock", icon(Icon::Download)));
    let Command::ReceiveMessages {
        req, ns, source, ..
    } = ui.one_command()
    else {
        panic!("expected receive");
    };
    ui.events
        .send(Event::Messages {
            completed_at: OffsetDateTime::UNIX_EPOCH,
            req,
            ns,
            source,
            from_seq: None,
            received: true,
            result: Ok(rows),
        })
        .expect("return synthetic locks");
    ui.idle();
}

#[test]
fn settlement_buttons_stay_put_when_checks_override_and_restore_inspection() {
    for (label, disposition, checked) in [
        ("Complete", Disposition::Complete, true),
        ("Abandon", Disposition::Abandon, false),
    ] {
        let mut ui = Desktop::new();
        let rows = vec![
            locked_message(101, "inspected", Uuid::from_u128(101)),
            locked_message(102, "export only", Uuid::from_u128(102)),
            locked_message(103, "action one", Uuid::from_u128(103)),
            locked_message(104, "action two", Uuid::from_u128(104)),
        ];
        load_locks(&mut ui, rows.clone());
        ui.click(Role::Label, "101");
        let positions = |ui: &Desktop| {
            ["Renew lock", "Complete", "Abandon", "Defer", "Dead-letter…"]
                .map(|name| ui.node(Role::Button, name).unwrap().bounds().unwrap())
        };
        let initial = positions(&ui);
        ui.click(Role::Label, "102");
        ui.row_click("101", PointerButton::Primary, Modifiers::CTRL);
        assert_eq!(positions(&ui), initial);
        for sequence in [103, 104] {
            ui.click(Role::CheckBox, &format!("Check #{sequence} for action"));
            assert_eq!(positions(&ui), initial);
        }
        assert!(
            ui.node(Role::Label, "For action: 2 checked · 2 visible · 0 hidden")
                .is_some()
        );
        if !checked {
            for sequence in [104, 103] {
                ui.click(Role::CheckBox, &format!("Check #{sequence} for action"));
                assert_eq!(positions(&ui), initial);
            }
            assert!(
                ui.node(Role::Label, "For action: 0 checked · 0 visible · 0 hidden")
                    .is_some()
            );
        }
        assert!(ui.node(Role::Label, "Inspecting #101 · active").is_some());
        assert!(ui.node(Role::Label, "2 selected · 0 hidden").is_some());
        ui.assert_no_commands();
        ui.button(label);
        if checked {
            ui.assert_no_commands();
            // The modal and the toolbar both say Complete. Activate the named
            // confirmation, not the original toolbar button behind it.
            let mut buttons = ui.nodes.iter().filter(|node| {
                node.role() == Role::Button
                    && control_text(node) == Some(label)
                    && node.bounds() != Some(initial[1])
            });
            let bounds = buttons.next().expect("modal Complete").bounds().unwrap();
            assert!(buttons.next().is_none());
            #[allow(clippy::cast_possible_truncation)]
            ui.click_at(egui::pos2(
                f64::midpoint(bounds.x0, bounds.x1) as f32,
                f64::midpoint(bounds.y0, bounds.y1) as f32,
            ));
        }
        let Command::ActOnLocks {
            action, selected, ..
        } = ui.one_command()
        else {
            panic!("expected {label}");
        };
        assert_eq!(action, LockAction::Settle(disposition));
        let expected = if checked { &rows[2..] } else { &rows[..1] };
        assert_eq!(
            selected,
            expected.iter().map(held_delivery).collect::<Vec<_>>()
        );
    }
}

fn filtered_checked_deliveries() -> (Desktop, ScopedEntity, Vec<SiftMessage>) {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);
    let mut profile = NamespaceProfile::new_connection_string("East".into());
    profile.id = FIRST;
    ui.app.config.upsert_profile(profile);
    let rows = vec![
        locked_message(101, "hidden-a", Uuid::from_u128(101)),
        locked_message(102, "shown-b", Uuid::from_u128(102)),
        locked_message(103, "hidden-c", Uuid::from_u128(103)),
    ];
    load_locks(&mut ui, rows.clone());
    ui.app
        .open_entities
        .get_mut(&scoped)
        .unwrap()
        .main
        .table
        .sort = Some(MessageSort {
        column: MessageColumn::Sequence,
        direction: SortDirection::Descending,
    });
    ui.idle();
    save_view(&mut ui, "All orders");
    ui.type_confirmation("Search messages", "shown-b");
    save_view(&mut ui, "Shown orders");
    apply_view(&mut ui, "Shown orders", "All orders");
    for sequence in [101, 102, 103] {
        ui.click(Role::CheckBox, &format!("Check #{sequence} for action"));
    }
    ui.click(Role::Label, "101");
    ui.row_click("102", PointerButton::Primary, Modifiers::CTRL);
    apply_view(&mut ui, "All orders", "Shown orders");
    (ui, scoped, rows)
}

#[test]
fn hidden_checks_keep_the_view_and_review_exact_eligible_settlement_targets() {
    let (mut ui, scoped, rows) = filtered_checked_deliveries();
    let view = &ui.app.open_entities[&scoped].main;
    let settings = view.table.clone();
    let saved_view = view.active_triage_view;
    assert!(saved_view.is_some());
    let recomputes = view.row_cache.recompute_count();
    assert!(ui.node(Role::Label, "Inspecting #102 · active").is_some());
    assert!(
        ui.node(Role::Label, "For action: 3 checked · 1 visible · 2 hidden")
            .is_some()
    );
    assert!(ui.node(Role::Label, "2 selected · 1 hidden").is_some());
    ui.button("Review rows");
    assert!(
        ui.node(
            Role::Label,
            "#101 · hidden-a · Selected and checked for action · Hidden by filter"
        )
        .is_some()
    );
    key(&mut ui, Key::Escape);
    let view = &ui.app.open_entities[&scoped].main;
    assert_eq!(view.table, settings);
    assert_eq!(view.active_triage_view, saved_view);
    assert_eq!(view.selected_message().unwrap().sequence_number, 102);
    assert_eq!(view.checked_locks.len(), 3);
    assert_eq!(view.row_selection, [101, 102].into_iter().collect());
    assert_eq!(view.row_cache.recompute_count(), recomputes);
    ui.assert_no_commands();

    ui.app.open_entities.get_mut(&scoped).unwrap().main.rows[2].locked_until =
        Some(OffsetDateTime::now_utc() - Duration::seconds(1));
    ui.idle();
    ui.button("Complete");
    let PendingConfirm::SettleLocks {
        selected,
        review: Some(_),
        ..
    } = &ui
        .app
        .confirm
        .as_ref()
        .expect("hidden target review")
        .action
    else {
        panic!("expected exact checked delivery preview");
    };
    assert_eq!(
        selected,
        &[held_delivery(&rows[0]), held_delivery(&rows[1])]
    );
    assert!(
        ui.node(Role::Label, "#103 · Hidden by filter · Expired · excluded")
            .is_some()
    );
    ui.button("Cancel");
    ui.assert_no_commands();

    ui.button("Complete");
    ui.app.open_entities.get_mut(&scoped).unwrap().main.rows[0].locked_until =
        Some(OffsetDateTime::now_utc() - Duration::seconds(1));
    ui.idle();
    ui.button("Complete 2 held deliveries");
    ui.assert_no_commands();

    ui.button("Complete");
    ui.button("Complete 1 held delivery");
    let Command::ActOnLocks {
        ns,
        source,
        selected,
        action,
        ..
    } = ui.one_command()
    else {
        panic!("expected settlement of the one still-eligible checked delivery");
    };
    assert_eq!(ns, FIRST);
    assert_eq!(source, message_source(false));
    assert_eq!(selected, [held_delivery(&rows[1])]);
    assert_eq!(action, LockAction::Settle(Disposition::Complete));
}

#[test]
fn sorted_and_filtered_checks_renew_the_exact_deliveries_and_apply_partial_outcomes() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);
    let rows: Vec<_> = [("hidden-a", 101), ("shown-b", 102), ("hidden-c", 103)]
        .into_iter()
        .map(|(id, seq)| locked_message(seq, id, Uuid::from_u128(u128::try_from(seq).unwrap())))
        .collect();
    load_locks(&mut ui, rows.clone());
    let view = &mut ui.app.open_entities.get_mut(&scoped).unwrap().main;
    view.table.sort = Some(MessageSort {
        column: MessageColumn::Sequence,
        direction: SortDirection::Descending,
    });
    ui.idle();
    ui.click(Role::CheckBox, "Check #103 for action");
    ui.click(Role::CheckBox, "Check #101 for action");
    ui.click(Role::CheckBox, "Check #102 for action");
    ui.type_confirmation("Search messages", "shown-b");
    ui.click(Role::Label, "102");

    ui.button("Renew lock");
    let Command::ActOnLocks {
        req,
        ns,
        source,
        selected,
        action,
    } = ui.one_command()
    else {
        panic!("expected one batch renewal");
    };
    assert_eq!(action, LockAction::Renew);
    assert_eq!(ns, FIRST);
    assert_eq!(source, message_source(false));
    assert_eq!(selected, rows.iter().map(held_delivery).collect::<Vec<_>>());
    assert!(ui.node(Role::Button, "Renew lock").unwrap().is_disabled());
    assert!(ui.node(Role::Label, "Renew lock · 3 pending").is_some());
    ui.type_confirmation("Search messages", "hidden-c");
    ui.click(Role::Label, "103");
    for sequence in [101, 102, 103] {
        assert!(ui.node(Role::Label, &format!("#{sequence}")).is_some());
    }
    assert!(ui.node(Role::Button, "Renew lock").unwrap().is_disabled());
    ui.app.run_action(AppAction::ActOnLocks {
        ns,
        source: source.clone(),
        selected: selected.clone(),
        action: action.clone(),
    });
    ui.assert_no_commands();

    let deadline = OffsetDateTime::now_utc() + Duration::minutes(4);
    let expired = OffsetDateTime::now_utc() - Duration::seconds(1);
    ui.events
        .send(Event::LocksFinished {
            req,
            ns: SECOND,
            source: source.clone(),
            report: lock_report(
                action.clone(),
                selected.clone(),
                [LockOutcome::Uncertain("wrong namespace".into())],
            ),
        })
        .unwrap();
    ui.idle();
    assert!(ui.app.open_entities[&scoped].main.lock_operation_pending());
    ui.events
        .send(Event::LocksFinished {
            req,
            ns,
            source,
            report: lock_report(
                action,
                selected,
                [
                    LockOutcome::Renewed(deadline),
                    LockOutcome::Expired(expired),
                    LockOutcome::Uncertain("No renewal reply".into()),
                ],
            ),
        })
        .unwrap();
    ui.idle();

    let view = &ui.app.open_entities[&scoped].main;
    assert_eq!(view.rows[0].locked_until, Some(deadline));
    assert!(
        view.checked_locks
            .contains(rows[0].lock_token.as_deref().unwrap())
    );
    assert_eq!(view.selected_message().unwrap().sequence_number, 103);
    assert_eq!(view.rows[1].locked_until, Some(expired));
    assert!(view.rows[2].lock_token.is_none());
    assert_eq!(view.rows[2].body.bytes.as_slice(), b"hidden-c");
    assert!(ui.nodes.iter().any(|node| {
        control_text(node)
            .is_some_and(|text| text.contains("1 expired") && text.contains("1 unknown"))
    }));
    ui.assert_no_commands();
    assert_renewal_diagnostics(&mut ui, rows[2].lock_token.as_deref().unwrap());
}

fn assert_renewal_diagnostics(ui: &mut Desktop, token: &str) {
    ui.button("Review diagnostics");
    ui.button("Copy Diagnostics");
    let [egui::OutputCommand::CopyText(report)] = ui.output_commands.as_slice() else {
        panic!("expected one clipboard report");
    };
    assert_eq!(report.matches("Lock renewal failed").count(), 1);
    assert!(!report.contains("Settlement or cancellation failed"));
    assert!(!report.contains("No renewal reply"));
    assert!(!report.contains(token));
}

#[test]
fn reconnect_waits_for_lock_outcome_and_retires_the_old_receipt() {
    let mut ui = Desktop::new();
    load_locks(
        &mut ui,
        vec![locked_message(101, "selected", Uuid::from_u128(101))],
    );
    ui.click(Role::CheckBox, "Check #101 for action");
    ui.button("Renew lock");
    let Command::ActOnLocks {
        req,
        ns,
        source,
        selected,
        action,
    } = ui.one_command()
    else {
        panic!("expected renewal")
    };
    let mut profile = NamespaceProfile::new_connection_string("New endpoint".into());
    profile.id = ns;
    profile.endpoint = Some("sb://other.example/".parse().unwrap());
    ui.app
        .start_connect(profile.clone(), SecretString::default());
    ui.assert_no_commands();
    assert_eq!(ui.app.connection(ns).unwrap().name, "East");
    let result = || Event::LocksFinished {
        req,
        ns,
        source: source.clone(),
        report: lock_report(
            action.clone(),
            selected.clone(),
            [LockOutcome::ReceiverLost("offline".into())],
        ),
    };
    ui.app.apply_event(result(), 1.0);
    let key = scoped_queue(ns);
    assert!(ui.app.open_entities[&key].main.lock_report.is_some());
    ui.app.start_connect(profile, SecretString::default());
    assert!(matches!(ui.one_command(), Command::Connect { .. }));
    ui.app.apply_event(result(), 2.0);
    let view = &ui.app.open_entities[&key].main;
    assert!(view.lock_report.is_none() && !view.lock_operation_pending());
    ui.assert_no_commands();
}

#[test]
fn lost_peeklock_receiver_disables_remaining_deliveries_on_the_source() {
    let mut ui = Desktop::new();
    let rows = vec![
        locked_message(101, "selected", Uuid::from_u128(101)),
        locked_message(102, "held by the same receiver", Uuid::from_u128(102)),
    ];
    load_locks(&mut ui, rows);
    ui.click(Role::CheckBox, "Check #101 for action");
    ui.button("Renew lock");
    let Command::ActOnLocks {
        req,
        ns,
        source,
        selected,
        action,
    } = ui.one_command()
    else {
        panic!("expected one lock renewal");
    };
    ui.events
        .send(Event::LocksFinished {
            req,
            ns,
            source,
            report: lock_report(
                action,
                selected,
                [LockOutcome::ReceiverLost(
                    "internal detail must not appear".into(),
                )],
            ),
        })
        .unwrap();
    ui.idle();
    let view = &ui.app.open_entities[&scoped_queue(FIRST)].main;
    assert!(view.rows.iter().all(|row| row.lock_token.is_none()));
    assert!(view.checked_locks.is_empty());
    assert!(ui.node(Role::Button, "Renew lock").is_none());
    assert!(ui.nodes.iter().any(|node| {
        control_text(node).is_some_and(|text| text.contains("#101 · Unknown: owning receiver lost"))
    }));
    assert!(
        ui.nodes.iter().all(|node| {
            control_text(node).is_none_or(|text| !text.contains("internal detail"))
        })
    );
    ui.assert_no_commands();
}

#[test]
fn production_dead_letter_requires_custom_metadata_and_the_typed_source() {
    let mut ui = Desktop::new();
    ui.app.connections[0].environment = Some(ProfileEnvironment::Prod);
    let rows = vec![
        locked_message(101, "inspect me", Uuid::from_u128(101)),
        locked_message(102, "first checked", Uuid::from_u128(102)),
        locked_message(103, "second checked", Uuid::from_u128(103)),
    ];
    load_locks(&mut ui, rows.clone());
    ui.click(Role::Label, "102");
    ui.row_click("101", PointerButton::Primary, Modifiers::CTRL);
    ui.click(Role::CheckBox, "Check #103 for action");
    ui.click(Role::CheckBox, "Check #102 for action");
    ui.button("Dead-letter…");
    assert!(ui.node(Role::Button, "Dead-letter").unwrap().is_disabled());
    ui.type_name(QUEUE);
    ui.type_confirmation("e.g. Invalid invoice", "Invalid invoice");
    assert!(ui.node(Role::Button, "Dead-letter").unwrap().is_disabled());
    ui.click(Role::MultilineTextInput, "e.g. Missing currency");
    ui.frame(vec![InputEvent::Text("Missing currency".into())]);
    ui.idle();
    ui.assert_no_commands();
    ui.button("Dead-letter");

    let Command::ActOnLocks {
        req,
        ns,
        source,
        action,
        selected,
        ..
    } = ui.one_command()
    else {
        panic!("expected one settlement request");
    };
    assert_eq!(ns, FIRST);
    assert_eq!(source, message_source(false));
    assert_eq!(selected, [held_delivery(&rows[1]), held_delivery(&rows[2])]);
    assert_eq!(
        action,
        LockAction::Settle(Disposition::DeadLetter {
            reason: Some("Invalid invoice".into()),
            description: Some("Missing currency".into()),
        })
    );
    ui.events
        .send(Event::LocksFinished {
            req,
            ns,
            source,
            report: lock_report(
                action,
                selected,
                [LockOutcome::Settled, LockOutcome::Submitted],
            ),
        })
        .unwrap();
    ui.idle();
    let view = &ui.app.open_entities[&scoped_queue(FIRST)].main;
    assert_eq!(view.row_selection, [101].into_iter().collect());
    assert_eq!(view.selected_message().unwrap().sequence_number, 101);
    assert!(matches!(ui.one_command(), Command::GetEntity { .. }));
    assert!(ui.nodes.iter().any(|node| {
        control_text(node).is_some_and(|text| {
            text.contains("#103") && text.contains("Submitted; broker did not confirm")
        })
    }));
    ui.assert_no_commands();
    ui.button("Peek from sequence");
    assert!(matches!(
        ui.one_command(),
        Command::PeekMessages { ns: FIRST, source, from_seq: Some(103), .. }
            if source == message_source(false)
    ));
}

#[test]
fn retired_receiver_clears_lock_controls_but_preserves_rows_and_deferred_retrieval() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);
    load_locks(
        &mut ui,
        vec![locked_message(
            101,
            "inspect after failure",
            Uuid::from_u128(101),
        )],
    );
    ui.app.tab_state(&scoped).main.deferred_seqs.push(102);
    ui.idle();
    ui.click(Role::Label, "101");
    ui.click(Role::CheckBox, "Check #101 for action");
    let retrieve = format!("{} Retrieve deferred (1)", icon(Icon::ArchiveRestore));
    ui.button(&retrieve);
    let Command::ReceiveDeferred {
        req,
        ns,
        source,
        sequence_numbers,
    } = ui.one_command()
    else {
        panic!("expected a deferred retrieval");
    };
    assert_eq!(sequence_numbers, [102]);

    ui.events
        .send(Event::LocksInvalidated {
            req,
            ns,
            source: source.clone(),
        })
        .unwrap();
    ui.events
        .send(Event::Messages {
            completed_at: OffsetDateTime::UNIX_EPOCH,
            req,
            ns,
            source,
            from_seq: None,
            received: true,
            result: Err(sift_backend::BackendError::new(
                "The receiver lost the retrieval reply",
            )),
        })
        .unwrap();
    ui.idle();

    let view = &ui.app.open_entities[&scoped].main;
    let row = view
        .selected_message()
        .expect("the old delivery is still inspected");
    assert_eq!(row.body.bytes.as_slice(), b"inspect after failure");
    assert!(row.lock_token.is_none());
    assert!(view.checked_locks.is_empty());
    assert!(ui.node(Role::Button, "Complete").is_none());
    ui.button(&retrieve);
    assert!(matches!(ui.one_command(), Command::ReceiveDeferred {
        ns: FIRST, sequence_numbers, ..
    } if sequence_numbers == [102]));
}
