use sha2::{Digest as _, Sha256};

use super::{SecretError, SecretRef, SecretStore, SecretString};
use crate::config::{AuthMethod, NamespaceProfile};
use crate::connection::{DataScope, NamespaceConnection};

fn exact_scope(profile: &NamespaceProfile, credential: &NamespaceConnection) -> Option<DataScope> {
    if profile.auth != AuthMethod::ConnectionString
        || profile.endpoint.as_ref() != Some(&credential.endpoint)
    {
        return None;
    }
    credential
        .data_scope(profile.sas_entity_is_topic)
        .ok()
        .flatten()
}

fn proof(
    profile: &NamespaceProfile,
    reference: SecretRef,
    scope: &DataScope,
    credential: &NamespaceConnection,
) -> SecretString {
    let mut hash = Sha256::new();
    hash.update(b"sift:scoped-sas-credential:v1");
    hash.update(profile.id.as_bytes());
    hash.update(reference.profile_id.as_bytes());
    match scope {
        DataScope::Queue { name } => {
            hash.update(b"queue\0");
            hash.update(name.as_bytes());
        }
        DataScope::Topic { name } => {
            hash.update(b"topic\0");
            hash.update(name.as_bytes());
        }
        DataScope::Subscription { topic, name } => {
            hash.update(b"subscription\0");
            hash.update(topic.as_bytes());
            hash.update(b"\0");
            hash.update(name.as_bytes());
        }
    }
    hash.update(b"\0");
    hash.update(credential.binding_bytes());
    SecretString::new(format!("{:x}", hash.finalize()))
}

/// Stage an intentional SAS credential save under a new profile generation.
///
/// The caller holds the config lock and supplies its rollback-capable store.
/// Store the normal UUID-keyed entry and commit the staged profile in that same
/// transaction. Retire the previous proof only after a successful config save.
/// Metadata-only updates should not call this function.
pub fn stage_sas_credential_binding(
    profile: &mut NamespaceProfile,
    credential: &NamespaceConnection,
    store: &dyn SecretStore,
) -> Result<(), SecretError> {
    let invalid = || SecretError::Store("Invalid saved SAS credential settings.".into());
    if profile.auth != AuthMethod::ConnectionString
        || profile.endpoint.as_ref() != Some(&credential.endpoint)
    {
        return Err(invalid());
    }
    let scope = credential
        .data_scope(profile.sas_entity_is_topic)
        .map_err(|_| invalid())?;
    let mut staged = profile.clone();
    staged.mark_credential_changed();
    staged.sas_credential_scope = scope;
    if let Some(scope) = &staged.sas_credential_scope {
        let reference = staged.sas_credential_binding_ref().ok_or_else(invalid)?;
        store.set(&reference, &proof(&staged, reference, scope, credential))?;
    }
    *profile = staged;
    Ok(())
}

/// Verify the credential already fetched for a scoped SAS apply.
///
/// Only `Ok(Some(scope))` is an approval binding. The caller must compare the
/// returned exact scope to the requested target, recheck the approved profile
/// snapshot, and dispatch with the same credential bytes.
pub fn verify_scoped_sas_credential(
    approved: &NamespaceProfile,
    credential: &NamespaceConnection,
    store: &dyn SecretStore,
) -> Result<Option<DataScope>, SecretError> {
    let Some(scope) = exact_scope(approved, credential) else {
        return Ok(None);
    };
    if approved.sas_credential_scope.as_ref() != Some(&scope) {
        return Ok(None);
    }
    let Some(reference) = approved.sas_credential_binding_ref() else {
        return Ok(None);
    };
    let matched = store.get(&reference)?.is_some_and(|saved| {
        saved.expose() == proof(approved, reference, &scope, credential).expose()
    });
    Ok(matched.then_some(scope))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::EphemeralStore;

    const FIRST: &str = "Endpoint=sb://fixture.servicebus.windows.net/;SharedAccessKeyName=fixture;SharedAccessKey=first-test-key;EntityPath=Orders";
    const ROTATED: &str = "Endpoint=sb://fixture.servicebus.windows.net/;SharedAccessKeyName=fixture;SharedAccessKey=rotated-test-key;EntityPath=Orders";

    #[test]
    fn failed_config_commit_restores_the_uuid_entry_and_previous_binding()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::config::{AppConfig, ConfigError};
        use crate::secrets::CredentialJournal;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let store = EphemeralStore::default();
        let first = NamespaceConnection::parse(FIRST)?;
        let mut saved = NamespaceProfile::new_connection_string("Fixture".into());
        saved.endpoint = Some(first.endpoint.clone());
        stage_sas_credential_binding(&mut saved, &first, &store)?;
        let key = saved.secret_ref().unwrap();
        store.set(&key, &SecretString::from(FIRST))?;
        let mut config = AppConfig::default();
        config.upsert_profile(saved.clone());
        config.save_to(&path)?;
        let legacy = dir.path().join("legacy.config");
        std::fs::write(
            &legacy,
            format!(
                r#"<serviceBusNamespaces><add key="Fixture" value="{ROTATED}"/></serviceBusNamespaces>"#
            ),
        )?;
        let mut staged = None;
        for fail in [true, false] {
            let journal = CredentialJournal::new(&store);
            let result = journal.update_at(&path, |config, vault| {
                let report =
                    crate::legacy_import::import_from_file(&legacy, config, vault).unwrap();
                assert_eq!(report.updated, ["Fixture"]);
                staged = config
                    .profile(saved.id)
                    .unwrap()
                    .sas_credential_binding_ref();
                if fail {
                    config.schema_version += 1;
                }
                Ok::<_, ConfigError>(())
            });
            if fail {
                assert!(matches!(
                    result,
                    Err(ConfigError::UnsupportedVersion { .. })
                ));
            } else {
                result?;
            }
            let config = AppConfig::load_from(&path)?;
            let current = config.profile(saved.id).unwrap();
            let loaded = store.get(&key)?.unwrap();
            let matches_expected = loaded.expose() == if fail { FIRST } else { ROTATED };
            assert!(matches_expected, "unexpected credential after import");
            let parsed = NamespaceConnection::parse(loaded.expose())?;
            assert!(verify_scoped_sas_credential(current, &parsed, &store)?.is_some());
            assert_eq!(store.get(&staged.unwrap())?.is_some(), !fail);
            assert_eq!(
                store
                    .get(&saved.sas_credential_binding_ref().unwrap())?
                    .is_some(),
                fail
            );
            assert_eq!(
                config
                    .check_profile_connection(saved.id, Some(&saved))
                    .is_ok(),
                fail
            );
        }
        Ok(())
    }

    #[test]
    fn binding_refuses_replaced_bytes_and_changed_typed_target()
    -> Result<(), Box<dyn std::error::Error>> {
        let credential = NamespaceConnection::parse(FIRST)?;
        let store = EphemeralStore::default();
        let mut saved = NamespaceProfile::new_connection_string("Fixture".into());
        saved.endpoint = Some(credential.endpoint.clone());
        assert_eq!(
            verify_scoped_sas_credential(&saved, &credential, &store)?,
            None
        );

        stage_sas_credential_binding(&mut saved, &credential, &store)?;
        assert_eq!(
            verify_scoped_sas_credential(&saved, &credential, &store)?,
            Some(DataScope::Queue {
                name: "Orders".into()
            })
        );
        for candidate in [
            ROTATED.to_owned(),
            format!(" {FIRST} "),
            FIRST.replace("Orders", "orders"),
            FIRST.replace("fixture.servicebus", "other.servicebus"),
        ] {
            let candidate = NamespaceConnection::parse(&candidate)?;
            assert_eq!(
                verify_scoped_sas_credential(&saved, &candidate, &store)?,
                None
            );
        }

        // Changing both fields cannot reinterpret the same bare EntityPath under
        // a different entity kind without a new proof.
        saved.sas_entity_is_topic = true;
        saved.sas_credential_scope = Some(DataScope::Topic {
            name: "Orders".into(),
        });
        assert_eq!(
            verify_scoped_sas_credential(&saved, &credential, &store)?,
            None
        );
        Ok(())
    }

    #[test]
    fn staged_rotation_preserves_previous_proof_until_the_profile_save()
    -> Result<(), Box<dyn std::error::Error>> {
        let first = NamespaceConnection::parse(FIRST)?;
        let rotated = NamespaceConnection::parse(ROTATED)?;
        let store = EphemeralStore::default();
        let mut saved = NamespaceProfile::new_connection_string("Fixture".into());
        saved.endpoint = Some(first.endpoint.clone());
        stage_sas_credential_binding(&mut saved, &first, &store)?;
        let mut next = saved.clone();
        stage_sas_credential_binding(&mut next, &rotated, &store)?;
        assert_ne!(
            saved.sas_credential_binding_ref(),
            next.sas_credential_binding_ref()
        );
        assert_eq!(saved.secret_ref(), next.secret_ref());

        let expected = Some(DataScope::Queue {
            name: "Orders".into(),
        });
        assert_eq!(
            verify_scoped_sas_credential(&saved, &first, &store)?,
            expected
        );
        assert_eq!(
            verify_scoped_sas_credential(&saved, &rotated, &store)?,
            None
        );
        assert_eq!(verify_scoped_sas_credential(&next, &first, &store)?, None);
        assert_eq!(
            verify_scoped_sas_credential(&next, &rotated, &store)?,
            expected
        );
        Ok(())
    }
}
