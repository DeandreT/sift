//! Secret material handling: an in-memory wrapper that never prints its
//! contents, plus a [`SecretStore`] abstraction over OS-native credential
//! storage (Windows Credential Manager, macOS Keychain, Linux Secret Service).

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

use uuid::Uuid;
use zeroize::Zeroizing;

mod journal;
mod sas_binding;
pub use journal::CredentialJournal;
pub use sas_binding::{stage_sas_credential_binding, verify_scoped_sas_credential};

/// A secret value that is zeroed on drop and redacted in `Debug` output.
///
/// Deliberately does not implement `Serialize` so secret material cannot be
/// written to config files by accident.
#[derive(Clone, Default)]
pub struct SecretString(Zeroizing<String>);

impl SecretString {
    #[must_use]
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    /// Access the secret material. Keep the borrow as short-lived as possible.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self::new(value.to_owned())
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

/// What kind of secret a [`SecretRef`] points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKind {
    ConnectionString,
    SasKey,
    ClientSecret,
    SasCredentialBinding,
}

impl SecretKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::ConnectionString => "connection_string",
            Self::SasKey => "sas_key",
            Self::ClientSecret => "client_secret",
            Self::SasCredentialBinding => "sas_credential_binding",
        }
    }
}

/// Identifies one secret belonging to one namespace profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SecretRef {
    pub profile_id: Uuid,
    pub kind: SecretKind,
}

impl SecretRef {
    #[must_use]
    pub fn new(profile_id: Uuid, kind: SecretKind) -> Self {
        Self { profile_id, kind }
    }

    /// The account name used in the OS credential store.
    #[must_use]
    pub fn account(&self) -> String {
        format!("{}:{}", self.profile_id, self.kind.as_str())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("secret store error: {0}")]
    Store(String),
    #[error("the credential store operation is unavailable without a prompt")]
    HeadlessPromptUnsupported,
}

/// Persistence and startup canary-probe status of the active [`SecretStore`],
/// shown read-only in Settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretStoreStatus {
    /// OS-native credential store passed the startup canary probe and persists
    /// credentials across restarts.
    Persistent { backend: &'static str },
    /// OS-native credential store failed the startup canary probe, so Sift fell
    /// back to an in-memory session-only store.
    SessionFallback {
        attempted_backend: &'static str,
        active_backend: &'static str,
        reason: String,
    },
    /// In-memory session-only store without a keyring fallback (e.g. test fixtures).
    SessionOnly { backend: &'static str },
}

impl SecretStoreStatus {
    #[must_use]
    pub const fn active_backend(&self) -> &'static str {
        match self {
            Self::Persistent { backend } | Self::SessionOnly { backend } => backend,
            Self::SessionFallback { active_backend, .. } => active_backend,
        }
    }

    #[must_use]
    pub const fn is_persistent(&self) -> bool {
        matches!(self, Self::Persistent { .. })
    }

    #[must_use]
    pub const fn is_fallback(&self) -> bool {
        matches!(self, Self::SessionFallback { .. })
    }
}

/// Abstraction over secret persistence so the rest of the app never touches
/// key material storage directly.
pub trait SecretStore: Send + Sync {
    fn get(&self, key: &SecretRef) -> Result<Option<SecretString>, SecretError>;
    fn set(&self, key: &SecretRef, value: &SecretString) -> Result<(), SecretError>;
    fn delete(&self, key: &SecretRef) -> Result<(), SecretError>;
    /// Human-readable backend name, shown in the options dialog.
    fn backend_name(&self) -> &'static str;
    /// Persistence and canary-fallback status for read-only display in Settings.
    fn status(&self) -> SecretStoreStatus {
        SecretStoreStatus::SessionOnly {
            backend: self.backend_name(),
        }
    }
}

const KEYRING_SERVICE: &str = "sift";

/// OS-native credential storage via the `keyring` crate: Windows Credential
/// Manager (DPAPI-backed), macOS Keychain, or the Secret Service on Linux.
#[derive(Debug, Default)]
pub struct KeyringStore;

impl KeyringStore {
    fn entry(key: &SecretRef) -> Result<keyring::Entry, SecretError> {
        keyring::Entry::new(KEYRING_SERVICE, &key.account())
            .map_err(|e| SecretError::Store(e.to_string()))
    }
}

impl SecretStore for KeyringStore {
    fn get(&self, key: &SecretRef) -> Result<Option<SecretString>, SecretError> {
        match Self::entry(key)?.get_password() {
            Ok(value) => Ok(Some(SecretString::new(value))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(SecretError::Store(e.to_string())),
        }
    }

    fn set(&self, key: &SecretRef, value: &SecretString) -> Result<(), SecretError> {
        Self::entry(key)?
            .set_password(value.expose())
            .map_err(|e| SecretError::Store(e.to_string()))
    }

    fn delete(&self, key: &SecretRef) -> Result<(), SecretError> {
        match Self::entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(SecretError::Store(e.to_string())),
        }
    }

    fn backend_name(&self) -> &'static str {
        if cfg!(windows) {
            "Windows Credential Manager"
        } else if cfg!(target_os = "macos") {
            "macOS Keychain"
        } else {
            "Secret Service"
        }
    }

    fn status(&self) -> SecretStoreStatus {
        SecretStoreStatus::Persistent {
            backend: self.backend_name(),
        }
    }
}

/// Session-only fallback used when no OS credential store is available
/// (e.g. headless Linux without a D-Bus session). Secrets entered by the user
/// live only in memory and are lost on exit.
#[derive(Debug, Default)]
pub struct EphemeralStore {
    entries: Mutex<HashMap<String, SecretString>>,
    fallback: Option<(&'static str, String)>,
}

impl SecretStore for EphemeralStore {
    fn get(&self, key: &SecretRef) -> Result<Option<SecretString>, SecretError> {
        Ok(self.lock().get(&key.account()).cloned())
    }

    fn set(&self, key: &SecretRef, value: &SecretString) -> Result<(), SecretError> {
        self.lock().insert(key.account(), value.clone());
        Ok(())
    }

    fn delete(&self, key: &SecretRef) -> Result<(), SecretError> {
        self.lock().remove(&key.account());
        Ok(())
    }

    fn backend_name(&self) -> &'static str {
        "in-memory (session only)"
    }

    fn status(&self) -> SecretStoreStatus {
        match &self.fallback {
            Some((attempted_backend, reason)) => SecretStoreStatus::SessionFallback {
                attempted_backend,
                active_backend: self.backend_name(),
                reason: reason.clone(),
            },
            None => SecretStoreStatus::SessionOnly {
                backend: self.backend_name(),
            },
        }
    }
}

impl EphemeralStore {
    /// Construct an in-memory fallback that records why the OS credential store
    /// startup canary probe failed.
    #[must_use]
    pub fn with_fallback(attempted_backend: &'static str, reason: impl Into<String>) -> Self {
        let normalized = reason
            .into()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        Self {
            entries: Mutex::default(),
            fallback: Some((attempted_backend, normalized)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, SecretString>> {
        // A poisoned lock only means another thread panicked mid-insert;
        // the map itself is still usable.
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn probe_store(store: &dyn SecretStore) -> Result<(), SecretError> {
    // Separate simultaneous launches and never overwrite an existing probe account.
    let canary = SecretRef::new(Uuid::new_v4(), SecretKind::ClientSecret);
    let value = SecretString::from("sift-canary");
    let probe = store
        .set(&canary, &value)
        .and_then(|()| store.get(&canary))
        .and_then(|stored| {
            if stored.is_some_and(|stored| stored.expose() == value.expose()) {
                Ok(())
            } else {
                Err(SecretError::Store("probe read-back did not match".into()))
            }
        });
    let cleanup = store.delete(&canary);
    probe.and(cleanup)
}

/// Probe the OS credential store with a canary entry and fall back to the
/// in-memory store when it is unavailable.
#[must_use]
pub fn open_default_store() -> Box<dyn SecretStore> {
    let store = KeyringStore;
    match probe_store(&store) {
        Ok(()) => Box::new(store),
        Err(e) => {
            let reason = e.to_string();
            tracing::warn!(
                "OS credential store unavailable ({reason}); secrets will not persist across sessions"
            );
            Box::new(EphemeralStore::with_fallback(store.backend_name(), reason))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_string_debug_is_redacted() {
        let secret = SecretString::from("super-secret");
        assert_eq!(format!("{secret:?}"), "SecretString(<redacted>)");
    }

    #[test]
    fn ephemeral_store_round_trips() {
        let store = EphemeralStore::default();
        let key = SecretRef::new(Uuid::new_v4(), SecretKind::ConnectionString);

        assert!(store.get(&key).unwrap().is_none());
        store.set(&key, &SecretString::from("value")).unwrap();
        assert_eq!(store.get(&key).unwrap().unwrap().expose(), "value");
        store.delete(&key).unwrap();
        assert!(store.get(&key).unwrap().is_none());
    }

    #[test]
    fn secret_ref_account_is_stable() {
        let id = Uuid::nil();
        let key = SecretRef::new(id, SecretKind::ConnectionString);
        assert_eq!(
            key.account(),
            "00000000-0000-0000-0000-000000000000:connection_string"
        );
    }

    #[test]
    fn store_probes_use_distinct_accounts_and_clean_up_after_read_failure() {
        #[derive(Default)]
        struct ProbeFixture {
            entries: EphemeralStore,
            writes: Mutex<Vec<SecretRef>>,
        }
        impl SecretStore for ProbeFixture {
            fn get(&self, _: &SecretRef) -> Result<Option<SecretString>, SecretError> {
                Err(SecretError::Store("fixture read failure".into()))
            }
            fn set(&self, key: &SecretRef, value: &SecretString) -> Result<(), SecretError> {
                self.writes.lock().unwrap().push(*key);
                self.entries.set(key, value)
            }
            fn delete(&self, key: &SecretRef) -> Result<(), SecretError> {
                self.entries.delete(key)
            }
            fn backend_name(&self) -> &'static str {
                "probe fixture"
            }
        }

        let store = ProbeFixture::default();
        let sentinel = SecretRef::new(Uuid::nil(), SecretKind::ClientSecret);
        store.entries.set(&sentinel, &"untouched".into()).unwrap();
        assert!(probe_store(&store).is_err());
        assert!(probe_store(&store).is_err());
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 2);
        assert_ne!(writes[0], writes[1]);
        for key in writes.iter() {
            assert_eq!(key.profile_id.get_version_num(), 4);
            assert!(store.entries.get(key).unwrap().is_none());
        }
        assert_eq!(
            store.entries.get(&sentinel).unwrap().unwrap().expose(),
            "untouched"
        );
    }

    #[test]
    fn secret_store_status_distinguishes_persistent_fallback_and_session_only() {
        let persistent = KeyringStore.status();
        assert!(persistent.is_persistent());
        assert!(!persistent.is_fallback());
        assert_eq!(persistent.active_backend(), KeyringStore.backend_name());

        let session_only = EphemeralStore::default().status();
        assert!(!session_only.is_persistent());
        assert!(!session_only.is_fallback());
        assert_eq!(session_only.active_backend(), "in-memory (session only)");

        let fallback =
            EphemeralStore::with_fallback("Secret Service", "no D-Bus\nsession").status();
        assert!(!fallback.is_persistent());
        assert!(fallback.is_fallback());
        assert_eq!(
            fallback,
            SecretStoreStatus::SessionFallback {
                attempted_backend: "Secret Service",
                active_backend: "in-memory (session only)",
                reason: "no D-Bus session".into(),
            }
        );
    }
}
