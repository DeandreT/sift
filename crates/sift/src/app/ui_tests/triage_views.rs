use super::*;

fn desktop_with_views() -> Desktop {
    let mut ui = Desktop::new();
    for (id, name) in [(FIRST, "East"), (SECOND, "West")] {
        let mut profile = NamespaceProfile::new_connection_string(name.into());
        profile.id = id;
        ui.app.config.upsert_profile(profile);
    }
    ui.button("Messages");
    let make_row = |seq, id: &str, subject: &str| {
        let mut row = locked_message(seq, id, Uuid::new_v4());
        row.lock_token = None;
        row.subject = Some(subject.into());
        row
    };
    ui.app.tab_state(&scoped_queue(FIRST)).main.rows = vec![
        make_row(101, "order-101", "Priority"),
        make_row(102, "order-102", "Standard"),
    ];
    ui.idle();
    ui
}

fn set_count(ui: &mut Desktop, old: u32, new: u32) {
    ui.click(Role::SpinButton, &format!("count: {old}"));
    ui.frame(vec![InputEvent::Text(new.to_string())]);
    key(ui, Key::Enter);
    assert!(
        ui.node(Role::SpinButton, &format!("count: {new}"))
            .is_some()
    );
}

pub(super) fn save_view(ui: &mut Desktop, name: &str) {
    ui.button("Save view…");
    ui.type_confirmation("View name", name);
    ui.button("Save new view");
    assert!(ui.node(Role::ComboBox, name).is_some());
}

pub(super) fn apply_view(ui: &mut Desktop, active: &str, name: &str) {
    ui.click(Role::ComboBox, active);
    ui.button(name);
    assert!(ui.node(Role::ComboBox, name).is_some());
    ui.assert_no_commands();
}

#[test]
fn switching_saved_triage_views_restores_columns_search_and_next_peek() {
    let mut ui = desktop_with_views();
    save_view(&mut ui, "All orders");
    ui.click(Role::ComboBox, "Columns");
    ui.click(Role::CheckBox, "Size");
    key(&mut ui, Key::Escape);
    ui.click(Role::ComboBox, "All columns");
    ui.button("Subject");
    ui.type_confirmation("Search messages", "Priority");
    set_count(&mut ui, 100, 37);
    save_view(&mut ui, "Priority orders");

    apply_view(&mut ui, "Priority orders", "All orders");
    assert!(ui.node(Role::Label, "Size").is_some());
    assert!(ui.node(Role::Label, "order-102").is_some());
    assert!(ui.node(Role::ComboBox, "All columns").is_some());
    assert!(ui.node(Role::SpinButton, "count: 100").is_some());

    apply_view(&mut ui, "All orders", "Priority orders");
    assert!(ui.node(Role::Label, "Size").is_none());
    assert!(ui.node(Role::Label, "order-101").is_some());
    assert!(ui.node(Role::Label, "order-102").is_none());
    assert!(ui.node(Role::ComboBox, "Subject").is_some());
    assert_eq!(
        ui.node(Role::TextInput, "Search messages")
            .and_then(Node::value),
        Some("Priority"),
    );
    assert!(ui.node(Role::Label, "Loaded messages").is_some());
    assert!(
        ui.node(Role::Label, "Showing 1 of 2 loaded messages")
            .is_some()
    );

    // Re-hiding columns in a different order still matches the saved view.
    ui.click(Role::ComboBox, "Columns");
    ui.click(Role::CheckBox, "Dlv");
    key(&mut ui, Key::Escape);
    save_view(&mut ui, "Compact priority");
    ui.click(Role::ComboBox, "Columns");
    ui.click(Role::CheckBox, "Size");
    ui.click(Role::CheckBox, "Size");
    key(&mut ui, Key::Escape);
    assert!(ui.node(Role::ComboBox, "Compact priority").is_some());
    assert!(
        ui.node(Role::ComboBox, "Compact priority (modified)")
            .is_none()
    );

    ui.button(&format!("{} Peek from front", icon(Icon::Search)));
    assert!(matches!(
        ui.one_command(),
        Command::PeekMessages { ns: FIRST, source, from_seq: None, count: 37, .. }
            if source == message_source(false)
    ));
}

#[test]
fn triage_view_can_be_updated_renamed_and_deleted_only_in_its_profile() {
    let mut ui = desktop_with_views();
    save_view(&mut ui, "All orders");
    save_view(&mut ui, "Alerts");
    ui.type_confirmation("Search messages", "none match");
    assert!(
        ui.node(Role::Label, "Showing 0 of 2 loaded messages")
            .is_some()
    );
    assert!(
        ui.node(
            Role::Label,
            "No matches — clear search to show all loaded messages."
        )
        .is_some()
    );
    assert!(ui.node(Role::ComboBox, "Alerts (modified)").is_some());
    ui.button("Manage view");
    ui.button("Update from current settings");
    assert!(ui.node(Role::ComboBox, "Alerts").is_some());
    ui.button("Manage view");
    ui.button("Rename…");
    ui.type_confirmation("View name", " all orders ");
    assert!(
        ui.node(Role::Button, "Rename view")
            .expect("rename")
            .is_disabled()
    );
    ui.type_confirmation("View name", "Unmatched");
    ui.button("Rename view");
    apply_view(&mut ui, "Unmatched", "All orders");
    apply_view(&mut ui, "All orders", "Unmatched");
    assert!(
        ui.node(Role::Label, "Showing 0 of 2 loaded messages")
            .is_some()
    );

    ui.app.open_entity_tab(&scoped_queue(SECOND));
    ui.idle();
    ui.button("Messages");
    ui.click(Role::ComboBox, "Custom view");
    assert!(
        ui.node(Role::Label, "No saved views for this profile")
            .is_some()
    );
    assert!(ui.node(Role::Button, "Unmatched").is_none());
    key(&mut ui, Key::Escape);
    save_view(&mut ui, "Unmatched");

    ui.app.open_entity_tab(&scoped_queue(FIRST));
    ui.idle();
    ui.button("Manage view");
    ui.button("Delete…");
    ui.button("Delete view");
    assert!(ui.node(Role::ComboBox, "Custom view").is_some());
    assert!(
        ui.node(Role::Label, "Showing 0 of 2 loaded messages")
            .is_some()
    );
    let first = ui.app.config.profile(FIRST).expect("east profile");
    assert_eq!(first.triage_views().len(), 1);
    assert_eq!(first.triage_views()[0].name, "All orders");
    let second = ui.app.config.profile(SECOND).expect("west profile");
    assert_eq!(second.triage_views()[0].name, "Unmatched");
    ui.assert_no_commands();
}

#[test]
fn dlq_reason_scope_survives_a_batch_without_the_column() {
    let mut ui = desktop_with_views();
    let scoped = scoped_queue(FIRST);
    let mut row = locked_message(103, "order-103", Uuid::new_v4());
    row.dead_letter_reason = Some("Warehouse — simulated timeout".into());
    ui.app.tab_state(&scoped).dead_letter.rows = vec![row];
    ui.button("Dead-letter (0)");
    ui.click(Role::ComboBox, "All columns");
    ui.button("DLQ reason");
    ui.type_confirmation("Search messages", "—");
    save_view(&mut ui, "Timeout details");
    assert!(
        ui.node(Role::Label, "Showing 1 of 1 loaded messages")
            .is_some()
    );

    ui.app.tab_state(&scoped).dead_letter.rows[0].dead_letter_reason = None;
    ui.idle();
    assert!(
        ui.node(Role::ComboBox, "DLQ reason (unavailable)")
            .is_some()
    );
    assert!(
        ui.node(Role::Label, "Showing 0 of 1 loaded messages")
            .is_some()
    );

    ui.app.tab_state(&scoped).dead_letter.rows[0].dead_letter_reason =
        Some("Warehouse — simulated timeout".into());
    ui.idle();
    assert!(ui.node(Role::ComboBox, "DLQ reason").is_some());
    assert!(
        ui.node(Role::Label, "Showing 1 of 1 loaded messages")
            .is_some()
    );
    ui.assert_no_commands();
}
