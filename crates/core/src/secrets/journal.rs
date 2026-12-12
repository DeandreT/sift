use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::{SecretError, SecretKind, SecretRef, SecretStore, SecretString};
use crate::config::{AppConfig, ConfigError, NamespaceProfile};

/// One locked profile edit. Restore on failure, retire superseded proofs only
/// after the configuration has committed.
pub struct CredentialJournal<'a> {
    store: &'a dyn SecretStore,
    changes: Mutex<Vec<(SecretRef, Option<SecretString>)>>,
    failures: AtomicUsize,
    prompt_unsupported: AtomicBool,
}

impl std::fmt::Debug for CredentialJournal<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialJournal").finish_non_exhaustive()
    }
}

impl<'a> CredentialJournal<'a> {
    pub fn new(store: &'a dyn SecretStore) -> Self {
        Self {
            store,
            changes: Mutex::default(),
            failures: AtomicUsize::default(),
            prompt_unsupported: AtomicBool::default(),
        }
    }

    pub fn failures(&self) -> (usize, bool) {
        (
            self.failures.load(Ordering::Relaxed),
            self.prompt_unsupported.load(Ordering::Relaxed),
        )
    }

    /// Commit desktop and headless imports through the same locked transaction.
    pub fn update<T, E: From<ConfigError>>(
        &self,
        edit: impl FnOnce(&mut AppConfig, &dyn SecretStore) -> Result<T, E>,
    ) -> Result<(AppConfig, T), E> {
        self.update_at(&AppConfig::default_path()?, edit)
    }

    pub fn update_at<T, E: From<ConfigError>>(
        &self,
        path: &std::path::Path,
        edit: impl FnOnce(&mut AppConfig, &dyn SecretStore) -> Result<T, E>,
    ) -> Result<(AppConfig, T), E> {
        AppConfig::update_locked(
            path,
            |config| self.edit(config, |config, store| edit(config, store)),
            |error| {
                if self.restore() {
                    error
                } else {
                    E::from(ConfigError::ProfileSecret(SecretError::Store(
                        "Some credential changes could not be restored.".into(),
                    )))
                }
            },
            |(output, proofs)| {
                for proof in proofs {
                    if self.store.delete(&proof).is_err() {
                        tracing::warn!("failed to retire a prior credential binding");
                    }
                }
                Ok(output)
            },
        )
    }

    pub fn edit<T, E>(
        &self,
        config: &mut AppConfig,
        edit: impl FnOnce(&mut AppConfig, &Self) -> Result<T, E>,
    ) -> Result<(T, Vec<SecretRef>), E> {
        let mut proofs: HashSet<_> = config
            .profiles
            .iter()
            .filter_map(NamespaceProfile::sas_credential_binding_ref)
            .collect();
        let output = edit(config, self)?;
        // A partial import can stage a proof before its UUID entry fails.
        for (key, _) in self
            .changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            if key.kind == SecretKind::SasCredentialBinding {
                proofs.insert(*key);
            }
        }
        for key in config
            .profiles
            .iter()
            .filter_map(NamespaceProfile::sas_credential_binding_ref)
        {
            proofs.remove(&key);
        }
        Ok((output, proofs.into_iter().collect()))
    }

    #[must_use]
    pub fn restore(&self) -> bool {
        let mut changes = self
            .changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut restored = true;
        for (key, previous) in changes.drain(..).rev() {
            restored &= match previous {
                Some(secret) => self.store.set(&key, &secret).is_ok(),
                None => self.store.delete(&key).is_ok(),
            };
        }
        restored
    }
}

impl SecretStore for CredentialJournal<'_> {
    fn get(&self, key: &SecretRef) -> Result<Option<SecretString>, SecretError> {
        self.store.get(key).inspect_err(|_| {
            self.failures.fetch_add(1, Ordering::Relaxed);
        })
    }
    fn set(&self, key: &SecretRef, value: &SecretString) -> Result<(), SecretError> {
        let saved = self.get(key)?;
        self.store.set(key, value).inspect_err(|error| {
            self.failures.fetch_add(1, Ordering::Relaxed);
            if matches!(error, SecretError::HeadlessPromptUnsupported) {
                self.prompt_unsupported.store(true, Ordering::Relaxed);
            }
        })?;
        self.changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((*key, saved));
        Ok(())
    }
    fn delete(&self, key: &SecretRef) -> Result<(), SecretError> {
        let Some(saved) = self.get(key)? else {
            return Ok(());
        };
        self.store.delete(key)?;
        self.changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((*key, Some(saved)));
        Ok(())
    }
    fn backend_name(&self) -> &'static str {
        self.store.backend_name()
    }
}
