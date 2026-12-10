use std::collections::HashMap;

use sift_core::config::{AppConfig, NamespaceProfile};
use sift_core::secrets::{SecretError, SecretStoreStatus, SecretString};
use uuid::Uuid;

use crate::state::Connection;

#[derive(Debug, Clone, Copy)]
pub enum CredentialReadiness {
    Unchecked,
    Missing,
    Saved,
    SessionOnly,
    Unavailable,
}

impl CredentialReadiness {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unchecked => "Credential not checked",
            Self::Missing => "Credential missing",
            Self::Saved => "Saved credential",
            Self::SessionOnly => "Session-only credential",
            Self::Unavailable => "Credential unavailable",
        }
    }

    #[must_use]
    pub const fn available(store: &SecretStoreStatus) -> Self {
        if store.is_persistent() {
            Self::Saved
        } else {
            Self::SessionOnly
        }
    }
}

/// Results from existing credential reads and writes. A profile revision can
/// invalidate an observation; rendering these labels never reads the store.
#[derive(Debug, Default)]
pub struct CredentialObservations(HashMap<Uuid, (NamespaceProfile, CredentialReadiness)>);

impl CredentialObservations {
    #[must_use]
    pub fn readiness(&self, config: &AppConfig, id: Uuid) -> CredentialReadiness {
        self.0
            .get(&id)
            .filter(|(seen, _)| config.check_profile_connection(id, Some(seen)).is_ok())
            .map_or(CredentialReadiness::Unchecked, |(_, state)| *state)
    }

    pub fn record(&mut self, profile: &NamespaceProfile, state: CredentialReadiness) {
        self.0.insert(profile.id, (profile.clone(), state));
    }

    pub fn record_read(
        &mut self,
        profile: &NamespaceProfile,
        result: &Result<Option<SecretString>, SecretError>,
        store: &SecretStoreStatus,
    ) {
        let state = match result {
            Ok(Some(_)) => CredentialReadiness::available(store),
            Ok(None) => CredentialReadiness::Missing,
            Err(_) => CredentialReadiness::Unavailable,
        };
        self.record(profile, state);
    }

    pub fn remove(&mut self, id: Uuid) {
        self.0.remove(&id);
    }
}

pub(super) fn show_connection_status(ui: &mut egui::Ui, connection: Option<&Connection>) {
    match connection {
        Some(conn) if conn.is_connected() => {
            if let Some(path) = &conn.scope {
                ui.label(format!(
                    "Connected · Messaging only · {}: {path}",
                    path.kind()
                ));
                ui.weak("Namespace browsing, counts, and entity management are unavailable.");
            } else if let Some(info) = &conn.info {
                ui.label(format!(
                    "Connected to {} · Namespace browsing confirmed",
                    info.name
                ));
            }
        }
        Some(_) => {
            ui.label("Connecting…");
        }
        None => {
            ui.label("Not connected");
        }
    }
}
