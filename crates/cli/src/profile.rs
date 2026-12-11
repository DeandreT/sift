use std::io::{self, IsTerminal as _, Read as _};

use serde_json::{Value, json};
use sift_core::config::{AppConfig, AuthMethod, NamespaceProfile};
use sift_core::secrets::{SecretKind, SecretString};
use uuid::Uuid;

use crate::output::{ErrorKind, Failure};

pub fn load() -> Result<AppConfig, Failure> {
    AppConfig::load()
        .map_err(|_| Failure::new(ErrorKind::Failed, "Could not read the Sift configuration."))
}

pub fn list(config: &AppConfig) -> Vec<Value> {
    config
        .profiles
        .iter()
        .map(|profile| {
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
        })
        .collect()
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
    saved_secret(reference.profile_id, reference.kind)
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

fn vault_unavailable() -> Failure {
    Failure::new(
        ErrorKind::Authorization,
        "The saved credential is unavailable without unlocking the credential store.",
    )
}

fn no_credential() -> Failure {
    Failure::new(
        ErrorKind::Authorization,
        "No saved credential exists for this profile.",
    )
}

#[cfg(target_os = "linux")]
fn saved_secret(id: Uuid, kind: SecretKind) -> Result<SecretString, Failure> {
    use std::collections::HashMap;

    use secret_service::{EncryptionType, blocking::SecretService};

    // Do not autolaunch a D-Bus session or use a remote transport. Unlike the
    // desktop keyring adapter, this path never invokes Secret Service Unlock.
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|address| {
        !address
            .to_str()
            .is_some_and(|address| address.starts_with("unix:") && !address.contains(';'))
    }) {
        return Err(vault_unavailable());
    }
    let store = SecretService::connect(EncryptionType::Dh).map_err(|_| vault_unavailable())?;
    let account = match kind {
        SecretKind::ConnectionString => format!("{id}:connection_string"),
        SecretKind::SasKey => format!("{id}:sas_key"),
        SecretKind::ClientSecret => format!("{id}:client_secret"),
    };
    let found = store
        .search_items(HashMap::from([
            ("service", "sift"),
            ("username", account.as_str()),
        ]))
        .map_err(|_| vault_unavailable())?;
    match (found.unlocked.as_slice(), found.locked.as_slice()) {
        ([entry], []) => {
            let bytes = entry.get_secret().map_err(|_| vault_unavailable())?;
            String::from_utf8(bytes)
                .map(SecretString::new)
                .map_err(|_| vault_unavailable())
        }
        ([], []) => Err(no_credential()),
        _ => Err(vault_unavailable()),
    }
}

#[cfg(windows)]
fn saved_secret(id: Uuid, kind: SecretKind) -> Result<SecretString, Failure> {
    use sift_core::secrets::{KeyringStore, SecretRef, SecretStore};

    KeyringStore
        .get(&SecretRef::new(id, kind))
        .map_err(|_| vault_unavailable())?
        .ok_or_else(no_credential)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn saved_secret(_: Uuid, _: SecretKind) -> Result<SecretString, Failure> {
    Err(vault_unavailable())
}
