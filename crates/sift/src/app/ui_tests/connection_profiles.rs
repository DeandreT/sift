use sift_core::connection::{AzureCloud, DataScope};
use sift_core::secrets::SecretError;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use super::{settings::TempConfigDir, *};

const HOST: &str = "orders.servicebus.usgovcloudapi.net";
const DUMMY_SECRET: &str = "offline-principal-not-a-secret";

fn scoped_principal() -> NamespaceProfile {
    let mut profile = NamespaceProfile::new_connection_string("Orders Government".into());
    profile.auth = AuthMethod::ServicePrincipal {
        tenant_id: Uuid::from_u128(1),
        client_id: Uuid::from_u128(2),
    };
    profile.endpoint = Some(format!("sb://{HOST}/").parse().unwrap());
    profile.cloud = Some(AzureCloud::UsGovernment);
    profile.data_scope = Some(DataScope::Subscription {
        topic: "orders".into(),
        name: "billing".into(),
    });
    profile.environment = Some(ProfileEnvironment::Prod);
    profile
}

#[test]
fn service_principal_saves_reloads_and_opens_a_scoped_production_tab() {
    let temp = TempConfigDir::new();
    let mut initial = AppConfig::default();
    let profile = scoped_principal();
    initial.upsert_profile(profile.clone());
    initial.save_to(&temp.path).unwrap();
    let mut ui = Desktop::with_options(
        initial,
        Box::<EphemeralStore>::default(),
        Some(temp.path.clone()),
    );
    ui.button(&format!("{} Connect…", icon(Icon::Plug)));
    let dialog = ui.app.connect_dialog.as_mut().unwrap();
    dialog.client_secret = DUMMY_SECRET.into();
    dialog.auto_connect = true;
    ui.idle();
    ui.button("Save");
    ui.assert_no_commands();
    assert!(
        !std::fs::read_to_string(&temp.path)
            .unwrap()
            .contains(DUMMY_SECRET)
    );
    let saved = AppConfig::load_from(&temp.path).unwrap();
    let saved_profile = saved.profile(profile.id).unwrap();
    assert_eq!(saved_profile.cloud, profile.cloud);
    assert_eq!(saved_profile.data_scope, profile.data_scope);
    let reference = saved_profile.secret_ref().unwrap();
    assert_eq!(reference.kind, SecretKind::ClientSecret);
    assert_eq!(
        ui.app.secrets.get(&reference).unwrap().unwrap().expose(),
        DUMMY_SECRET
    );
    assert_eq!(
        ui.app.connect_dialog.as_ref().unwrap().client_secret.len(),
        0
    );

    // Re-open from real TOML and connect without typing the secret again.
    ui.app.config = saved.clone();
    ui.app.connect_dialog = Some(ConnectDialog::from_profile(saved_profile));
    ui.idle();
    ui.button(&format!("{} Connect", icon(Icon::Plug)));
    let Command::Connect {
        req,
        profile: requested,
        secret,
    } = ui.one_command()
    else {
        panic!("expected a connection attempt");
    };
    assert_eq!(requested, *saved_profile);
    assert_eq!(secret.expose(), DUMMY_SECRET);
    let ns = requested.id;
    let entity = EntityPath::from(requested.data_scope.unwrap());
    ui.events
        .send(Event::ConnectedEntity {
            req,
            ns,
            host: HOST.into(),
            entity: entity.clone(),
            session_id: None,
            requires_session: false,
        })
        .unwrap();
    ui.idle();
    let connection = ui.app.connection(ns).unwrap();
    assert!(!connection.can_manage());
    assert_eq!(connection.scope.as_ref(), Some(&entity));
    assert_eq!(connection.environment, Some(ProfileEnvironment::Prod));
    assert!(
        ui.node(
            Role::Label,
            "Namespace browsing, message counts, and entity management are unavailable."
        )
        .is_some()
    );
    ui.assert_no_commands();
    assert_scoped_peek_diagnostics(&mut ui, ns, &entity);
    ui.button("Dead-letter");
    assert!(
        ui.node(Role::Button, &format!("{} Resubmit all", icon(Icon::Undo2)))
            .is_none()
    );
    ui.button(&format!("{} Purge", icon(Icon::Trash2)));
    assert!(ui.app.confirm.is_some(), "Production guard remains active");
    ui.assert_no_commands();
}

fn assert_scoped_peek_diagnostics(ui: &mut Desktop, ns: NamespaceId, entity: &EntityPath) {
    ui.button(&format!("{} Peek from front", icon(Icon::Search)));
    let Command::PeekMessages {
        req,
        ns: actual,
        source,
        from_seq,
        ..
    } = ui.one_command()
    else {
        panic!("expected a scoped peek");
    };
    assert_eq!(actual, ns);
    assert_eq!(&source.entity, entity);
    ui.events
        .send(Event::Messages {
            completed_at: time::OffsetDateTime::UNIX_EPOCH,
            req,
            ns,
            source,
            from_seq,
            received: false,
            result: Err(sift_backend::BackendError {
                message: "Denied peek for sentinel_topic/sentinel_subscription".into(),
                management_failure: None,
                detail: Some("sentinel_body sentinel_property sentinel_session".into()),
            }),
        })
        .unwrap();
    ui.idle();
    ui.button("Review diagnostics");
    ui.button("Copy Diagnostics");
    let [egui::OutputCommand::CopyText(report)] = ui.output_commands.as_slice() else {
        panic!("expected one clipboard report");
    };
    assert!(report.contains("AMQP TCP / Microsoft Entra ID"));
    assert!(report.contains("Message read failed"));
    for private in [
        DUMMY_SECRET,
        HOST,
        "Orders Government",
        "sentinel",
        "billing",
    ] {
        assert!(!report.contains(private));
    }
}

struct UnavailableStore;

impl SecretStore for UnavailableStore {
    fn get(&self, _: &SecretRef) -> Result<Option<SecretString>, SecretError> {
        Err(SecretError::Store(
            "offline credential store unavailable".into(),
        ))
    }

    fn set(&self, _: &SecretRef, _: &SecretString) -> Result<(), SecretError> {
        Err(SecretError::Store(DUMMY_SECRET.into()))
    }

    fn delete(&self, _: &SecretRef) -> Result<(), SecretError> {
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "offline store"
    }
}

#[test]
fn wrong_cloud_or_unavailable_secret_store_cannot_publish_a_profile_or_connect() {
    let temp = TempConfigDir::new();
    let mut initial = AppConfig::default();
    let profile = scoped_principal();
    initial.upsert_profile(profile.clone());
    initial.save_to(&temp.path).unwrap();
    let before = std::fs::read(&temp.path).unwrap();
    let mut ui =
        Desktop::with_options(initial, Box::new(UnavailableStore), Some(temp.path.clone()));
    for (cloud, expected) in [
        (AzureCloud::China, "does not match"),
        (AzureCloud::UsGovernment, "secure store rejected"),
    ] {
        let mut dialog = ConnectDialog::from_profile(&profile);
        dialog.cloud = cloud;
        dialog.client_secret = DUMMY_SECRET.into();
        ui.app.connect_dialog = Some(dialog);
        ui.idle();
        ui.button(&format!("{} Connect", icon(Icon::Plug)));
        ui.assert_no_commands();
        let error = ui
            .app
            .connect_dialog
            .as_ref()
            .unwrap()
            .error
            .as_ref()
            .unwrap();
        assert!(error.contains(expected), "{error}");
        assert!(!error.contains(DUMMY_SECRET));
        assert_eq!(std::fs::read(&temp.path).unwrap(), before);
    }
}

#[test]
fn session_only_secret_does_not_replace_a_saved_principal_reference() {
    let temp = TempConfigDir::new();
    let mut profile = scoped_principal();
    profile.mark_credential_changed();
    let durable = profile.secret_ref().unwrap();
    let mut initial = AppConfig::default();
    initial.upsert_profile(profile.clone());
    initial.save_to(&temp.path).unwrap();
    let fallback = EphemeralStore::with_fallback("Secret Service", "synthetic outage");
    let mut ui = Desktop::with_options(initial, Box::new(fallback), Some(temp.path.clone()));
    let mut dialog = ConnectDialog::from_profile(&profile);
    dialog.client_secret = DUMMY_SECRET.into();
    ui.app.connect_dialog = Some(dialog);
    ui.idle();
    ui.button("Save");
    let reloaded = AppConfig::load_from(&temp.path).unwrap();
    assert_eq!(
        reloaded.profile(profile.id).unwrap().secret_ref(),
        Some(durable)
    );
    assert_eq!(
        ui.app.secrets.get(&durable).unwrap().unwrap().expose(),
        DUMMY_SECRET
    );
    assert!(
        !std::fs::read_to_string(&temp.path)
            .unwrap()
            .contains(DUMMY_SECRET)
    );
    ui.assert_no_commands();
}

struct CountingStore {
    reads: Arc<AtomicUsize>,
    inner: EphemeralStore,
    persistent: bool,
}

impl SecretStore for CountingStore {
    fn get(&self, key: &SecretRef) -> Result<Option<SecretString>, SecretError> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.get(key)
    }

    fn set(&self, key: &SecretRef, value: &SecretString) -> Result<(), SecretError> {
        self.inner.set(key, value)
    }

    fn delete(&self, key: &SecretRef) -> Result<(), SecretError> {
        self.inner.delete(key)
    }

    fn backend_name(&self) -> &'static str {
        "offline fixture"
    }

    fn status(&self) -> sift_core::secrets::SecretStoreStatus {
        if self.persistent {
            sift_core::secrets::SecretStoreStatus::Persistent {
                backend: self.backend_name(),
            }
        } else {
            self.inner.status()
        }
    }
}

#[test]
fn welcome_and_connect_report_observed_credentials_and_confirmed_scope() {
    for (persistent, stored_label, missing_label) in [
        (true, "Saved credential", "Credential missing"),
        (
            false,
            "Session-only credential",
            "No session credential · OS credential store unavailable",
        ),
    ] {
        let mut profile = scoped_principal();
        profile.mark_credential_changed();
        let mut config = AppConfig::default();
        config.upsert_profile(profile.clone());
        let reads = Arc::new(AtomicUsize::new(0));
        let store = CountingStore {
            reads: Arc::clone(&reads),
            inner: EphemeralStore::with_fallback("Secret Service", "synthetic outage"),
            persistent,
        };
        let mut ui = Desktop::with_options(config, Box::new(store), None);
        ui.app.connections.clear();
        ui.app.dock = DockState::new(vec![TabId::Welcome]);
        ui.idle();
        let open = format!("Open {}", profile.name);
        let has_label = |ui: &Desktop, label: &str| {
            ui.nodes
                .iter()
                .any(|node| node.role() == Role::Label && control_text(node) == Some(label))
        };
        assert!(has_label(&ui, "Credential not checked"));
        ui.button(&open);
        assert!(has_label(&ui, "Credential not checked"));
        assert!(has_label(&ui, "Not connected"));
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        ui.assert_no_commands();

        ui.button("Save");
        assert!(has_label(&ui, missing_label));
        assert_eq!(reads.load(Ordering::Relaxed), 1);
        ui.assert_no_commands();

        ui.app.connect_dialog.as_mut().unwrap().client_secret = DUMMY_SECRET.into();
        ui.idle();
        assert!(
            ui.nodes
                .iter()
                .any(|node| node.role() == Role::PasswordInput)
        );
        assert!(ui.nodes.iter().all(|node| {
            ![node.label(), node.value()]
                .into_iter()
                .flatten()
                .any(|text| text.contains(DUMMY_SECRET))
        }));
        ui.button("Save");
        assert!(has_label(&ui, stored_label));
        // The credential journal snapshots the old value for rollback on write.
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        ui.assert_no_commands();
        ui.button(&format!("{} Connect", icon(Icon::Plug)));
        let Command::Connect { req, .. } = ui.one_command() else {
            panic!("Connect must not dispatch browser sign-in");
        };
        let entity = EntityPath::from(profile.data_scope.unwrap());
        ui.events
            .send(Event::ConnectedEntity {
                req,
                ns: profile.id,
                host: HOST.into(),
                entity: entity.clone(),
                session_id: None,
                requires_session: false,
            })
            .unwrap();
        ui.idle();
        ui.button(&format!("{} Connect…", icon(Icon::Plug)));
        let connected = format!("Connected · Messaging only · {}: {entity}", entity.kind());
        assert!(has_label(&ui, &connected));
        let live = format!("Connected namespace: {HOST} · Prod");
        assert!(has_label(&ui, &live));
        ui.app.connect_dialog.as_mut().unwrap().environment = Some(ProfileEnvironment::Staging);
        ui.idle();
        assert_eq!(reads.load(Ordering::Relaxed), 3);
        ui.button("Save");
        assert_eq!(
            ui.app.config.profile(profile.id).unwrap().environment,
            Some(ProfileEnvironment::Staging)
        );
        assert!(has_label(&ui, &live));
        assert_eq!(reads.load(Ordering::Relaxed), 4);
        ui.assert_no_commands();
    }
}

#[test]
fn welcome_shows_saved_targets_without_reading_credentials_or_starting_sign_in() {
    let mut config = AppConfig::default();
    let mut parcel = NamespaceProfile::new_connection_string("Parcel".into());
    parcel.endpoint = Some("sb://parcel.servicebus.windows.net/".parse().unwrap());
    parcel.sas_credential_scope = Some(DataScope::Queue {
        name: "intake".into(),
    });
    config.upsert_profile(parcel);
    let mut orders = scoped_principal();
    orders.auth = AuthMethod::AzureAd { tenant_id: None };
    config.upsert_profile(orders);
    config.upsert_profile(NamespaceProfile::new_connection_string("Legacy".into()));
    let reads = Arc::new(AtomicUsize::new(0));
    let store = CountingStore {
        reads: Arc::clone(&reads),
        inner: EphemeralStore::default(),
        persistent: true,
    };
    let mut ui = Desktop::with_options(config, Box::new(store), None);
    ui.app.connections.clear();
    ui.app.dock = DockState::new(vec![TabId::Welcome]);
    ui.idle();
    for target in [
        "queue: intake · parcel.servicebus.windows.net",
        "subscription: orders/billing · orders.servicebus.usgovcloudapi.net",
        "Unknown until the connection string is checked · Namespace unknown",
    ] {
        assert!(
            ui.node(
                Role::Label,
                &format!("Requested access (saved profile): {target}")
            )
            .is_some(),
            "{target}"
        );
    }
    ui.button("Open Parcel");
    assert!(
        ui.node(
            Role::Label,
            "Requested access: queue: intake · parcel.servicebus.windows.net"
        )
        .is_some()
    );
    ui.button("Cancel");
    ui.button("Open Orders Government");
    assert!(ui.node(Role::Button, "Sign in and connect").is_some());
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    ui.assert_no_commands();
}

#[test]
fn saving_scoped_sas_keeps_the_requested_target_visible_without_connecting() {
    let mut ui = Desktop::new();
    ui.app.connections.clear();
    ui.app.dock = DockState::new(vec![TabId::Welcome]);
    ui.idle();
    ui.button("New connection…");
    ui.app.connect_dialog.as_mut().unwrap().connection_string =
        "Endpoint=sb://parcel.servicebus.windows.net/;SharedAccessKeyName=fixture;SharedAccessKey=Zml4dHVyZQ==;EntityPath=parcel-intake".into();
    ui.idle();
    let label = "Requested access: queue: parcel-intake · parcel.servicebus.windows.net";
    assert!(ui.node(Role::Label, label).is_some());
    ui.button("Save");
    assert_eq!(
        ui.app.connect_dialog.as_ref().unwrap().connection_string,
        ""
    );
    assert!(ui.node(Role::Label, label).is_some());
    ui.assert_no_commands();

    ui.app.connect_dialog.as_mut().unwrap().connection_string =
        "Endpoint=sb://parcel.servicebus.windows.net/;SharedAccessKeyName=fixture;SharedAccessKey=Zml4dHVyZQ==".into();
    ui.idle();
    ui.button("Save");
    for prefix in ["Requested access", "Requested access (saved profile)"] {
        let namespace = format!("{prefix}: Namespace browsing · parcel.servicebus.windows.net");
        assert!(ui.node(Role::Label, &namespace).is_some());
    }
    ui.assert_no_commands();
}

#[test]
fn narrow_duplicate_profiles_keep_live_and_saved_identities_distinct() {
    let mut config = AppConfig::default();
    for (id, host) in [(FIRST, "east.example"), (SECOND, "west.example")] {
        let mut profile = NamespaceProfile::new_connection_string("Shared".into());
        profile.id = id;
        profile.endpoint = Some(format!("sb://{host}/").parse().unwrap());
        config.upsert_profile(profile);
    }
    let mut ui = Desktop::with_options(config, Box::new(UnavailableStore), None);
    ui.screen_size = egui::vec2(800.0, 600.0);
    for conn in &mut ui.app.connections {
        conn.name = "Shared".into();
    }
    ui.idle();
    for service in ["orders-east", "orders-west"] {
        assert!(
            ui.node(
                Role::Button,
                &format!("{} Shared ({service})", icon(Icon::Cable))
            )
            .is_some()
        );
    }
    ui.app.connections[1].info.as_mut().unwrap().name = "orders-east".into();
    ui.app.tab_state(&scoped_queue(FIRST)).page = EntityPage::Messages;
    ui.idle();
    assert!(
        ui.node(
            Role::Label,
            &format!("Unset · Main · Shared › orders-east [{FIRST}] › orders")
        )
        .is_some()
    );
    ui.app.connect_dialog = Some(ConnectDialog::default());
    ui.idle();
    ui.click(Role::ComboBox, "New profile…");
    ui.button("Shared (west.example)");
    assert_eq!(
        ui.app.connect_dialog.as_ref().unwrap().selected,
        Some(SECOND)
    );
    ui.assert_no_commands();
}

#[test]
fn saved_profiles_picker_reaches_tenth_profile_without_scrolling() {
    let mut config = AppConfig::default();
    for index in 1..=30 {
        config.upsert_profile(NamespaceProfile::new_connection_string(format!(
            "Namespace {index:02}"
        )));
    }
    let mut small = Desktop::with_options(config.clone(), Box::new(UnavailableStore), None);
    small.screen_size = egui::vec2(800.0, 540.0);
    small.app.connect_dialog = Some(ConnectDialog::default());
    small.idle();
    small.click(Role::ComboBox, "New profile…");
    small.button(&config.profiles[4].name);
    assert_eq!(
        small.app.connect_dialog.as_ref().unwrap().selected,
        Some(config.profiles[4].id)
    );
    small.assert_no_commands();
    let target = config.profiles[9].clone();
    let mut ui = Desktop::with_options(config, Box::new(UnavailableStore), None);
    ui.app.connect_dialog = Some(ConnectDialog::default());
    ui.idle();
    ui.click(Role::ComboBox, "New profile…");
    // A real pointer click must land inside the popup, not on a clipped row.
    ui.button(&target.name);
    assert_eq!(
        ui.app.connect_dialog.as_ref().unwrap().selected,
        Some(target.id)
    );
    ui.assert_no_commands();
}

#[test]
fn startup_uses_noninteractive_connect_for_each_entra_profile() {
    let mut config = AppConfig::default();
    for name in ["events", "orders"] {
        let mut profile = NamespaceProfile::new_connection_string(name.into());
        profile.auth = AuthMethod::AzureAd { tenant_id: None };
        profile.endpoint = Some(
            format!("sb://{name}.servicebus.windows.net/")
                .parse()
                .unwrap(),
        );
        profile.auto_connect = true;
        config.upsert_profile(profile);
    }
    let mut ui = Desktop::disconnected(config.clone(), Box::new(UnavailableStore), None);
    ui.app.auto_connect_startup();
    for expected in config.profiles {
        let Command::Connect { profile, .. } = ui.commands.try_recv().unwrap() else {
            panic!("startup must never request interactive login");
        };
        assert_eq!(profile, expected);
    }
    ui.assert_no_commands();
}

#[test]
fn explicit_sign_in_and_connect_use_distinct_commands() {
    let mut profile = scoped_principal();
    profile.auth = AuthMethod::AzureAd { tenant_id: None };
    let mut config = AppConfig::default();
    config.upsert_profile(profile.clone());
    let mut ui = Desktop::with_options(config, Box::new(UnavailableStore), None);
    ui.button(&format!("{} Connect…", icon(Icon::Plug)));
    ui.button("Save");
    ui.assert_no_commands();
    ui.button("Sign in and connect");
    assert!(
        matches!(ui.one_command(), Command::SignIn { profile: requested, .. }
        if requested.id == profile.id)
    );
    ui.button(&format!("{} Connect…", icon(Icon::Plug)));
    ui.button(&format!("{} Connect", icon(Icon::Plug)));
    assert!(
        matches!(ui.one_command(), Command::Connect { profile: requested, .. }
        if requested.id == profile.id)
    );
}
