use std::collections::HashMap;

use sift_core::config::{AppConfig, NamespaceProfile};
use sift_core::connection::DataScope;
use sift_core::secrets::{SecretError, SecretStoreStatus, SecretString};
use uuid::Uuid;

use crate::state::Connection;

#[derive(Debug, Clone, Copy)]
pub enum CredentialReadiness {
    Unchecked,
    Missing,
    VaultUnavailable,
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
            Self::VaultUnavailable => "No session credential · OS credential store unavailable",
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
pub struct CredentialObservations(HashMap<Uuid, CredentialObservation>);

#[derive(Debug)]
struct CredentialObservation {
    profile: NamespaceProfile,
    readiness: CredentialReadiness,
    sas_scope: Option<DataScope>,
}

impl CredentialObservations {
    #[must_use]
    pub fn readiness(&self, config: &AppConfig, id: Uuid) -> CredentialReadiness {
        self.current(config, id)
            .map_or(CredentialReadiness::Unchecked, |observed| {
                observed.readiness
            })
    }

    #[must_use]
    pub fn sas_scope(&self, config: &AppConfig, id: Uuid) -> Option<&DataScope> {
        self.current(config, id)?.sas_scope.as_ref()
    }

    fn current(&self, config: &AppConfig, id: Uuid) -> Option<&CredentialObservation> {
        self.0.get(&id).filter(|seen| {
            config
                .check_profile_connection(id, Some(&seen.profile))
                .is_ok()
        })
    }

    pub fn record(
        &mut self,
        profile: &NamespaceProfile,
        readiness: CredentialReadiness,
        sas_scope: Option<DataScope>,
    ) {
        self.0.insert(
            profile.id,
            CredentialObservation {
                profile: profile.clone(),
                readiness,
                sas_scope,
            },
        );
    }

    pub fn record_read(
        &mut self,
        profile: &NamespaceProfile,
        result: &Result<Option<SecretString>, SecretError>,
        store: &SecretStoreStatus,
    ) {
        let state = match result {
            Ok(Some(_)) => CredentialReadiness::available(store),
            Ok(None) if store.is_fallback() => CredentialReadiness::VaultUnavailable,
            Ok(None) => CredentialReadiness::Missing,
            Err(_) => CredentialReadiness::Unavailable,
        };
        self.record(profile, state, None);
    }

    pub fn remove(&mut self, id: Uuid) {
        self.0.remove(&id);
    }
}

pub(super) fn show_connection_status(ui: &mut egui::Ui, connection: Option<&Connection>) {
    match (connection, connection.and_then(|conn| conn.info.as_ref())) {
        (Some(conn), Some(info)) => {
            if let Some(path) = &conn.scope {
                ui.label(format!(
                    "Connected · Messaging only · {}: {path}",
                    path.kind()
                ));
                ui.weak("Namespace browsing, counts, and entity management are unavailable.");
            } else {
                ui.label("Connected · Namespace browsing confirmed");
            }
            let environment = conn
                .environment
                .map_or("No environment label", |env| env.label());
            ui.weak(format!(
                "Connected namespace: {} · {environment}",
                info.name
            ));
        }
        (Some(_), None) => {
            ui.label("Connecting…");
        }
        (None, _) => {
            ui.label("Not connected");
        }
    }
}
