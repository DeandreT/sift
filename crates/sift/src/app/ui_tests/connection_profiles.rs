use sift_core::connection::{AzureCloud, DataScope};
use sift_core::secrets::SecretError;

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
