//! Import saved namespaces from a legacy .NET explorer-tool config file.
//!
//! Older tools store connection strings (in plaintext) in a
//! `serviceBusNamespaces` dictionary section of an XML `.config` file.
//! Importing moves the key material into the OS secret store and creates a
//! sift profile per entry.

use std::path::{Path, PathBuf};

use crate::config::{AppConfig, AuthMethod, ConfigError, NamespaceProfile};
use crate::connection::{Credential, NamespaceConnection};
use crate::secrets::{SecretKind, SecretRef, SecretStore, SecretString};

#[derive(Debug, thiserror::Error)]
pub enum LegacyImportError {
    #[error("failed to read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path} is not a valid namespaces config: {detail}")]
    Parse { path: PathBuf, detail: String },
    #[error("no <serviceBusNamespaces> entries found in {path}")]
    NoNamespaces { path: PathBuf },
    #[error(transparent)]
    Config(#[from] ConfigError),
}

/// Outcome of one import run.
#[derive(Debug, Default)]
pub struct ImportReport {
    /// Profile names created.
    pub imported: Vec<String>,
    /// Profile names whose stored secret/endpoint was refreshed.
    pub updated: Vec<String>,
    /// `(name, reason)` for entries that could not be imported.
    pub skipped: Vec<(String, String)>,
    /// Non-fatal notes (e.g. legacy transport stripped).
    pub warnings: Vec<String>,
}

impl std::fmt::Display for ImportReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} imported, {} updated, {} skipped",
            self.imported.len(),
            self.updated.len(),
            self.skipped.len()
        )
    }
}

/// Read `path` and import every `serviceBusNamespaces` entry into `config`
/// and `secrets`. Refresh a matching SAS credential without changing its
/// saved profile or repurposing credentials that cannot be matched.
pub fn import_from_file(
    path: &Path,
    config: &mut AppConfig,
    secrets: &dyn SecretStore,
) -> Result<ImportReport, LegacyImportError> {
    let xml = std::fs::read_to_string(path).map_err(|source| LegacyImportError::Io {
        path: path.to_owned(),
        source,
    })?;
    import_from_xml(path, &xml, config, secrets)
}

/// Import already-read XML using the same validation and credential policy.
pub fn import_from_xml(
    path: &Path,
    xml: &str,
    config: &mut AppConfig,
    secrets: &dyn SecretStore,
) -> Result<ImportReport, LegacyImportError> {
    let entries = parse_legacy_config(xml).map_err(|detail| LegacyImportError::Parse {
        path: path.to_owned(),
        detail,
    })?;
    if entries.is_empty() {
        return Err(LegacyImportError::NoNamespaces {
            path: path.to_owned(),
        });
    }
    Ok(import_entries(entries, config, secrets))
}

/// Extract `(name, connection string)` pairs from the
/// `<serviceBusNamespaces><add key="…" value="…"/></serviceBusNamespaces>`
/// section of a .NET-style config file.
pub fn parse_legacy_config(xml: &str) -> Result<Vec<(String, SecretString)>, String> {
    // Validate the complete document before any profile or secret is updated.
    // Parser text can contain a fragment of a plaintext credential.
    let document = roxmltree::Document::parse(xml)
        .map_err(|error| format!("invalid XML at {}", error.pos()))?;
    let root = document.root_element();
    Ok(std::iter::once(root)
        .chain(root.children())
        .filter(|node| node.tag_name().name() == "serviceBusNamespaces")
        .flat_map(|section| section.children())
        .filter(|node| node.tag_name().name() == "add")
        .filter_map(|node| {
            Some((
                node.attribute("key")?.to_owned(),
                SecretString::from(node.attribute("value")?),
            ))
        })
        .collect())
}

fn import_entries(
    entries: Vec<(String, SecretString)>,
    config: &mut AppConfig,
    secrets: &dyn SecretStore,
) -> ImportReport {
    let mut report = ImportReport::default();

    for (name, raw) in entries {
        let (sanitized, note) = sanitize_connection_string(raw.expose());
        if let Some(note) = note {
            report.warnings.push(format!("{name}: {note}"));
        }
        let secret = SecretString::new(sanitized);

        let conn = match NamespaceConnection::parse(secret.expose()) {
            Ok(conn) => conn,
            Err(e) => {
                report.skipped.push((name, e.to_string()));
                continue;
            }
        };

        let mut matches = config
            .profiles
            .iter()
            .filter(|profile| profile.name == name);
        let existing = matches.next();
        if matches.next().is_some() {
            report
                .skipped
                .push((name, "more than one saved profile has this name".into()));
            continue;
        }
        if existing.is_some_and(|profile| profile.auth != AuthMethod::ConnectionString) {
            report.skipped.push((
                name,
                "a saved profile with this name uses a different authentication method".into(),
            ));
            continue;
        }
        if let Some(saved) = existing.and_then(|profile| profile.endpoint.as_ref())
            && (saved.port() != conn.endpoint.port()
                || !saved
                    .host_str()
                    .is_some_and(|host| host.eq_ignore_ascii_case(&conn.fully_qualified_namespace)))
        {
            report.skipped.push((
                name,
                "a saved profile with this name points to a different namespace".into(),
            ));
            continue;
        }
        let mut profile = if let Some(existing) = existing {
            let reference = SecretRef::new(existing.id, SecretKind::ConnectionString);
            if let Err(reason) = verify_saved_identity(secrets, &reference, &conn) {
                report.skipped.push((name, reason.into()));
                continue;
            }
            existing.clone()
        } else {
            let mut profile = NamespaceProfile::new_connection_string(name.clone());
            profile.endpoint = Some(conn.endpoint.clone());
            profile.transport = conn.transport;
            profile
        };
        let reference = SecretRef::new(profile.id, SecretKind::ConnectionString);
        profile.endpoint = Some(conn.endpoint.clone());
        if crate::secrets::stage_sas_credential_binding(&mut profile, &conn, secrets)
            .and_then(|()| secrets.set(&reference, &secret))
            .is_err()
        {
            report.skipped.push((
                name,
                "could not save the connection string in the credential store".into(),
            ));
            continue;
        }
        let refreshing = existing.is_some();
        profile.management_endpoint = conn.use_development_emulator.then(|| conn.https_base());
        config.upsert_profile(profile);
        if refreshing {
            report.updated.push(name);
        } else {
            report.imported.push(name);
        }
    }
    report
}

/// Check a proposed rotation against the stored SAS policy and exact resource.
/// Call while holding the profile update lock, before changing either entry.
pub fn verify_saved_identity(
    secrets: &dyn SecretStore,
    reference: &SecretRef,
    imported: &NamespaceConnection,
) -> Result<(), &'static str> {
    let stored = secrets
        .get(reference)
        .map_err(|_| "could not read the saved credential to verify this profile")?
        .ok_or("the saved credential is missing; could not verify this profile")?;
    let saved = NamespaceConnection::parse(stored.expose())
        .map_err(|_| "the saved connection string is invalid; could not verify this profile")?;
    let same_policy = match (&saved.credential, &imported.credential) {
        (
            Credential::SasKey {
                key_name: saved, ..
            },
            Credential::SasKey {
                key_name: imported, ..
            },
        ) => saved == imported,
        (Credential::SasToken(saved), Credential::SasToken(imported)) => {
            sas_token_identity(saved.expose())
                .is_some_and(|identity| Some(identity) == sas_token_identity(imported.expose()))
        }
        _ => false,
    };
    if saved.same_target(imported) && same_policy {
        Ok(())
    } else {
        Err("the saved credential uses a different or unverifiable SAS policy or resource scope")
    }
}

fn sas_token_identity(token: &str) -> Option<(&str, &str)> {
    let mut resource = None;
    let mut policy = None;
    for field in token.strip_prefix("SharedAccessSignature ")?.split('&') {
        let (name, value) = field.split_once('=')?;
        let slot = match name {
            "sr" => &mut resource,
            "skn" => &mut policy,
            _ => continue,
        };
        // Exact encoded audience comparison is conservative. Do not infer
        // identity from a missing or ambiguous audience/policy.
        if value.is_empty() || slot.replace(value).is_some() {
            return None;
        }
    }
    Some((resource?, policy?))
}

/// Drop connection-string parameters that only made sense for the legacy .NET
/// SDK (`TransportType=NetMessaging`), so the stored string can be handed to
/// AMQP clients verbatim.
fn sanitize_connection_string(raw: &str) -> (String, Option<String>) {
    let mut removed = false;
    let kept: Vec<&str> = raw
        .split(';')
        .filter(|part| {
            let is_net_messaging = part.split_once('=').is_some_and(|(key, value)| {
                key.trim().eq_ignore_ascii_case("transporttype")
                    && value.trim().eq_ignore_ascii_case("netmessaging")
            });
            removed |= is_net_messaging;
            !is_net_messaging
        })
        .collect();
    let note = removed.then(|| "removed legacy 'TransportType=NetMessaging'".to_owned());
    (kept.join(";"), note)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::EphemeralStore;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8" standalone="yes"?>
<configuration>
  <configSections>
    <section name="serviceBusNamespaces" type="System.Configuration.DictionarySectionHandler, System" />
  </configSections>
  <serviceBusNamespaces>
    <add key="SB Dev" value="Endpoint=sb://dev.servicebus.windows.net/;SharedAccessKeyName=RootManageSharedAccessKey;SharedAccessKey=devkey==;TransportType=NetMessaging" />
    <add key="SB Prod" value="Endpoint=sb://prod.servicebus.windows.net/;SharedAccessKeyName=RootManageSharedAccessKey;SharedAccessKey=prodkey==" />
    <add key="Broken" value="ThisIsNotAConnectionString" />
  </serviceBusNamespaces>
</configuration>"#;

    #[test]
    fn parses_namespace_entries() {
        let entries = parse_legacy_config(SAMPLE).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].0, "SB Dev");
        assert!(entries[1].1.expose().contains("prodkey=="));
    }

    #[test]
    fn imports_valid_entries_and_reports_broken_ones() {
        let mut config = AppConfig::default();
        let secrets = EphemeralStore::default();

        let entries = parse_legacy_config(SAMPLE).unwrap();
        let report = import_entries(entries, &mut config, &secrets);

        assert_eq!(report.imported, vec!["SB Dev", "SB Prod"]);
        assert_eq!(report.updated.len(), 0);
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].0, "Broken");
        assert_eq!(config.profiles.len(), 2);

        // NetMessaging is stripped from the stored secret.
        let dev = config.profiles.iter().find(|p| p.name == "SB Dev").unwrap();
        let stored = secrets
            .get(&SecretRef::new(dev.id, SecretKind::ConnectionString))
            .unwrap()
            .unwrap();
        assert!(
            !stored
                .expose()
                .to_ascii_lowercase()
                .contains("netmessaging")
        );
        assert!(stored.expose().contains("SharedAccessKey=devkey=="));
        assert_eq!(report.warnings.len(), 1);
    }

    #[test]
    fn reimport_updates_instead_of_duplicating() {
        let mut config = AppConfig::default();
        let secrets = EphemeralStore::default();

        let entries = parse_legacy_config(SAMPLE).unwrap();
        import_entries(entries, &mut config, &secrets);
        let report = import_entries(parse_legacy_config(SAMPLE).unwrap(), &mut config, &secrets);

        assert_eq!(report.imported.len(), 0);
        assert_eq!(report.updated, vec!["SB Dev", "SB Prod"]);
        assert_eq!(config.profiles.len(), 2);
    }

    #[test]
    fn legacy_import_does_not_repoint_an_entra_profile_of_the_same_name() {
        use crate::config::AuthMethod;

        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.config");
        std::fs::write(&legacy, SAMPLE).unwrap();
        let path = dir.path().join("config.toml");
        let mut config = AppConfig::default();
        let mut entra = NamespaceProfile::new_connection_string("SB Dev".into());
        entra.auth = AuthMethod::AzureAd {
            tenant_id: Some("example.onmicrosoft.com".into()),
        };
        entra.endpoint = Some("sb://original.servicebus.windows.net/".parse().unwrap());
        entra.auto_connect = true;
        config.upsert_profile(entra.clone());
        config.save_to(&path).unwrap();

        let secrets = EphemeralStore::default();
        let report = import_from_file(&legacy, &mut config, &secrets).unwrap();
        config.save_to(&path).unwrap();
        let reopened = AppConfig::load_from(&path).unwrap();
        assert_eq!(reopened.profile(entra.id), Some(&entra));
        assert!(
            secrets
                .get(&SecretRef::new(entra.id, SecretKind::ConnectionString))
                .unwrap()
                .is_none()
        );
        assert!(!report.updated.contains(&entra.name));
        assert!(report.skipped.iter().any(|(name, reason)| {
            name == &entra.name && reason.contains("different authentication method")
        }));
        assert_eq!(report.imported, ["SB Prod"]);
    }

    #[test]
    fn legacy_import_does_not_overwrite_ambiguous_sas_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.config");
        std::fs::write(&legacy, SAMPLE).unwrap();
        let mut config = AppConfig::default();
        let secrets = EphemeralStore::default();
        let existing = [
            ("sb://a.example/", "fixture-a"),
            ("sb://b.example/", "fixture-b"),
        ]
        .map(|(endpoint, secret)| {
            let mut profile = NamespaceProfile::new_connection_string("SB Dev".into());
            profile.endpoint = Some(endpoint.parse().unwrap());
            let reference = SecretRef::new(profile.id, SecretKind::ConnectionString);
            secrets
                .set(&reference, &SecretString::from(secret))
                .unwrap();
            config.upsert_profile(profile.clone());
            (profile, reference, secret)
        });

        let report = import_from_file(&legacy, &mut config, &secrets).unwrap();
        assert_eq!(report.updated, Vec::<String>::new());
        assert!(report.skipped.iter().any(|(name, reason)| {
            name == "SB Dev" && reason.contains("more than one saved profile")
        }));
        for (profile, reference, secret) in &existing {
            assert_eq!(config.profile(profile.id), Some(profile));
            assert_eq!(secrets.get(reference).unwrap().unwrap().expose(), *secret);
        }

        // A single SAS profile with the name is still not a match when its
        // namespace differs. A repeated import may update the unrelated
        // "SB Prod" fixture but must not touch this saved profile or secret.
        config.remove_profile(existing[1].0.id);
        let report = import_from_file(&legacy, &mut config, &secrets).unwrap();
        assert!(
            report.skipped.iter().any(|(name, reason)| {
                name == "SB Dev" && reason.contains("different namespace")
            })
        );
        let (profile, reference, secret) = &existing[0];
        assert_eq!(config.profile(profile.id), Some(profile));
        assert_eq!(secrets.get(reference).unwrap().unwrap().expose(), *secret);
    }

    #[test]
    fn invalid_xml_does_not_import_or_update_any_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.config");
        let valid_add = r#"<add key="Saved" value="Endpoint=sb://other.servicebus.windows.net/;SharedAccessKeyName=dev;SharedAccessKey=fixture-replacement"/>"#;
        for xml in [
            format!("<configuration><serviceBusNamespaces>{valid_add}"),
            format!(
                r#"<configuration><serviceBusNamespaces>{valid_add}<add key="Broken" value=unquoted /></serviceBusNamespaces></configuration>"#
            ),
        ] {
            std::fs::write(&path, xml).unwrap();
            let mut config = AppConfig::default();
            let profile = NamespaceProfile::new_connection_string("Saved".into());
            let reference = SecretRef::new(profile.id, SecretKind::ConnectionString);
            config.upsert_profile(profile.clone());
            let secrets = EphemeralStore::default();
            secrets
                .set(&reference, &SecretString::from("fixture-original"))
                .unwrap();
            assert!(matches!(
                import_from_file(&path, &mut config, &secrets),
                Err(LegacyImportError::Parse { .. })
            ));
            assert_eq!(config.profiles, [profile]);
            assert_eq!(
                secrets.get(&reference).unwrap().unwrap().expose(),
                "fixture-original"
            );
        }
    }

    #[test]
    fn legacy_import_checks_saved_sas_identity_before_rotating_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.config");
        let path = dir.path().join("config.toml");
        let secrets = EphemeralStore::default();
        let original = "Endpoint=sb://orders.example/;SharedAccessKeyName=listen;SharedAccessKey=fixture-original;EntityPath=orders";
        let rotated = "Endpoint=sb://orders.example/;SharedAccessKeyName=listen;SharedAccessKey=fixture-rotated;EntityPath=orders;TransportType=AmqpWebSockets";
        let mut saved = NamespaceProfile::new_connection_string("Orders".into());
        saved.endpoint = Some("sb://orders.example/".parse().unwrap());
        saved.auto_connect = true;
        let reference = SecretRef::new(saved.id, SecretKind::ConnectionString);
        let mut config = AppConfig::default();
        config.upsert_profile(saved.clone());
        config.save_to(&path).unwrap();
        secrets
            .set(&reference, &SecretString::from(original))
            .unwrap();

        let mut import = |connection: &str| {
            std::fs::write(
                &legacy,
                format!(r#"<configuration><serviceBusNamespaces><add key="Orders" value="{connection}"/></serviceBusNamespaces></configuration>"#),
            )
            .unwrap();
            let report = import_from_file(&legacy, &mut config, &secrets).unwrap();
            config.save_to(&path).unwrap();
            let reloaded = AppConfig::load_from(&path).unwrap();
            let actual = reloaded.profile(saved.id).unwrap();
            if report.updated.is_empty() {
                assert_eq!(actual, &saved);
            } else {
                assert!(matches!(
                    reloaded.check_profile_connection(saved.id, Some(&saved)),
                    Err(ConfigError::ProfileChanged)
                ));
                assert_eq!(actual.endpoint, saved.endpoint);
                assert_eq!(actual.transport, saved.transport);
                assert_eq!(actual.auto_connect, saved.auto_connect);
            }
            report
        };
        for conflict in [
            rotated.replace("KeyName=listen", "KeyName=manage"),
            rotated.replace("EntityPath=orders", "EntityPath=billing"),
            rotated.replace(";EntityPath=orders", ""),
        ] {
            let report = import(&conflict);
            assert_eq!(report.updated, Vec::<String>::new());
            assert_eq!(report.skipped.len(), 1);
            assert_eq!(report.skipped[0].0, "Orders");
            assert!(!format!("{report:?}").contains("fixture-"));
            assert_eq!(secrets.get(&reference).unwrap().unwrap().expose(), original);
        }

        let report = import(rotated);
        assert_eq!(report.updated, ["Orders"]);
        assert_eq!(secrets.get(&reference).unwrap().unwrap().expose(), rotated);
    }

    #[test]
    fn legacy_import_does_not_replace_a_missing_or_inaccessible_saved_credential() {
        use crate::secrets::SecretError;

        #[derive(Debug)]
        struct UnavailableStore;

        impl SecretStore for UnavailableStore {
            fn get(&self, _: &SecretRef) -> Result<Option<SecretString>, SecretError> {
                Err(SecretError::Store("fixture-secret-from-store".into()))
            }
            fn set(&self, _: &SecretRef, _: &SecretString) -> Result<(), SecretError> {
                panic!("must not replace an unreadable credential")
            }
            fn delete(&self, _: &SecretRef) -> Result<(), SecretError> {
                panic!("must not delete an unreadable credential")
            }
            fn backend_name(&self) -> &'static str {
                "unavailable fixture"
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.config");
        std::fs::write(&legacy, r#"<serviceBusNamespaces><add key="Orders" value="Endpoint=sb://orders.example/;SharedAccessKeyName=listen;SharedAccessKey=fixture-imported"/></serviceBusNamespaces>"#).unwrap();
        let saved = NamespaceProfile::new_connection_string("Orders".into());
        let reference = SecretRef::new(saved.id, SecretKind::ConnectionString);
        let empty = EphemeralStore::default();

        for (store, expected) in [
            (&empty as &dyn SecretStore, "saved credential is missing"),
            (&UnavailableStore, "could not read the saved credential"),
        ] {
            let mut config = AppConfig::default();
            config.upsert_profile(saved.clone());
            let report = import_from_file(&legacy, &mut config, store).unwrap();
            assert_eq!(report.skipped.len(), 1);
            assert!(report.skipped[0].1.contains(expected));
            assert!(!format!("{report:?}").contains("fixture-secret-from-store"));
            assert_eq!(config.profiles.as_slice(), std::slice::from_ref(&saved));
        }
        assert!(empty.get(&reference).unwrap().is_none());
    }

    #[test]
    fn legacy_import_checks_the_audience_of_a_presigned_sas_token() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("legacy.config");
        let secrets = EphemeralStore::default();
        let mut config = AppConfig::default();
        // Older profiles may have no display endpoint; the saved credential
        // remains the authoritative identity.
        let saved = NamespaceProfile::new_connection_string("Orders".into());
        config.upsert_profile(saved.clone());
        let reference = SecretRef::new(saved.id, SecretKind::ConnectionString);
        let token = "Endpoint=sb://orders.example/;SharedAccessSignature=SharedAccessSignature sr=https%3A%2F%2Forders.example%2Forders&sig=fixture-original&se=1900000000&skn=listen";
        secrets.set(&reference, &SecretString::from(token)).unwrap();
        for (candidate, compatible) in [
            (token.replace("%2Forders&", "%2Fbilling&"), false),
            (token.replace("&skn=listen", "&skn=manage"), false),
            (token.replace("&skn=listen", ""), false),
            (token.replace("fixture-original", "fixture-rotated"), true),
        ] {
            let xml_connection = candidate.replace('&', "&amp;");
            std::fs::write(
                &legacy,
                format!(r#"<serviceBusNamespaces><add key="Orders" value="{xml_connection}"/></serviceBusNamespaces>"#),
            ).unwrap();
            let report = import_from_file(&legacy, &mut config, &secrets).unwrap();
            let actual = secrets.get(&reference).unwrap().unwrap();
            if compatible {
                assert_eq!(report.updated, ["Orders"]);
                assert_eq!(actual.expose(), candidate);
                assert!(matches!(
                    config.check_profile_connection(saved.id, Some(&saved)),
                    Err(ConfigError::ProfileChanged)
                ));
            } else {
                assert_eq!(report.skipped.len(), 1);
                assert_eq!(actual.expose(), token);
                assert_eq!(config.profiles.as_slice(), std::slice::from_ref(&saved));
            }
        }
    }

    #[test]
    fn malformed_legacy_endpoint_credentials_are_not_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.config");
        let marker = "fixture-endpoint-password";
        for endpoint in [
            format!("sb://user:{marker}@[broken"),
            format!("sb://user:{marker}@orders.servicebus.windows.net/"),
        ] {
            std::fs::write(&path, format!(
                r#"<configuration><serviceBusNamespaces><add key="Bad" value="Endpoint={endpoint};SharedAccessKeyName=dev;SharedAccessKey=fixture-key"/></serviceBusNamespaces></configuration>"#
            )).unwrap();
            let mut config = AppConfig::default();
            let report = import_from_file(&path, &mut config, &EphemeralStore::default()).unwrap();
            assert_eq!(report.skipped.len(), 1);
            assert_eq!(config.profiles, Vec::<NamespaceProfile>::new());
            assert!(!format!("{report:?}").contains(marker));
        }
    }
}
