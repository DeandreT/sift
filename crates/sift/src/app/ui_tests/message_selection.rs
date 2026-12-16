use super::*;
use sift_core::config::{MessageColumn, MessageSort, SortDirection};

fn grid() -> Desktop {
    let mut ui = Desktop::new();
    ui.button("Messages");
    let view = &mut ui.app.tab_state(&scoped_queue(FIRST)).main;
    view.replace_rows(
        (101..=105)
            .map(|n| {
                locked_message(
                    n,
                    &format!("order-{n}"),
                    Uuid::from_u128(n.try_into().unwrap()),
                )
            })
            .collect(),
    );
    ui.idle();
    ui
}

fn selected(ui: &Desktop, sequences: &[i64]) {
    let view = &ui.app.open_entities[&scoped_queue(FIRST)].main;
    assert_eq!(view.row_selection, sequences.iter().copied().collect());
}

fn shortcut(ui: &mut Desktop, modifiers: Modifiers, key: Key) {
    for pressed in [true, false] {
        ui.frame(vec![InputEvent::Key {
            key,
            physical_key: Some(key),
            modifiers,
            pressed,
            repeat: false,
        }]);
    }
    ui.idle();
}

#[test]
fn message_selection_anchor_tracks_visible_order_and_clear_is_table_scoped() {
    let mut ui = grid();
    ui.click(Role::Label, "order-102");
    ui.row_click("order-104", PointerButton::Primary, Modifiers::COMMAND);
    selected(&ui, &[102, 104]);
    ui.row_click("order-102", PointerButton::Primary, Modifiers::CTRL);
    selected(&ui, &[104]);
    ui.click(Role::Label, "order-103");
    ui.row_click("order-105", PointerButton::Primary, Modifiers::SHIFT);
    selected(&ui, &[103, 104, 105]);
    ui.row_click("order-101", PointerButton::Primary, Modifiers::SHIFT);
    selected(&ui, &[101, 102, 103]);
    let view = &mut ui.app.tab_state(&scoped_queue(FIRST)).main;
    view.table.sort = Some(MessageSort {
        column: MessageColumn::Sequence,
        direction: SortDirection::Descending,
    });
    ui.idle();
    ui.row_click("order-104", PointerButton::Primary, Modifiers::SHIFT);
    selected(&ui, &[103, 104]);
    shortcut(&mut ui, Modifiers::SHIFT, Key::ArrowUp);
    selected(&ui, &[103, 104, 105]);
    shortcut(&mut ui, Modifiers::SHIFT, Key::ArrowDown);
    selected(&ui, &[103, 104]);
    shortcut(&mut ui, Modifiers::COMMAND, Key::A);
    selected(&ui, &[101, 102, 103, 104, 105]);
    ui.type_confirmation("Search messages", "order-102");
    shortcut(&mut ui, Modifiers::COMMAND, Key::A);
    selected(&ui, &[101, 102, 103, 104, 105]);
    ui.row_click("order-102", PointerButton::Primary, Modifiers::SHIFT);
    selected(&ui, &[102]);
    key(&mut ui, Key::Escape);
    selected(&ui, &[]);
    ui.assert_no_commands();
}

#[test]
fn message_selection_menu_checks_only_eligible_rows_and_preserves_inspection() {
    let mut ui = grid();
    let scoped = scoped_queue(FIRST);
    ui.app.tab_state(&scoped).main.rows[2].locked_until = Some(time::OffsetDateTime::UNIX_EPOCH);
    ui.click(Role::CheckBox, "Check #105 for action");
    ui.click(Role::Label, "order-101");
    ui.row_click("order-103", PointerButton::Primary, Modifiers::CTRL);
    ui.row_click("order-101", PointerButton::Secondary, Modifiers::NONE);
    selected(&ui, &[101, 103]);
    assert!(ui.node(Role::Button, "Copy message ID").is_none());
    ui.button("Copy sequence numbers");
    assert!(
        matches!(&ui.output_commands[..], [egui::OutputCommand::CopyText(text)] if text == "101\n103")
    );
    shortcut(&mut ui, Modifiers::SHIFT, Key::F10);
    ui.button("Check 1 for action");
    let view = &ui.app.open_entities[&scoped].main;
    assert_eq!(view.selected_message().unwrap().sequence_number, 103);
    assert_eq!(
        view.checked_locks,
        [0, 4]
            .map(|i| view.rows[i].lock_token.clone().unwrap())
            .into_iter()
            .collect()
    );
    ui.row_click("order-104", PointerButton::Secondary, Modifiers::NONE);
    selected(&ui, &[104]);
    assert!(ui.node(Role::Button, "Copy message ID").is_some());
    key(&mut ui, Key::Escape);
    selected(&ui, &[104]);
    key(&mut ui, Key::ArrowUp);
    selected(&ui, &[103]);
    assert_eq!(ui.app.open_entities[&scoped].main.checked_locks.len(), 2);
    ui.assert_no_commands();
}

#[test]
fn message_selection_keyboard_menu_reaches_virtualized_row_on_first_press() {
    let mut ui = grid();
    ui.click(Role::Label, "order-101");
    let view = &mut ui.app.tab_state(&scoped_queue(FIRST)).main;
    view.append_rows(
        &mut (106..206)
            .map(|n| locked_message(n, "arrival", Uuid::new_v4()))
            .collect(),
    );
    view.table.sort = Some(MessageSort {
        column: MessageColumn::Sequence,
        direction: SortDirection::Descending,
    });
    ui.idle();
    assert!(ui.node(Role::CheckBox, "Check #101 for action").is_none());
    shortcut(&mut ui, Modifiers::SHIFT, Key::F10);
    ui.button("Copy sequence number");
    assert!(
        matches!(&ui.output_commands[..], [egui::OutputCommand::CopyText(text)] if text == "101")
    );
}

#[test]
fn correlation_menu_filters_only_loaded_rows_on_main_and_dlq() {
    for dlq in [false, true] {
        let mut ui = Desktop::new();
        let scoped = scoped_queue(FIRST);
        ui.button(if dlq { "Dead-letter (0)" } else { "Messages" });
        let tab = ui.app.tab_state(&scoped);
        let view = if dlq {
            &mut tab.dead_letter
        } else {
            &mut tab.main
        };
        let mut rows = Vec::new();
        for (seq, id) in [(1, "req-12"), (2, "req-123"), (3, "REQ-12"), (4, "req-12")] {
            let mut row = locked_message(seq, &format!("sample-{seq}"), Uuid::new_v4());
            row.correlation_id = Some(id.into());
            if dlq {
                row.dead_letter_reason = Some("Example".into());
            }
            rows.push(row);
        }
        view.replace_rows(rows);
        view.table.query = "body:sample".into();
        view.table.sort = Some(MessageSort {
            column: MessageColumn::Sequence,
            direction: SortDirection::Descending,
        });
        let settings = view.table.clone();
        ui.idle();
        ui.click(Role::CheckBox, "Check #2 for action");
        ui.row_click("sample-1", PointerButton::Secondary, Modifiers::NONE);
        ui.button("Copy correlation ID");
        assert!(
            matches!(&ui.output_commands[..], [egui::OutputCommand::CopyText(text)] if text == "req-12")
        );
        shortcut(&mut ui, Modifiers::SHIFT, Key::F10);
        ui.button("Filter by this correlation ID");
        ui.idle();
        let tab = &ui.app.open_entities[&scoped];
        let view = if dlq { &tab.dead_letter } else { &tab.main };
        assert_eq!(view.row_cache.visible_rows(), &[3, 0]);
        assert_eq!(view.table, settings);
        assert!(
            view.checked_locks
                .contains(view.rows[1].lock_token.as_ref().unwrap())
        );
        assert!(
            ui.node(Role::Label, "Showing 2 of 4 loaded messages")
                .is_some()
        );
        assert!(
            ui.node(Role::Label, "Body search: first 64 KiB per message")
                .is_some()
        );
        ui.button("Remove correlation filter");
        ui.idle();
        let tab = &ui.app.open_entities[&scoped];
        let view = if dlq { &tab.dead_letter } else { &tab.main };
        assert_eq!(view.row_cache.visible_rows(), &[3, 2, 1, 0]);
        assert_eq!(view.table, settings);
        assert_eq!(view.checked_locks.len(), 1);
        ui.assert_no_commands();
    }
}

#[test]
fn correlation_actions_require_a_single_row_with_a_nonblank_id() {
    let mut ui = grid();
    let view = &mut ui.app.tab_state(&scoped_queue(FIRST)).main;
    view.rows[1].correlation_id = Some("  ".into());
    view.rows[2].correlation_id = Some("req-12".into());
    for label in ["order-101", "order-102", "order-103"] {
        if label == "order-103" {
            ui.row_click(label, PointerButton::Primary, Modifiers::CTRL);
            selected(&ui, &[102, 103]);
            // The inspected message ID now appears in both the grid and inspector.
            shortcut(&mut ui, Modifiers::SHIFT, Key::F10);
        } else {
            ui.row_click(label, PointerButton::Secondary, Modifiers::NONE);
        }
        let copy = if label == "order-103" {
            "Copy sequence numbers"
        } else {
            "Copy sequence number"
        };
        assert!(ui.node(Role::Button, copy).is_some());
        assert!(ui.node(Role::Button, "Copy correlation ID").is_none());
        assert!(
            ui.node(Role::Button, "Filter by this correlation ID")
                .is_none()
        );
        key(&mut ui, Key::Escape);
    }
    ui.assert_no_commands();
}

#[test]
fn message_selection_refresh_cannot_retarget_an_open_menu() {
    let mut ui = grid();
    ui.row_click("order-102", PointerButton::Secondary, Modifiers::NONE);
    ui.app
        .tab_state(&scoped_queue(FIRST))
        .main
        .append_rows(&mut vec![locked_message(
            106,
            "arrival",
            Uuid::from_u128(106),
        )]);
    ui.idle();
    selected(&ui, &[102]);
    assert!(ui.node(Role::Button, "Export JSONL…").is_some());
    ui.app
        .tab_state(&scoped_queue(FIRST))
        .main
        .replace_rows(vec![locked_message(
            102,
            "replacement",
            Uuid::from_u128(999),
        )]);
    ui.idle();
    selected(&ui, &[]);
    assert!(ui.node(Role::Button, "Export JSONL…").is_none());
    ui.assert_no_commands();
}
