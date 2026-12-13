use sift_core::secrets::{SecretError, SecretRef, SecretStore, SecretString};

/// Use the desktop's accounts, but require an already-unlocked Linux store.
pub(crate) struct UnlockedVault;

#[cfg(not(target_os = "linux"))]
impl UnlockedVault {
    pub(crate) fn prepare_delete(&self, key: &SecretRef) -> Result<bool, SecretError> {
        self.get(key).map(|secret| secret.is_some())
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;

    use secret_service::{EncryptionType, blocking::SecretService};

    use super::{SecretError, SecretRef, SecretStore, SecretString, UnlockedVault};

    fn unavailable() -> SecretError {
        SecretError::Store("The unlocked Secret Service is unavailable.".to_owned())
    }

    fn write_error(error: &secret_service::Error) -> SecretError {
        if matches!(error, secret_service::Error::Prompt) {
            SecretError::HeadlessPromptUnsupported
        } else {
            unavailable()
        }
    }

    fn attributes(account: &str) -> HashMap<&str, &str> {
        HashMap::from([("service", "sift"), ("username", account)])
    }

    fn store<'a>() -> Result<SecretService<'a>, SecretError> {
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|address| {
            !address
                .to_str()
                .is_some_and(|address| address.starts_with("unix:") && !address.contains(';'))
        }) {
            return Err(unavailable());
        }
        SecretService::connect(EncryptionType::Dh).map_err(|_| unavailable())
    }

    impl SecretStore for UnlockedVault {
        fn get(&self, key: &SecretRef) -> Result<Option<SecretString>, SecretError> {
            let store = store()?;
            let found = store
                .search_items(attributes(&key.account()))
                .map_err(|_| unavailable())?;
            match (found.unlocked.as_slice(), found.locked.as_slice()) {
                ([item], []) => {
                    let bytes = item.get_secret().map_err(|_| unavailable())?;
                    String::from_utf8(bytes)
                        .map(SecretString::new)
                        .map(Some)
                        .map_err(|_| unavailable())
                }
                ([], []) => Ok(None),
                _ => Err(unavailable()),
            }
        }

        fn set(&self, key: &SecretRef, value: &SecretString) -> Result<(), SecretError> {
            let store = store()?;
            let account = key.account();
            let found = store
                .search_items(attributes(&account))
                .map_err(|_| unavailable())?;
            let secret = value.expose().as_bytes();
            match (found.unlocked.as_slice(), found.locked.as_slice()) {
                ([item], []) => item
                    .set_secret(secret, "text/plain")
                    .map_err(|_| unavailable()),
                ([], []) => store
                    .get_default_collection()
                    .map_err(|_| unavailable())?
                    .create_item_no_prompt(
                        &format!("sift ({account})"),
                        attributes(&account),
                        secret,
                        "application/octet-stream",
                    )
                    .map_err(|error| write_error(&error)),
                _ => Err(unavailable()),
            }
        }

        fn delete(&self, key: &SecretRef) -> Result<(), SecretError> {
            let store = store()?;
            let found = store
                .search_items(attributes(&key.account()))
                .map_err(|_| unavailable())?;
            match (found.unlocked.as_slice(), found.locked.as_slice()) {
                ([item], []) => item.delete_no_prompt().map_err(|error| write_error(&error)),
                ([], []) => Ok(()),
                _ => Err(unavailable()),
            }
        }

        fn backend_name(&self) -> &'static str {
            "Secret Service"
        }
    }
}

#[cfg(windows)]
impl SecretStore for UnlockedVault {
    fn get(&self, key: &SecretRef) -> Result<Option<SecretString>, SecretError> {
        sift_core::secrets::KeyringStore.get(key)
    }

    fn set(&self, key: &SecretRef, value: &SecretString) -> Result<(), SecretError> {
        sift_core::secrets::KeyringStore.set(key, value)
    }

    fn delete(&self, key: &SecretRef) -> Result<(), SecretError> {
        sift_core::secrets::KeyringStore.delete(key)
    }

    fn backend_name(&self) -> &'static str {
        "Windows Credential Manager"
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
impl SecretStore for UnlockedVault {
    fn get(&self, _: &SecretRef) -> Result<Option<SecretString>, SecretError> {
        Err(unsupported())
    }

    fn set(&self, _: &SecretRef, _: &SecretString) -> Result<(), SecretError> {
        Err(unsupported())
    }

    fn delete(&self, _: &SecretRef) -> Result<(), SecretError> {
        Err(unsupported())
    }

    fn backend_name(&self) -> &'static str {
        "unavailable"
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
fn unsupported() -> SecretError {
    SecretError::Store("No supported headless credential store on this platform.".to_owned())
}
