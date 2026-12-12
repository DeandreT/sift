use std::io::{self, IsTerminal as _, Read as _};

use serde_json::{Value, json};
use sift_core::config::{AppConfig, AuthMethod, NamespaceProfile};
use sift_core::connection::entra_endpoint;
use sift_core::secrets::{SecretStore, SecretString};
use uuid::Uuid;

use crate::output::{ErrorKind, Failure};

pub fn load() -> Result<AppConfig, Failure> {
    AppConfig::load()
        .map_err(|_| Failure::new(ErrorKind::Failed, "Could not read the Sift configuration."))
}

pub fn list(config: &AppConfig) -> Vec<Value> {
    config.profiles.iter().map(summary).collect()
}

pub(crate) fn summary(profile: &NamespaceProfile) -> Value {
    json!({
                "id": profile.id,
                "name": profile.name,
                "auth": match profile.auth {
                    AuthMethod::ConnectionString => "connection_string",
                    AuthMethod::AzureAd { .. } => "azure_ad",
                    AuthMethod::ServicePrincipal { .. } => "service_principal",
                },
                "environment": profile.environment,
    })
}

pub fn select<'a>(config: &'a AppConfig, selector: &str) -> Result<&'a NamespaceProfile, Failure> {
    let id = Uuid::parse_str(selector).ok();
    let folded_name = selector.to_lowercase();
    let mut matches = config
        .profiles
        .iter()
        .filter(|profile| id == Some(profile.id) || profile.name.to_lowercase() == folded_name);
    let profile = matches.next().ok_or_else(Failure::invalid_profile)?;
    // The vault is keyed by UUID. Even a unique name must not pick a credential
    // if a second config row can use that ID with different scope or auth.
    if matches.next().is_some()
        || config
            .profiles
            .iter()
            .filter(|other| other.id == profile.id)
            .count()
            != 1
    {
        return Err(Failure::new(
            ErrorKind::InvalidInput,
            "The saved profile selector is ambiguous.",
        ));
    }
    Ok(profile)
}

pub fn load_secret(profile: &NamespaceProfile) -> Result<SecretString, Failure> {
    if profile.auth.secret_kind().is_none() {
        return Ok(SecretString::default());
    }
    let reference = profile.secret_ref().ok_or_else(no_credential)?;
    crate::vault::UnlockedVault
        .get(&reference)
        .map_err(|_| vault_unavailable())?
        .ok_or_else(no_credential)
}

pub fn read_emulator_credential(profile: &NamespaceProfile) -> Result<SecretString, Failure> {
    const MAX_BYTES: u64 = 16 * 1024;
    if !matches!(profile.auth, AuthMethod::ConnectionString)
        || !profile.endpoint.as_ref().is_some_and(|url| {
            url.scheme() == "sb"
                && url.host_str().is_some_and(|host| {
                    host.eq_ignore_ascii_case("localhost")
                        || host
                            .trim_matches(['[', ']'])
                            .parse::<std::net::IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback())
                })
        })
    {
        return Err(Failure::new(
            ErrorKind::Authorization,
            "The stdin credential requires a saved loopback connection-string profile.",
        ));
    }
    let invalid = || {
        Failure::new(
            ErrorKind::InvalidInput,
            "Redirect one UTF-8 emulator connection string of at most 16 KiB into stdin.",
        )
    };
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return Err(invalid());
    }
    let mut text = String::new();
    let read = stdin.lock().take(MAX_BYTES + 1).read_to_string(&mut text);
    let secret = SecretString::new(text);
    if read.map_err(|_| invalid())? as u64 > MAX_BYTES || secret.expose().trim().is_empty() {
        return Err(invalid());
    }
    Ok(secret)
}

pub(crate) fn validate_connection_settings(saved: &NamespaceProfile) -> Result<(), Failure> {
    let invalid = || {
        Failure::new(
            ErrorKind::InvalidInput,
            "The saved profile's cloud, authentication or entity scope is invalid.",
        )
    };
    match &saved.auth {
        AuthMethod::ConnectionString => {
            if saved.data_scope.is_some()
                || matches!((&saved.endpoint, saved.cloud), (Some(endpoint), Some(cloud))
                    if entra_endpoint(endpoint.as_str(), Some(cloud)).is_err())
            {
                return Err(invalid());
            }
            // The SAS entity path is in the credential, so check it after loading it.
            return Ok(());
        }
        AuthMethod::AzureAd { tenant_id } => {
            sift_mgmt::auth::validate_tenant(tenant_id.as_deref()).map_err(|_| invalid())?;
        }
        AuthMethod::ServicePrincipal {
            tenant_id,
            client_id,
        } => {
            if saved.cloud.is_none() || tenant_id.is_nil() || client_id.is_nil() {
                return Err(invalid());
            }
        }
    }
    let endpoint = saved.endpoint.as_ref().ok_or_else(invalid)?;
    entra_endpoint(endpoint.as_str(), saved.cloud).map_err(|_| invalid())?;
    if let Some(scope) = &saved.data_scope {
        scope.validate().map_err(|_| invalid())?;
    }
    saved
        .validate_scope_session(saved.data_scope.as_ref())
        .map_err(|_| invalid())
}

pub(crate) const fn require_management(saved: &NamespaceProfile) -> Result<(), Failure> {
    if saved.data_scope.is_some() {
        return Err(management_required());
    }
    Ok(())
}

pub(crate) const fn management_required() -> Failure {
    Failure::new(
        ErrorKind::Authorization,
        "Entity-scoped profiles cannot perform namespace management.",
    )
}

pub(crate) fn vault_unavailable() -> Failure {
    Failure::new(
        ErrorKind::Authorization,
        "The credential store is locked or unavailable.",
    )
}

fn no_credential() -> Failure {
    Failure::new(
        ErrorKind::Authorization,
        "No saved credential exists for this profile.",
    )
}
