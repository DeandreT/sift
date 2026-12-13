use sift_core::config::{AuthMethod, NamespaceProfile};
use sift_core::connection::{DataScope, NamespaceConnection, entra_endpoint};
use sift_core::secrets::{SecretKind, SecretRef, SecretStore, SecretString};
use uuid::Uuid;

use crate::ui::connect_dialog::{Authentication, ConnectDialog};
use crate::ui::profile_status::CredentialObservations;

pub(super) struct PreparedProfile {
    pub profile: NamespaceProfile,
    pub secret: SecretString,
    pub newly_typed: bool,
    pub sas_scope: Option<DataScope>,
}

pub(super) fn prepare_connection_profile(
    dialog: &ConnectDialog,
    previous: Option<&NamespaceProfile>,
    store: &dyn SecretStore,
    credentials: &mut CredentialObservations,
) -> Result<PreparedProfile, String> {
    let mut profile = previous
        .cloned()
        .unwrap_or_else(|| NamespaceProfile::new_connection_string(String::new()));
    profile.auto_connect = dialog.auto_connect;
    profile.environment = dialog.environment;
    profile.scope_session_id = dialog.session_id();
    let mut sas_scope = None;
    let (secret, is_new, fallback_name) = match dialog.authentication {
        Authentication::Sas => {
            let (secret, is_new) = secret_for(
                dialog.connection_string.trim(),
                previous.map(|saved| {
                    (
                        saved,
                        SecretRef::new(saved.id, SecretKind::ConnectionString),
                    )
                }),
                store,
                credentials,
                "connection string",
            )?;
            let conn =
                NamespaceConnection::parse(secret.expose()).map_err(|error| error.to_string())?;
            let scope = conn
                .data_scope(dialog.sas_entity_is_topic)
                .map_err(|error| error.to_string())?;
            profile.validate_scope_session(scope.as_ref())?;
            profile.auth = AuthMethod::ConnectionString;
            profile.management_endpoint = conn.use_development_emulator.then(|| conn.https_base());
            profile.endpoint = Some(conn.endpoint);
            profile.transport = conn.transport;
            profile.cloud = None;
            profile.data_scope = None;
            profile.sas_entity_is_topic = scope.is_some() && dialog.sas_entity_is_topic;
            sas_scope = scope;
            (secret, is_new, conn.namespace)
        }
        Authentication::Cli | Authentication::ServicePrincipal => {
            let (endpoint, cloud) = entra_endpoint(&dialog.namespace, Some(dialog.cloud))?;
            let scope = dialog.data_scope();
            profile.validate_scope_session(scope.as_ref())?;
            if let Some(scope) = &scope {
                scope.validate().map_err(|error| error.to_string())?;
            }
            profile.auth = if dialog.authentication == Authentication::ServicePrincipal {
                AuthMethod::ServicePrincipal {
                    tenant_id: directory_id(&dialog.tenant_id, "tenant")?,
                    client_id: directory_id(&dialog.client_id, "client")?,
                }
            } else {
                let tenant_id = (!dialog.tenant_id.trim().is_empty())
                    .then(|| dialog.tenant_id.trim().to_owned());
                sift_mgmt::auth::validate_tenant(tenant_id.as_deref())?;
                AuthMethod::AzureAd { tenant_id }
            };
            let (secret, is_new) = if matches!(profile.auth, AuthMethod::ServicePrincipal { .. }) {
                secret_for(
                    &dialog.client_secret,
                    previous
                        .filter(|saved| dialog.saved_principal_matches(saved, cloud))
                        .and_then(|saved| saved.secret_ref().map(|reference| (saved, reference))),
                    store,
                    credentials,
                    "client secret",
                )?
            } else {
                (SecretString::default(), false)
            };
            let fallback_name = endpoint
                .host_str()
                .unwrap_or_default()
                .split('.')
                .next()
                .unwrap_or_default()
                .to_owned();
            profile.endpoint = Some(endpoint);
            profile.management_endpoint = None;
            profile.transport = dialog.transport;
            profile.cloud = Some(cloud);
            profile.data_scope = scope;
            profile.sas_entity_is_topic = false;
            (secret, is_new, fallback_name)
        }
    };
    profile.name = if dialog.name.trim().is_empty() {
        fallback_name
    } else {
        dialog.name.trim().to_owned()
    };
    Ok(PreparedProfile {
        profile,
        secret,
        newly_typed: is_new,
        sas_scope,
    })
}

fn directory_id(value: &str, kind: &str) -> Result<Uuid, String> {
    Uuid::parse_str(value.trim())
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(|| format!("Enter a valid {kind} ID (UUID)."))
}

fn secret_for(
    typed: &str,
    saved: Option<(&NamespaceProfile, SecretRef)>,
    store: &dyn SecretStore,
    credentials: &mut CredentialObservations,
    label: &str,
) -> Result<(SecretString, bool), String> {
    if !typed.is_empty() {
        return Ok((SecretString::from(typed), true));
    }
    if let Some((profile, reference)) = saved {
        let result = store.get(&reference);
        if profile.secret_ref() == Some(reference) {
            credentials.record_read(profile, &result, &store.status());
        }
        let secret = result.map_err(|_| {
            format!(
                "Could not read the saved {label} from {}. Enter it again.",
                store.backend_name()
            )
        })?;
        return secret
            .map(|secret| (secret, false))
            .ok_or_else(|| format!("No stored {label} ({}); paste one.", store.backend_name()));
    }
    Err(format!("Enter the {label} for this profile."))
}
