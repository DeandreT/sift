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
