use super::*;

const CONNECTION_STRING: &str =
    "Endpoint=sb://orders.example/;SharedAccessKeyName=fixture;SharedAccessKey=fixture";

fn startup_desktop(connection_string: &str) -> Desktop {
    let mut profile = NamespaceProfile::new_connection_string("Orders".into());
    profile.id = FIRST;
    profile.auto_connect = true;
    let mut config = AppConfig::default();
    config.upsert_profile(profile);
    let secrets = EphemeralStore::default();
    secrets
        .set(
            &SecretRef::new(FIRST, SecretKind::ConnectionString),
            &SecretString::from(connection_string),
        )
        .expect("fixture credential");
    Desktop::disconnected(config, Box::new(secrets), None)
}

fn connect_request(ui: &Desktop) -> RequestId {
    let Command::Connect { req, profile, .. } = ui.one_command() else {
        panic!("expected a Connect command");
    };
    assert_eq!(profile.id, FIRST);
    req
}

fn post_connection(
    ui: &mut Desktop,
    req: RequestId,
    result: Result<NamespaceInfo, sift_backend::BackendError>,
) {
    ui.events
        .send(Event::Connected {
            req,
            ns: FIRST,
            result,
        })
        .expect("fixture connection response");
    ui.idle();
}

#[test]
fn startup_uses_welcome_when_dashboard_is_unavailable() {
    let mut ui = startup_desktop(CONNECTION_STRING);
    ui.idle();
    assert!(ui.node(Role::Button, "New connection…").is_some());
    assert!(ui.node(Role::Button, "Open Orders").is_some());
    ui.assert_no_commands();

    ui.app.auto_connect_startup();
    let req = connect_request(&ui);
    ui.idle();
    assert_eq!(ui.app.active_dock_tab(), Some(TabId::Welcome));
    assert!(ui.node(Role::Button, "Dashboard").is_none());
    ui.assert_no_commands();

    post_connection(
        &mut ui,
        req,
        Err(sift_backend::BackendError::new("Namespace access denied")),
    );
    assert_eq!(ui.app.active_dock_tab(), Some(TabId::Welcome));
    assert!(ui.node(Role::Button, "New connection…").is_some());
    assert!(ui.node(Role::Button, "Open Orders").is_some());
    assert!(ui.node(Role::Button, "Dashboard").is_none());
    ui.assert_no_commands();
}

#[test]
fn startup_keeps_the_scoped_messaging_tab_without_loading_dashboard() {
    let credential = format!("{CONNECTION_STRING};EntityPath={QUEUE}");
    let mut ui = startup_desktop(&credential);
    ui.app.auto_connect_startup();
    let Command::Connect {
        req,
        profile,
        secret,
    } = ui.one_command()
    else {
        panic!("expected a scoped Connect command");
    };
    assert_eq!(profile.id, FIRST);
    let connection = sift_core::connection::NamespaceConnection::parse(secret.expose())
        .expect("saved SAS connection string");
    let entity = EntityPath::from(
        connection
            .data_scope(profile.sas_entity_is_topic)
            .expect("valid SAS entity scope")
            .expect("scoped SAS credential"),
    );
    let scoped = scoped_queue(FIRST);
    assert_eq!(entity, scoped.path);
    ui.events
        .send(Event::ConnectedEntity {
            req,
            ns: profile.id,
            host: connection.fully_qualified_namespace,
            entity,
            session_id: None,
            requires_session: false,
        })
        .expect("fixture scoped connection response");
    ui.idle();
    assert_eq!(
        ui.app.active_dock_tab(),
        Some(TabId::Entity(scoped.clone()))
    );
    assert!(ui.app.dock.find_tab(&TabId::Dashboard).is_none());
    ui.app.run_action(AppAction::OpenDashboard);
    ui.idle();
    assert!(ui.app.dock.find_tab(&TabId::Dashboard).is_none());
    assert_eq!(ui.app.active_dock_tab(), Some(TabId::Entity(scoped)));
    ui.assert_no_commands();
}

#[test]
fn first_usable_connection_renders_dashboard_without_fetching_or_stealing_focus_later() {
    let mut ui = startup_desktop(CONNECTION_STRING);
    ui.app.auto_connect_startup();
    let req = connect_request(&ui);
    let info = NamespaceInfo {
        name: "orders".into(),
        ..Default::default()
    };
    post_connection(&mut ui, req, Ok(info.clone()));
    assert_eq!(ui.app.active_dock_tab(), Some(TabId::Dashboard));
    assert!(ui.node(Role::Label, "Auto-refresh:").is_some());
    ui.assert_no_commands();

    ui.button("Welcome");
    let profile = ui.app.config.profile(FIRST).expect("saved profile").clone();
    ui.app
        .start_connect(profile, SecretString::from(CONNECTION_STRING));
    let req = connect_request(&ui);
    post_connection(&mut ui, req, Ok(info));
    ui.assert_no_commands();

    ui.app.run_action(AppAction::RefreshDashboard);
    ui.idle();
    let commands: Vec<_> = ui.commands.try_iter().collect();
    assert!(matches!(
        commands.as_slice(),
        [
            Command::ListQueues { ns: FIRST, .. },
            Command::ListTopics { ns: FIRST, .. },
        ]
    ));
    assert_eq!(ui.app.active_dock_tab(), Some(TabId::Welcome));
    assert!(ui.node(Role::Label, "Auto-refresh:").is_none());
}
