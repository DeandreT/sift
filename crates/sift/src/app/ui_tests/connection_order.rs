use super::*;

#[test]
fn deleted_live_root_keeps_its_slot_and_descending_ties_are_stable() {
    let mut config = AppConfig::default();
    for id in [FIRST, SECOND] {
        let mut profile = NamespaceProfile::new_connection_string(id.to_string());
        profile.id = id;
        config.upsert_profile(profile);
    }
    let mut ui = Desktop::with_options(config, Box::<EphemeralStore>::default(), None);
    ui.app.config.remove_profile(SECOND);
    ui.app.connections[1].name = "EAST".into();
    ui.app.save_connection_order(&[SECOND, FIRST]);
    assert_eq!(ui.app.config.connection_order, [FIRST]);
    ui.idle();
    for _ in 0..2 {
        ui.button("Sort");
        ui.button("Name Z–A");
        assert_eq!(ui.app.connections[0].profile_id, SECOND);
    }
    ui.assert_no_commands();
    let third = NamespaceProfile::new_connection_string("North".into());
    ui.app.config.upsert_profile(third.clone());
    ui.app.start_connect(third, SecretString::default());
    assert_eq!(ui.app.connections[0].profile_id, SECOND);
}

#[test]
fn loaded_filter_counts_distinguish_no_matches_empty_and_unloaded() {
    let mut ui = Desktop::new();
    let queue_header = |count| format!("{} Queues ({count})", icon(Icon::Inbox));
    ui.button(&format!("{} East", icon(Icon::Cable)));
    ui.button(&queue_header("1"));
    ui.app.filter.text = "missing".into();
    ui.app.filter.on_edit(0.0);
    let _ = ui.app.filter.tick(1.0);
    ui.idle();
    assert!(ui.node(Role::Button, &queue_header("0/1 loaded")).is_some());
    assert!(ui.node(Role::Label, "No matching queues").is_some());
    assert!(
        ui.node(
            Role::Button,
            &format!("{} Topics · not loaded", icon(Icon::Radio))
        )
        .is_some()
    );
    ui.app.connections[0].tree.queues = Loadable::Loaded(Vec::new());
    ui.idle();
    assert!(ui.node(Role::Label, "No queues").is_some());
    ui.app.filter.clear();
    ui.idle();
    assert!(ui.node(Role::Button, &queue_header("0")).is_some());
    ui.assert_no_commands();
}

#[test]
fn moving_a_filtered_root_persists_by_id_without_changing_the_active_tab() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("config.toml");
    let offline = Uuid::from_u128(3);
    let mut config = AppConfig::default();
    for (id, name) in [(FIRST, "East"), (offline, "North"), (SECOND, "West")] {
        let mut profile = NamespaceProfile::new_connection_string(name.into());
        profile.id = id;
        config.upsert_profile(profile);
    }
    config.connection_order = vec![FIRST, offline, SECOND];
    config.save_to(&path).unwrap();
    let mut ui = Desktop::with_options(
        config.clone(),
        Box::<EphemeralStore>::default(),
        Some(path.clone()),
    );
    ui.app.filter.text = "orders".into();
    ui.app.filter.on_edit(0.0);
    let _ = ui.app.filter.tick(1.0);
    ui.idle();
    let header = format!("{} East", icon(Icon::Cable));
    let bounds = ui.node(Role::Button, &header).unwrap().bounds().unwrap();
    #[allow(clippy::cast_possible_truncation)]
    let pos = egui::pos2(
        f64::midpoint(bounds.x0, bounds.x1) as f32,
        f64::midpoint(bounds.y0, bounds.y1) as f32,
    );
    ui.pointer(pos, PointerButton::Secondary, Modifiers::NONE);
    ui.button("Move down");
    assert_eq!(ui.app.connections[0].profile_id, SECOND);
    assert_eq!(
        ui.app.active_dock_tab(),
        Some(TabId::Entity(scoped_queue(FIRST)))
    );
    assert!(ui.app.filter.is_active());
    ui.assert_no_commands();

    let saved = AppConfig::load_from(&path).unwrap();
    assert_eq!(saved.profiles, config.profiles);
    assert_eq!(saved.connection_order, [SECOND, offline, FIRST]);
    let mut restarted =
        Desktop::disconnected(saved, Box::<EphemeralStore>::default(), Some(path.clone()));
    for profile in &config.profiles {
        restarted
            .app
            .start_connect(profile.clone(), SecretString::from("fixture"));
    }
    let ids = |app: &SiftApp| {
        app.connections
            .iter()
            .map(|c| c.profile_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&restarted.app), [SECOND, offline, FIRST]);
    ui.button("Sort");
    ui.button("Name A–Z");
    assert_eq!(ids(&ui.app), [FIRST, SECOND]);
    assert_eq!(
        AppConfig::load_from(&path).unwrap().connection_order,
        [FIRST, offline, SECOND]
    );
    ui.assert_no_commands();
}
