use super::*;
use sift_mgmt::EntityStatus;

#[test]
fn saving_an_emulator_profile_persists_the_cli_management_destination() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.toml");
    let mut ui = Desktop::with_options(
        AppConfig::default(),
        Box::<EphemeralStore>::default(),
        Some(path.clone()),
    );
    ui.button(&format!("{} Connect…", icon(Icon::Plug)));
    let dialog = ui.app.connect_dialog.as_mut().unwrap();
    dialog.name = "Emulator fixture".into();
    dialog.connection_string = "Endpoint=sb://127.0.0.1:5673;\
        SharedAccessKeyName=local;SharedAccessKey=fixture-secret;\
        UseDevelopmentEmulator=true;ManagementEndpoint=http://127.0.0.1:4577/servicebus/"
        .into();
    ui.idle();
    ui.button("Save");
    ui.assert_no_commands();

    let saved = AppConfig::load_from(&path).unwrap();
    assert_eq!(
        saved.profiles[0]
            .management_endpoint
            .as_ref()
            .unwrap()
            .as_str(),
        "http://127.0.0.1:4577/servicebus/"
    );
    assert!(
        !std::fs::read_to_string(path)
            .unwrap()
            .contains("fixture-secret")
    );
}

#[test]
fn open_connect_dialog_cannot_overwrite_a_revised_profile_or_credential() {
    const OLD: &str =
        "Endpoint=sb://orders.example/;SharedAccessKeyName=listen;SharedAccessKey=fixture-old";
    const FRESH: &str =
        "Endpoint=sb://orders.example/;SharedAccessKeyName=listen;SharedAccessKey=fixture-current";
    let reference = SecretRef::new(FIRST, SecretKind::ConnectionString);

    for credential_only in [false, true] {
        let mut ui = Desktop::new();
        let mut profile = NamespaceProfile::new_connection_string("East".into());
        profile.id = FIRST;
        profile.endpoint = Some("sb://orders.example/".parse().expect("fixture endpoint"));
        ui.app.config.upsert_profile(profile.clone());
        let mut dialog = ConnectDialog::from_profile(&profile);
        dialog.connection_string = OLD.into();
        ui.app.connect_dialog = Some(dialog);
        ui.idle();

        if credential_only {
            profile.mark_credential_changed();
        } else {
            profile.environment = Some(ProfileEnvironment::Prod);
        }
        ui.app.config.upsert_profile(profile.clone());
        ui.app
            .secrets
            .set(&reference, &SecretString::from(FRESH))
            .expect("fixture secret");
        ui.button(&format!("{} Connect", icon(Icon::Plug)));
        ui.assert_no_commands();
        assert_eq!(ui.app.config.profile(FIRST), Some(&profile));
        let dialog = ui.app.connect_dialog.as_ref().expect("refreshed editor");
        assert_eq!(dialog.profile_snapshot.as_ref(), Some(&profile));
        assert_eq!(dialog.environment, profile.environment);
        assert_eq!(
            dialog.error.as_deref(),
            Some(ConfigError::ProfileChanged.to_string().as_str())
        );
        assert_eq!(
            ui.app
                .secrets
                .get(&reference)
                .expect("read fixture secret")
                .expect("saved secret")
                .expose(),
            FRESH
        );
    }
}

fn production_desktop() -> Desktop {
    let mut ui = Desktop::new();
    ui.app.connections[0].environment = Some(ProfileEnvironment::Prod);
    ui.idle();
    ui
}

#[test]
fn profile_selector_and_badges_identify_the_target_in_both_themes() {
    let mut ui = production_desktop();
    ui.app.connections[1].environment = Some(ProfileEnvironment::Staging);
    let mut profile = NamespaceProfile::new_connection_string("East".into());
    profile.id = FIRST;
    profile.environment = Some(ProfileEnvironment::Prod);
    ui.app.config.upsert_profile(profile);

    ui.button(&format!("{} Connect…", icon(Icon::Plug)));
    ui.click(Role::ComboBox, "Prod");
    ui.button("Dev");
    assert!(ui.node(Role::ComboBox, "Dev").is_some());
    ui.button("Cancel");
    assert_eq!(
        ui.app.config.profiles[0].environment,
        Some(ProfileEnvironment::Prod)
    );

    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        ui.system_theme = Some(theme);
        ui.idle();
        for title in [
            format!("Prod {} East", icon(Icon::Cable)),
            format!("Staging {} West", icon(Icon::Cable)),
            "Prod orders · East".into(),
        ] {
            assert!(
                ui.nodes
                    .iter()
                    .any(|node| { control_text(node).is_some_and(|text| text.trim() == title) }),
                "missing badge in {title:?}"
            );
        }
        assert!(ui.node(Role::Label, " Prod ").is_some());
        ui.button(&format!("{} Send…", icon(Icon::Send)));
        assert!(ui.node(Role::Label, "Send to queue 'orders'").is_some());
        assert_eq!(
            ui.nodes
                .iter()
                .filter(|node| { node.role() == Role::Label && node.value() == Some(" Prod ") })
                .count(),
            2,
            "entity header and Send composer each show a badge"
        );
        ui.button("Cancel");
        ui.assert_no_commands();
    }
}

fn choose_receive_and_delete(ui: &mut Desktop) {
    ui.button("Receive and delete…");
    ui.button("Receive and delete (destructive)");
}

fn exercise_typed_gate(ui: &mut Desktop, target: &str, confirm: &str) {
    let expect_enabled = |ui: &Desktop, enabled| {
        let button = ui
            .node(Role::Button, confirm)
            .expect("mutation confirmation");
        assert_eq!(!button.is_disabled(), enabled);
    };
    ui.assert_no_commands();
    expect_enabled(ui, false);
    ui.button(confirm);
    ui.assert_no_commands();
    ui.type_confirmation(target, "wrong name");
    expect_enabled(ui, false);
    ui.button(confirm);
    ui.assert_no_commands();
    ui.type_confirmation(target, target);
    expect_enabled(ui, true);
}

#[test]
fn production_receive_and_delete_is_blocked_until_confirmed_and_cancel_clears_input() {
    let mut ui = production_desktop();
    ui.app.config.ui.confirm_delete_typed_name = false;
    ui.button("Messages");
    choose_receive_and_delete(&mut ui);
    assert!(ui.node(Role::Label, EAST_TARGET).is_some());
    assert!(
        ui.nodes
            .iter()
            .filter(|node| node.value() == Some(" Prod "))
            .count()
            >= 2
    );
    exercise_typed_gate(&mut ui, QUEUE, "Receive and delete");
    ui.button("Cancel");
    assert!(ui.app.confirm.is_none());
    assert!(!ui.app.open_entities[&scoped_queue(FIRST)].main.loading);
    ui.assert_no_commands();

    choose_receive_and_delete(&mut ui);
    exercise_typed_gate(&mut ui, QUEUE, "Receive and delete");
    ui.button("Receive and delete");
    assert!(matches!(
        ui.one_command(),
        Command::ReceiveMessages { ns: FIRST, source, mode: ReceiveMode::ReceiveAndDelete, count, .. }
            if source == message_source(false) && count == ui.app.config.ui.peek_batch
    ));
    assert!(ui.app.open_entities[&scoped_queue(FIRST)].main.loading);
}

#[test]
fn staging_receive_and_delete_does_not_open_a_confirmation() {
    let mut ui = Desktop::new();
    ui.app.connections[0].environment = Some(ProfileEnvironment::Staging);
    ui.button("Messages");
    choose_receive_and_delete(&mut ui);
    assert!(ui.app.confirm.is_none());
    assert!(matches!(
        ui.one_command(),
        Command::ReceiveMessages {
            ns: FIRST,
            mode: ReceiveMode::ReceiveAndDelete,
            ..
        }
    ));
}

#[test]
fn production_dlq_replay_confirms_the_source_and_dispatches_one_replay() {
    let mut ui = production_desktop();
    ui.button("Dead-letter (0)");
    ui.button(&format!("{} Resubmit all", icon(Icon::Undo2)));
    assert!(ui.app.bulk_targets.is_empty());
    exercise_typed_gate(&mut ui, QUEUE, "Resubmit all");
    ui.button("Resubmit all");
    assert!(matches!(
        ui.one_command(),
        Command::StartResubmit { ns: FIRST, source, target, .. }
            if source == message_source(true) && target == scoped_queue(FIRST).path
    ));
}

#[test]
fn production_overwrite_selects_the_file_before_review_and_cancel_sends_no_writes() {
    let mut ui = production_desktop();
    let path = PathBuf::from("synthetic-import.json");
    let CommandPort::Fixture(fixture) = &ui.app.backend else {
        panic!("test must use the fixture");
    };
    fixture.import_file.set(Some(path.clone()));

    choose_overwrite(&mut ui);
    let Command::ReviewNamespaceImport {
        ns: FIRST,
        policy: sift_mgmt::ImportPolicy::Overwrite,
        path: selected,
        ..
    } = ui.one_command()
    else {
        panic!("expected overwrite import");
    };
    assert_eq!(selected, path);
    assert!(
        ui.node(Role::Label, "File: synthetic-import.json")
            .is_some()
    );
    assert!(ui.node(Role::Label, "Reading the destination…").is_some());
    assert!(ui.node(Role::Label, "Confirm profile name").is_none());
    assert!(ui.app.pending_overwrite_imports.is_empty());
    ui.button("Cancel");
    assert!(ui.app.namespace_import.is_none());
    ui.assert_no_commands();
}

#[test]
fn namespace_import_changes_restart_review_and_ignore_stale_responses() {
    use sift_mgmt::ImportPolicy;

    let mut ui = production_desktop();
    let select = |ui: &Desktop, file: &str| {
        let CommandPort::Fixture(fixture) = &ui.app.backend else {
            panic!("fixture backend required");
        };
        fixture.import_file.set(Some(PathBuf::from(file)));
    };
    let request = |ui: &Desktop, target, mode, file: &str| {
        let Command::ReviewNamespaceImport {
            req,
            ns,
            policy,
            path,
            ..
        } = ui.one_command()
        else {
            panic!("expected a fresh review, not a write");
        };
        assert_eq!(ns, target);
        assert_eq!(policy, mode);
        assert_eq!(path, PathBuf::from(file));
        req
    };
    select(&ui, "original.json");
    choose_overwrite(&mut ui);
    let first = request(&ui, FIRST, ImportPolicy::Overwrite, "original.json");
    ui.button("Create missing only");
    let mode = request(&ui, FIRST, ImportPolicy::Skip, "original.json");
    select(&ui, "replacement.json");
    ui.button("Choose file…");
    let file = request(&ui, FIRST, ImportPolicy::Skip, "replacement.json");
    ui.click(Role::ComboBox, "East");
    ui.button("West");
    let target = request(&ui, SECOND, ImportPolicy::Skip, "replacement.json");
    for stale in [first, mode, file] {
        assert_ne!(stale, target);
        ui.app
            .namespace_import_reviewed(stale, Err(sift_backend::BackendError::new("stale result")));
    }
    ui.idle();
    assert!(ui.node(Role::Label, "Reading the destination…").is_some());
    ui.app.connections[1].generation = RequestId(700);
    ui.idle();
    assert!(
        ui.node(
            Role::Label,
            "The destination connection changed. Start a fresh review."
        )
        .is_some()
    );
    assert!(ui.app.pending_overwrite_imports.is_empty());
    ui.assert_no_commands();
}

#[test]
fn disconnect_keeps_production_write_reservations_until_their_matching_results() {
    let mut ui = production_desktop();
    let update = RequestId(100);
    let import = RequestId(200);
    ui.app.pending_entity_updates.insert(
        scoped_queue(FIRST),
        PendingEntityUpdate {
            req: update,
            connection_changed: false,
        },
    );
    ui.app.pending_overwrite_imports.insert(SECOND, import);
    for ns in [FIRST, SECOND] {
        ui.events
            .send(Event::Disconnected { ns })
            .expect("broker disconnects");
    }
    ui.idle();
    assert!(ui.app.production_write_pending(FIRST, None));
    assert!(ui.app.production_write_pending(SECOND, None));

    ui.events
        .send(Event::NamespaceTransfer {
            req: RequestId(201),
            ns: SECOND,
            result: Ok("Export finished".into()),
        })
        .expect("an unrelated export completes");
    ui.idle();
    assert!(ui.app.production_write_pending(SECOND, None));

    ui.events
        .send(Event::Mutated {
            req: update,
            ns: FIRST,
            op: MutationOp::Updated,
            path: scoped_queue(FIRST).path,
            result: Ok(Some(queue_details(EntityStatus::Disabled))),
        })
        .expect("the outstanding update completes");
    ui.events
        .send(Event::NamespaceTransfer {
            req: import,
            ns: SECOND,
            result: Ok("Import finished".into()),
        })
        .expect("the outstanding import completes");
    ui.idle();
    assert!(
        ui.app.open_entities.is_empty(),
        "old update cannot recreate a disconnected tab"
    );
    assert!(!ui.app.production_write_pending(FIRST, None));
    assert!(!ui.app.production_write_pending(SECOND, None));
    ui.assert_no_commands();
}

fn choose_overwrite(ui: &mut Desktop) {
    ui.button("File");
    ui.button("Import entities ⏵");
    ui.button("East ⏵");
    ui.button("Create and overwrite");
}

#[test]
fn production_status_changes_are_guarded_in_the_header_and_the_editor() {
    let mut ui = production_desktop();
    ui.click(Role::ComboBox, "Active");
    ui.button("Disabled");
    exercise_typed_gate(&mut ui, QUEUE, "Change status");
    ui.button("Change status");
    let req = expect_status_update(&ui, EntityStatus::Disabled);
    status_updated(&mut ui, req, EntityStatus::Disabled);

    ui.button("Edit…");
    let EntityDescription::Queue(properties) = &mut ui
        .app
        .edit_dialog
        .as_mut()
        .expect("queue editor")
        .description
    else {
        panic!("expected a queue draft");
    };
    properties.status = EntityStatus::SendDisabled;
    ui.idle();
    ui.button("Save");
    exercise_typed_gate(&mut ui, QUEUE, "Change status");
    ui.button("Cancel");
    assert!(ui.node(Role::ComboBox, "SendDisabled").is_some());
    ui.assert_no_commands();

    ui.button("Save");
    exercise_typed_gate(&mut ui, QUEUE, "Change status");
    ui.button("Change status");
    let req = ui
        .app
        .edit_dialog
        .as_ref()
        .and_then(|edit| edit.saving)
        .expect("edit pending");
    assert!(matches!(
        ui.one_command(),
        Command::UpdateEntity { req: sent, ns: FIRST, desc: EntityDescription::Queue(properties) }
            if sent == req && properties.name == QUEUE && properties.status == EntityStatus::SendDisabled
    ));
}

#[test]
fn production_editor_waits_for_pending_status_and_checks_stale_drafts_before_writing() {
    let mut ui = production_desktop();
    ui.click(Role::ComboBox, "Active");
    ui.button("Disabled");
    ui.type_name(QUEUE);
    ui.button("Change status");
    let req = expect_status_update(&ui, EntityStatus::Disabled);

    ui.click(Role::ComboBox, "Active");
    ui.button("SendDisabled");
    assert!(ui.app.confirm.is_none());
    choose_overwrite(&mut ui);
    assert!(ui.app.confirm.is_none());
    ui.assert_no_commands();

    // Open the editor before the status reply so that its draft still has
    // the old status. A full properties PUT would also write that status.
    ui.button("Edit…");
    ui.button("Save");
    assert!(
        ui.node(
            Role::Label,
            "Wait for the pending update to this Production entity before saving."
        )
        .is_some()
    );
    ui.assert_no_commands();

    status_updated(&mut ui, req, EntityStatus::Disabled);
    ui.button("Save");
    assert!(matches!(
        ui.one_command(),
        Command::UpdateEntityIfStatusUnchanged { ns: FIRST, desc: EntityDescription::Queue(properties), .. }
            if properties.name == QUEUE && properties.status == EntityStatus::Active
    ));
}

fn expect_status_update(ui: &Desktop, expected: EntityStatus) -> RequestId {
    let Command::UpdateEntity {
        req,
        ns: FIRST,
        desc: EntityDescription::Queue(properties),
    } = ui.one_command()
    else {
        panic!("expected a status update");
    };
    assert_eq!(properties.name, QUEUE);
    assert_eq!(properties.status, expected);
    req
}

fn status_updated(ui: &mut Desktop, req: RequestId, status: EntityStatus) {
    ui.events
        .send(Event::Mutated {
            req,
            ns: FIRST,
            op: MutationOp::Updated,
            path: scoped_queue(FIRST).path,
            result: Ok(Some(queue_details(status))),
        })
        .expect("broker replies to the status update");
    ui.idle();
    assert!(matches!(
        ui.one_command(),
        Command::ListQueues { ns: FIRST, .. }
    ));
}

fn queue_details(status: EntityStatus) -> EntityInfo {
    EntityInfo::Queue(QueueInfo {
        properties: QueueProperties {
            name: QUEUE.into(),
            status,
            ..Default::default()
        },
        runtime: sift_mgmt::EntityRuntimeInfo::default(),
    })
}
