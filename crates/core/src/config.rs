//! Application configuration: a versioned TOML file in the platform config
//! directory holding UI preferences and saved namespace profiles.
//!
//! Profiles never contain secret material — connection strings and keys live
//! in the [`crate::secrets::SecretStore`], keyed by profile id.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use url::Url;
use uuid::Uuid;

use crate::connection::{AzureCloud, DataScope, TransportType};
use crate::secrets::{SecretKind, SecretRef};
use crate::theme::{
    CustomTheme, DEFAULT_DARK_THEME_ID, DEFAULT_LIGHT_THEME_ID, ThemeMode, ThemeResolution,
    resolve_theme_for_mode,
};

const QUALIFIER: &str = "com";
const ORGANIZATION: &str = "DeandreT";
const APPLICATION: &str = "sift";
const CONFIG_FILE: &str = "config.toml";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("could not determine the platform configuration directory")]
    NoConfigDir,
    #[error("SIFT_CONFIG_DIR must be an absolute directory path; received {0}")]
    InvalidConfigDir(PathBuf),
    #[error("failed to read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path} is not valid configuration{location}")]
    Parse { path: PathBuf, location: String },
    #[error("failed to serialize configuration: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error(transparent)]
    TriageView(#[from] TriageViewError),
    #[error(transparent)]
    Theme(#[from] crate::theme::ThemeError),
    #[error("Another Sift process is saving configuration. Try again.")]
    Busy,
    #[error("This saved profile changed in another Sift process. Review it before connecting.")]
    ProfileChanged,
    #[error("Could not store the profile's secret: {0}")]
    ProfileSecret(#[from] crate::secrets::SecretError),
    #[error(
        "{path} uses unsupported configuration schema {version}; this Sift version supports schema {supported}. Keep this file and use a compatible Sift version"
    )]
    UnsupportedVersion {
        path: PathBuf,
        version: u32,
        supported: u32,
    },
}

/// How the user authenticates a namespace profile.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthMethod {
    /// SAS connection string, stored in the secret store under
    /// [`crate::secrets::SecretKind::ConnectionString`].
    ConnectionString,
    /// Microsoft Entra ID through the signed-in Azure CLI account.
    AzureAd {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tenant_id: Option<String>,
    },
    ServicePrincipal {
        tenant_id: Uuid,
        client_id: Uuid,
    },
}

impl AuthMethod {
    pub const fn secret_kind(&self) -> Option<SecretKind> {
        match self {
            Self::ConnectionString => Some(SecretKind::ConnectionString),
            Self::ServicePrincipal { .. } => Some(SecretKind::ClientSecret),
            Self::AzureAd { .. } => None,
        }
    }
}

/// An explicit environment label for a saved profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileEnvironment {
    Prod,
    Staging,
    Dev,
}

impl ProfileEnvironment {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Prod => "Prod",
            Self::Staging => "Staging",
            Self::Dev => "Dev",
        }
    }
}

/// Sort order shared by dashboard and loaded-message tables.
#[derive(
    Debug, Clone, Copy, Hash, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    #[default]
    Ascending,
    Descending,
}

impl SortDirection {
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Ascending => Self::Descending,
            Self::Descending => Self::Ascending,
        }
    }
}

/// Stable column identifiers for the loaded-message table.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageColumn {
    Sequence,
    State,
    MessageId,
    Subject,
    Enqueued,
    Size,
    Deliveries,
    DeadLetterReason,
    SessionId,
    CorrelationId,
    ContentType,
    ExpiresAt,
    ScheduledEnqueueTime,
}

impl MessageColumn {
    /// Display order of all message table columns.
    pub const ALL: [Self; 13] = [
        Self::Sequence,
        Self::State,
        Self::MessageId,
        Self::Subject,
        Self::Enqueued,
        Self::Size,
        Self::Deliveries,
        Self::DeadLetterReason,
        Self::SessionId,
        Self::CorrelationId,
        Self::ContentType,
        Self::ExpiresAt,
        Self::ScheduledEnqueueTime,
    ];

    /// Columns hidden by default to keep the initial grid compact; users opt in
    /// via the Columns menu and saved triage views persist them in `shown`.
    #[must_use]
    pub const fn is_opt_in(self) -> bool {
        matches!(
            self,
            Self::SessionId
                | Self::CorrelationId
                | Self::ContentType
                | Self::ExpiresAt
                | Self::ScheduledEnqueueTime
        )
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sequence => "Seq",
            Self::State => "State",
            Self::MessageId => "Message id",
            Self::Subject => "Subject",
            Self::Enqueued => "Enqueued (UTC)",
            Self::Size => "Size",
            Self::Deliveries => "Dlv",
            Self::DeadLetterReason => "DLQ reason",
            Self::SessionId => "Session id",
            Self::CorrelationId => "Correlation id",
            Self::ContentType => "Content type",
            Self::ExpiresAt => "Expires (UTC)",
            Self::ScheduledEnqueueTime => "Scheduled (UTC)",
        }
    }

    /// Natural first-click sort direction for this column.
    #[must_use]
    pub const fn default_sort_direction(self) -> SortDirection {
        match self {
            Self::Enqueued | Self::Size | Self::Deliveries => SortDirection::Descending,
            Self::Sequence
            | Self::State
            | Self::MessageId
            | Self::Subject
            | Self::DeadLetterReason
            | Self::SessionId
            | Self::CorrelationId
            | Self::ContentType
            | Self::ExpiresAt
            | Self::ScheduledEnqueueTime => SortDirection::Ascending,
        }
    }
}

/// Active sort column and direction for the loaded-message table.
#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MessageSort {
    pub column: MessageColumn,
    #[serde(default)]
    pub direction: SortDirection,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde's skip_serializing_if passes &T
fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct MessageTableSettings {
    pub hidden: Vec<MessageColumn>,
    /// Opt-in columns explicitly enabled by the user. Keeping opt-in visibility
    /// separate from `hidden` preserves compact layouts when loading existing
    /// schema v1 triage views.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shown: Vec<MessageColumn>,
    pub query: String,
    /// `None` searches all columns, including hidden columns.
    pub scope: Option<MessageColumn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<MessageSort>,
    /// Also search bounded decoded body text for plain-text queries.
    #[serde(default, skip_serializing_if = "is_false")]
    pub search_body: bool,
}

impl MessageTableSettings {
    #[must_use]
    pub fn is_column_visible(&self, column: MessageColumn) -> bool {
        if column.is_opt_in() {
            self.shown.contains(&column) && !self.hidden.contains(&column)
        } else {
            !self.hidden.contains(&column)
        }
    }

    pub fn set_column_visible(&mut self, column: MessageColumn, visible: bool) {
        if column.is_opt_in() {
            self.hidden.retain(|col| *col != column);
            if visible {
                if !self.shown.contains(&column) {
                    self.shown.push(column);
                }
            } else {
                self.shown.retain(|col| *col != column);
            }
        } else {
            self.shown.retain(|col| *col != column);
            if visible {
                self.hidden.retain(|col| *col != column);
            } else if !self.hidden.contains(&column) {
                self.hidden.push(column);
            }
        }
    }

    pub fn show_all_columns(&mut self, available: &[MessageColumn]) {
        self.hidden.clear();
        for &column in available {
            if column.is_opt_in() && !self.shown.contains(&column) {
                self.shown.push(column);
            }
        }
    }

    pub fn reset_columns(&mut self) {
        self.hidden.clear();
        self.shown.clear();
    }

    #[must_use]
    pub fn same_columns(&self, other: &Self) -> bool {
        MessageColumn::ALL
            .into_iter()
            .all(|col| self.is_column_visible(col) == other.is_column_visible(col))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TriageViewSettings {
    pub table: MessageTableSettings,
    pub peek_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TriageView {
    pub id: Uuid,
    pub name: String,
    pub settings: TriageViewSettings,
}

#[derive(Debug, Clone)]
pub enum TriageViewEdit {
    Save {
        name: String,
        settings: TriageViewSettings,
    },
    Update {
        id: Uuid,
        settings: TriageViewSettings,
    },
    Rename {
        id: Uuid,
        name: String,
    },
    Delete(Uuid),
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum TriageViewError {
    #[error("Enter a name for this triage view.")]
    EmptyName,
    #[error("A triage view with that name already exists in this profile.")]
    DuplicateName,
    #[error("This triage view no longer exists in this profile.")]
    MissingView,
    #[error("This connection profile is no longer saved.")]
    MissingProfile,
}

impl TriageView {
    /// Validate a name against this profile's list, excluding the view being renamed.
    pub fn validate_name(
        views: &[Self],
        id: Option<Uuid>,
        name: &str,
    ) -> Result<(), TriageViewError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(TriageViewError::EmptyName);
        }
        let folded = name.to_lowercase();
        if views
            .iter()
            .any(|view| Some(view.id) != id && view.name.to_lowercase() == folded)
        {
            return Err(TriageViewError::DuplicateName);
        }
        Ok(())
    }
}

/// A saved namespace connection, minus its secret material.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NamespaceProfile {
    pub id: Uuid,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<ProfileEnvironment>,
    /// Endpoint for display purposes; the authoritative endpoint comes from
    /// the stored connection string at connect time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<Url>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub management_endpoint: Option<Url>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cloud: Option<AzureCloud>,
    /// Entra only. SAS scopes are always derived from the saved credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_scope: Option<DataScope>,
    /// A bare SAS `EntityPath` does not distinguish a queue from a topic.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sas_entity_is_topic: bool,
    /// An intentionally saved SAS write scope, verified against a vault proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sas_credential_scope: Option<DataScope>,
    /// A named session to briefly open when checking scoped receive access.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_session_id: Option<String>,
    #[serde(default)]
    pub transport: TransportType,
    /// Connect to this namespace automatically when the app starts.
    #[serde(default)]
    pub auto_connect: bool,
    pub auth: AuthMethod,
    /// Identify changes to the external credential without storing any secret material.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credential_revision: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    triage_views: Vec<TriageView>,
}

impl NamespaceProfile {
    #[must_use]
    pub fn new_connection_string(name: String) -> Self {
        Self {
            id: Uuid::new_v4(),
            name,
            environment: None,
            endpoint: None,
            management_endpoint: None,
            cloud: None,
            data_scope: None,
            sas_entity_is_topic: false,
            sas_credential_scope: None,
            scope_session_id: None,
            transport: TransportType::default(),
            auto_connect: false,
            auth: AuthMethod::ConnectionString,
            credential_revision: None,
            triage_views: Vec::new(),
        }
    }

    #[must_use]
    pub fn triage_views(&self) -> &[TriageView] {
        &self.triage_views
    }

    /// Opaque change marker for local profile binding checks, not a credential.
    pub const fn credential_revision(&self) -> Option<Uuid> {
        self.credential_revision
    }

    pub fn mark_credential_changed(&mut self) {
        self.credential_revision = Some(Uuid::new_v4());
    }

    pub fn secret_ref(&self) -> Option<SecretRef> {
        let kind = self.auth.secret_kind()?;
        // If persisting the TOML fails, an older profile must never use a
        // replacement client secret intended for another tenant or cloud.
        let id = if kind == SecretKind::ClientSecret {
            self.credential_revision?
        } else {
            self.id
        };
        Some(SecretRef::new(id, kind))
    }

    #[must_use]
    pub fn sas_credential_binding_ref(&self) -> Option<SecretRef> {
        if self.auth != AuthMethod::ConnectionString || self.sas_credential_scope.is_none() {
            return None;
        }
        Some(SecretRef::new(
            self.credential_revision?,
            SecretKind::SasCredentialBinding,
        ))
    }

    pub fn validate_scope_session(&self, scope: Option<&DataScope>) -> Result<(), String> {
        let Some(id) = &self.scope_session_id else {
            return Ok(());
        };
        if !matches!(
            scope,
            Some(DataScope::Queue { .. } | DataScope::Subscription { .. })
        ) {
            return Err(
                "A connection-check session ID requires a scoped queue or subscription.".into(),
            );
        }
        if id.trim().is_empty() || id.chars().count() > 128 || id.chars().any(char::is_control) {
            return Err(
                "Enter a session ID of at most 128 characters, without control characters.".into(),
            );
        }
        Ok(())
    }

    /// Apply an edit to this profile and return the saved view's identity.
    pub fn edit_triage_view(
        &mut self,
        edit: TriageViewEdit,
    ) -> Result<Option<Uuid>, TriageViewError> {
        let id = match edit {
            TriageViewEdit::Save { name, settings } => {
                TriageView::validate_name(&self.triage_views, None, &name)?;
                let id = Uuid::new_v4();
                self.triage_views.push(TriageView {
                    id,
                    name: name.trim().to_owned(),
                    settings,
                });
                id
            }
            TriageViewEdit::Update { id, settings } => {
                self.triage_view_mut(id)?.settings = settings;
                id
            }
            TriageViewEdit::Rename { id, name } => {
                TriageView::validate_name(&self.triage_views, Some(id), &name)?;
                name.trim().clone_into(&mut self.triage_view_mut(id)?.name);
                id
            }
            TriageViewEdit::Delete(id) => {
                let position = self
                    .triage_views
                    .iter()
                    .position(|view| view.id == id)
                    .ok_or(TriageViewError::MissingView)?;
                self.triage_views.remove(position);
                return Ok(None);
            }
        };
        Ok(Some(id))
    }

    fn triage_view_mut(&mut self, id: Uuid) -> Result<&mut TriageView, TriageViewError> {
        self.triage_views
            .iter_mut()
            .find(|view| view.id == id)
            .ok_or(TriageViewError::MissingView)
    }

    fn same_connection(&self, other: &Self) -> bool {
        self.id == other.id
            && self.name == other.name
            && self.environment == other.environment
            && self.endpoint == other.endpoint
            && self.management_endpoint == other.management_endpoint
            && self.cloud == other.cloud
            && self.data_scope == other.data_scope
            && self.sas_entity_is_topic == other.sas_entity_is_topic
            && self.sas_credential_scope == other.sas_credential_scope
            && self.scope_session_id == other.scope_session_id
            && self.transport == other.transport
            && self.auto_connect == other.auto_connect
            && self.auth == other.auth
            && self.credential_revision == other.credential_revision
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

fn default_dark_theme_id() -> String {
    DEFAULT_DARK_THEME_ID.to_owned()
}

fn default_light_theme_id() -> String {
    DEFAULT_LIGHT_THEME_ID.to_owned()
}

fn is_default_dark_theme_id(id: &str) -> bool {
    id == DEFAULT_DARK_THEME_ID
}

fn is_default_light_theme_id(id: &str) -> bool {
    id == DEFAULT_LIGHT_THEME_ID
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub theme: ThemePreference,
    /// Preset or custom theme ID used when resolved appearance is dark
    /// (`theme = "dark"` or `theme = "system"` with dark OS).
    #[serde(
        default = "default_dark_theme_id",
        skip_serializing_if = "is_default_dark_theme_id"
    )]
    pub dark_theme: String,
    /// Preset or custom theme ID used when resolved appearance is light
    /// (`theme = "light"` or `theme = "system"` with light OS).
    #[serde(
        default = "default_light_theme_id",
        skip_serializing_if = "is_default_light_theme_id"
    )]
    pub light_theme: String,
    /// Messages fetched per peek page.
    pub peek_batch: u32,
    /// Require typing the entity name to confirm deletes/purges.
    pub confirm_delete_typed_name: bool,
}

impl UiConfig {
    pub const MIN_PEEK_BATCH: u32 = 1;
    pub const MAX_PEEK_BATCH: u32 = 1000;

    /// Return the configured preset ID for `mode`.
    #[must_use]
    pub fn theme_id_for(&self, mode: ThemeMode) -> &str {
        match mode {
            ThemeMode::Dark => &self.dark_theme,
            ThemeMode::Light => &self.light_theme,
        }
    }

    /// Update the configured preset ID for `mode`.
    pub fn set_theme_id_for(&mut self, mode: ThemeMode, id: String) {
        match mode {
            ThemeMode::Dark => self.dark_theme = id,
            ThemeMode::Light => self.light_theme = id,
        }
    }

    /// Resolve the effective polarity given the OS dark-mode state.
    #[must_use]
    pub const fn resolved_mode(&self, system_is_dark: bool) -> ThemeMode {
        match self.theme {
            ThemePreference::Dark => ThemeMode::Dark,
            ThemePreference::Light => ThemeMode::Light,
            ThemePreference::System => {
                if system_is_dark {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                }
            }
        }
    }

    /// Clamp a loaded or hand-edited `peek_batch` into the supported range.
    #[must_use]
    pub fn clamped_peek_batch(&self) -> u32 {
        self.peek_batch
            .clamp(Self::MIN_PEEK_BATCH, Self::MAX_PEEK_BATCH)
    }

    /// Validate user-entered UI settings bounds.
    pub fn validate(&self) -> Result<(), String> {
        if !(Self::MIN_PEEK_BATCH..=Self::MAX_PEEK_BATCH).contains(&self.peek_batch) {
            return Err(format!(
                "Default peek batch must be between {} and {}.",
                Self::MIN_PEEK_BATCH,
                Self::MAX_PEEK_BATCH
            ));
        }
        Ok(())
    }
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: ThemePreference::default(),
            dark_theme: default_dark_theme_id(),
            light_theme: default_light_theme_id(),
            peek_batch: 100,
            confirm_delete_typed_name: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RetryConfig {
    pub count: u32,
    pub backoff_ms: u64,
}

impl RetryConfig {
    pub const MIN_COUNT: u32 = 0;
    pub const MAX_COUNT: u32 = 10;
    pub const MIN_BACKOFF_MS: u64 = 50;
    pub const MAX_BACKOFF_MS: u64 = 30_000;

    /// Clamp hand-edited retry settings into safe runtime bounds.
    #[must_use]
    pub fn clamped(self) -> Self {
        Self {
            count: self.count.clamp(Self::MIN_COUNT, Self::MAX_COUNT),
            backoff_ms: self
                .backoff_ms
                .clamp(Self::MIN_BACKOFF_MS, Self::MAX_BACKOFF_MS),
        }
    }

    /// Validate user-entered retry settings bounds.
    pub fn validate(&self) -> Result<(), String> {
        if !(Self::MIN_COUNT..=Self::MAX_COUNT).contains(&self.count) {
            return Err(format!(
                "Retry count must be between {} and {}.",
                Self::MIN_COUNT,
                Self::MAX_COUNT
            ));
        }
        if !(Self::MIN_BACKOFF_MS..=Self::MAX_BACKOFF_MS).contains(&self.backoff_ms) {
            return Err(format!(
                "Retry backoff must be between {} and {} ms.",
                Self::MIN_BACKOFF_MS,
                Self::MAX_BACKOFF_MS
            ));
        }
        Ok(())
    }
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            count: 3,
            backoff_ms: 500,
        }
    }
}

/// Root of `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub schema_version: u32,
    pub ui: UiConfig,
    pub retry: RetryConfig,
    pub profiles: Vec<NamespaceProfile>,
    /// Desktop tree order, independent of the saved profile list and startup order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connection_order: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_themes: Vec<CustomTheme>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: Self::SCHEMA_VERSION,
            ui: UiConfig::default(),
            retry: RetryConfig::default(),
            profiles: Vec::new(),
            connection_order: Vec::new(),
            custom_themes: Vec::new(),
        }
    }
}

impl AppConfig {
    pub const SCHEMA_VERSION: u32 = 1;

    /// Resolve the active theme given the OS dark-mode state, falling back safely
    /// if the configured preset ID is unknown or mismatches its polarity.
    #[must_use]
    pub fn resolve_theme(&self, system_is_dark: bool) -> ThemeResolution {
        let mode = self.ui.resolved_mode(system_is_dark);
        resolve_theme_for_mode(mode, self.ui.theme_id_for(mode), &self.custom_themes)
    }

    /// Platform path of `config.toml`
    /// (e.g. `%APPDATA%\DeandreT\sift\config\config.toml` on Windows,
    /// `~/.config/sift/config.toml` on Linux).
    pub fn default_path() -> Result<PathBuf, ConfigError> {
        if let Some(directory) = std::env::var_os("SIFT_CONFIG_DIR") {
            return overridden_config_path(Path::new(&directory));
        }
        let dirs = directories::ProjectDirs::from(QUALIFIER, ORGANIZATION, APPLICATION)
            .ok_or(ConfigError::NoConfigDir)?;
        Ok(dirs.config_dir().join(CONFIG_FILE))
    }

    /// Load from the default path; a missing file yields the default config.
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from(&Self::default_path()?)
    }

    pub fn load_from(path: &Path) -> Result<Self, ConfigError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(source) => {
                return Err(ConfigError::Io {
                    path: path.to_owned(),
                    source,
                });
            }
        };
        parse_config(&text, path)
    }

    /// Read external credential material under the same lock used to edit
    /// profiles and rotate their credentials. The callback must not edit config.
    pub fn with_locked_snapshot<T>(read: impl FnOnce(&Self) -> T) -> Result<T, ConfigError> {
        let path = Self::default_path()?;
        let _lock = match File::open(config_lock_path(&path)) {
            Ok(lock) => match lock.try_lock_shared() {
                Ok(()) => lock,
                Err(TryLockError::WouldBlock) => return Err(ConfigError::Busy),
                Err(TryLockError::Error(source)) => return Err(ConfigError::Io { path, source }),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => lock_config(&path)?,
            Err(source) => return Err(ConfigError::Io { path, source }),
        };
        Ok(read(&Self::load_from(&path)?))
    }

    /// Save to the default path.
    pub fn save(&self) -> Result<(), ConfigError> {
        self.save_to(&Self::default_path()?)
    }

    /// Atomic save: write to a temp file in the target directory, then rename
    /// over the destination so a crash can never leave a half-written config.
    pub fn save_to(&self, path: &Path) -> Result<(), ConfigError> {
        require_schema(self.schema_version, path)?;
        let _lock = lock_config(path)?;
        // Never overwrite a config that this version could not load.
        Self::load_from(path)?;
        self.write_to(path)
    }

    /// Edit the latest saved configuration atomically, returning the saved
    /// snapshot and the edit's result. An unsuccessful edit leaves the file alone.
    pub fn update<T, E: From<ConfigError>>(
        edit: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<(Self, T), E> {
        Self::update_at(&Self::default_path()?, edit)
    }

    /// Edit the latest saved configuration at `path` atomically.
    pub fn update_at<T, E: From<ConfigError>>(
        path: &Path,
        edit: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<(Self, T), E> {
        Self::update_locked(path, edit, |error| error, Ok)
    }

    /// Restore side effects of a failed edit before another editor can acquire
    /// the configuration lock. Failures before the edit do not need rollback.
    /// Cleanup runs only after a successful save and before releasing the lock.
    pub fn update_with_rollback<T, U, E: From<ConfigError>>(
        edit: impl FnOnce(&mut Self) -> Result<T, E>,
        rollback: impl FnOnce(E) -> E,
        after_commit: impl FnOnce(T) -> Result<U, E>,
    ) -> Result<(Self, U), E> {
        Self::update_locked(&Self::default_path()?, edit, rollback, after_commit)
    }

    /// Run cleanup after configuration is committed, while still holding the
    /// same lock. A cleanup error cannot undo the already committed config.
    pub fn update_then<T, U, E: From<ConfigError>>(
        edit: impl FnOnce(&mut Self) -> Result<T, E>,
        after_commit: impl FnOnce(T) -> Result<U, E>,
    ) -> Result<(Self, U), E> {
        Self::update_locked(&Self::default_path()?, edit, |error| error, after_commit)
    }

    /// Path-specific form of `update_with_rollback`.
    pub(crate) fn update_locked<T, U, E: From<ConfigError>>(
        path: &Path,
        edit: impl FnOnce(&mut Self) -> Result<T, E>,
        rollback: impl FnOnce(E) -> E,
        after_commit: impl FnOnce(T) -> Result<U, E>,
    ) -> Result<(Self, U), E> {
        let _lock = lock_config(path)?;
        let mut config = Self::load_from(path)?;
        let result = (|| {
            let result = edit(&mut config)?;
            require_schema(config.schema_version, path)?;
            config.write_to(path)?;
            Ok(result)
        })()
        .map_err(rollback)?;
        Ok((config, after_commit(result)?))
    }

    fn write_to(&self, path: &Path) -> Result<(), ConfigError> {
        let io_err = |source| ConfigError::Io {
            path: path.to_owned(),
            source,
        };
        let text = toml::to_string_pretty(self)?;
        let mut tmp = tempfile::NamedTempFile::new_in(config_dir(path)).map_err(io_err)?;
        tmp.write_all(text.as_bytes()).map_err(io_err)?;
        tmp.persist(path).map_err(|e| io_err(e.error)).map(|_| ())
    }

    pub fn profile(&self, id: Uuid) -> Option<&NamespaceProfile> {
        self.profiles.iter().find(|p| p.id == id)
    }

    pub fn profile_mut(&mut self, id: Uuid) -> Option<&mut NamespaceProfile> {
        self.profiles.iter_mut().find(|p| p.id == id)
    }

    /// Insert or replace a profile by id.
    pub fn upsert_profile(&mut self, profile: NamespaceProfile) {
        match self.profiles.iter_mut().find(|p| p.id == profile.id) {
            Some(existing) => *existing = profile,
            None => self.profiles.push(profile),
        }
    }

    /// Save connection details if the profile still matches the information
    /// the editor started with. Changes to triage views are kept independently.
    pub fn save_profile_connection(
        &mut self,
        mut profile: NamespaceProfile,
        previous: Option<&NamespaceProfile>,
    ) -> Result<(), ConfigError> {
        self.check_profile_connection(profile.id, previous)?;
        if let Some(existing) = self.profile_mut(profile.id) {
            profile.triage_views = std::mem::take(&mut existing.triage_views);
            *existing = profile;
        } else {
            profile.triage_views.clear();
            self.profiles.push(profile);
        }
        Ok(())
    }

    pub fn check_profile_connection(
        &self,
        id: Uuid,
        previous: Option<&NamespaceProfile>,
    ) -> Result<(), ConfigError> {
        match (self.profile(id), previous) {
            (Some(saved), Some(previous)) if saved.same_connection(previous) => Ok(()),
            (None, None) => Ok(()),
            _ => Err(ConfigError::ProfileChanged),
        }
    }

    pub fn remove_profile(&mut self, id: Uuid) {
        self.profiles.retain(|p| p.id != id);
        self.connection_order.retain(|profile| *profile != id);
    }
}

fn config_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn config_lock_path(path: &Path) -> PathBuf {
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    lock_path.into()
}

fn lock_config(path: &Path) -> Result<File, ConfigError> {
    let io_err = |source| ConfigError::Io {
        path: path.to_owned(),
        source,
    };
    std::fs::create_dir_all(config_dir(path)).map_err(io_err)?;
    // Lock a separate file: the config inode itself is replaced atomically.
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(config_lock_path(path))
        .map_err(io_err)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(ConfigError::Busy),
        Err(TryLockError::Error(error)) => Err(io_err(error)),
    }
}

fn parse_config(text: &str, path: &Path) -> Result<AppConfig, ConfigError> {
    validate_schema(text, path)?;
    toml::from_str(text).map_err(|source| parse_error(text, path, &source))
}

fn parse_error(text: &str, path: &Path, source: &toml::de::Error) -> ConfigError {
    // TOML errors can include the input document and rejected values. Keep
    // only the location so a malformed config isn't copied to logs.
    let location = source
        .span()
        .and_then(|span| text.as_bytes().get(..span.start))
        .map_or_else(String::new, |prefix| {
            let line = prefix.split(|&byte| byte == b'\n').count();
            format!(" at line {line}")
        });
    ConfigError::Parse {
        path: path.to_owned(),
        location,
    }
}

fn overridden_config_path(directory: &Path) -> Result<PathBuf, ConfigError> {
    if !directory.is_absolute() {
        return Err(ConfigError::InvalidConfigDir(directory.to_owned()));
    }
    Ok(directory.join(CONFIG_FILE))
}

fn require_schema(version: u32, path: &Path) -> Result<(), ConfigError> {
    if version != AppConfig::SCHEMA_VERSION {
        return Err(ConfigError::UnsupportedVersion {
            path: path.to_owned(),
            version,
            supported: AppConfig::SCHEMA_VERSION,
        });
    }
    Ok(())
}

fn validate_schema(text: &str, path: &Path) -> Result<(), ConfigError> {
    #[derive(serde::Deserialize)]
    struct Schema {
        // Configs from the first preview may omit the version marker.
        #[serde(default = "current_schema")]
        schema_version: u32,
    }

    fn current_schema() -> u32 {
        AppConfig::SCHEMA_VERSION
    }

    let schema: Schema = toml::from_str(text).map_err(|source| parse_error(text, path, &source))?;
    require_schema(schema.schema_version, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sensible() {
        let config = AppConfig::default();
        assert_eq!(config.schema_version, 1);
        assert_eq!(config.ui.peek_batch, 100);
        assert!(config.ui.confirm_delete_typed_name);
        assert_eq!(config.profiles.len(), 0);
    }

    #[test]
    fn failed_edit_rolls_back_before_releasing_the_config_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        AppConfig::default().save_to(&path).unwrap();
        let original = std::fs::read(&path).unwrap();
        let mut rolled_back = false;
        let result = AppConfig::update_locked(
            &path,
            |config| {
                config.schema_version += 1;
                Ok(())
            },
            |error: ConfigError| {
                assert!(matches!(lock_config(&path), Err(ConfigError::Busy)));
                rolled_back = true;
                error
            },
            |()| -> Result<(), ConfigError> { panic!("a failed edit cannot run cleanup") },
        );
        assert!(matches!(
            result,
            Err(ConfigError::UnsupportedVersion { .. })
        ));
        assert!(rolled_back);
        assert!(lock_config(&path).is_ok());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn post_commit_cleanup_holds_the_config_lock_and_cannot_roll_back_the_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let mut config = AppConfig::default();
        let profile = NamespaceProfile::new_connection_string("remove me".into());
        config.upsert_profile(profile.clone());
        config.save_to(&path).unwrap();

        let result: Result<(_, ()), ConfigError> = AppConfig::update_locked(
            &path,
            |config| {
                config.remove_profile(profile.id);
                Ok(())
            },
            |_| panic!("post-commit errors do not roll back"),
            |()| {
                assert!(matches!(lock_config(&path), Err(ConfigError::Busy)));
                assert_eq!(AppConfig::load_from(&path).unwrap().profiles.len(), 0);
                Err(ConfigError::Busy)
            },
        );
        assert!(matches!(result, Err(ConfigError::Busy)));
        assert_eq!(AppConfig::load_from(&path).unwrap().profiles.len(), 0);
    }

    #[test]
    fn round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut config = AppConfig::default();
        let mut profile = NamespaceProfile::new_connection_string("prod-orders".into());
        profile.endpoint = Some(Url::parse("sb://orders.servicebus.windows.net/").unwrap());
        config.upsert_profile(profile.clone());

        config.save_to(&path).unwrap();
        let loaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(loaded, config);
        assert_eq!(loaded.profile(profile.id), Some(&profile));
    }

    #[test]
    fn saved_triage_views_round_trip_and_are_isolated_by_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut first = NamespaceProfile::new_connection_string("orders east".into());
        let mut second = NamespaceProfile::new_connection_string("orders west".into());
        let settings = TriageViewSettings {
            table: MessageTableSettings {
                hidden: vec![MessageColumn::Size, MessageColumn::Enqueued],
                query: "Priority".into(),
                scope: Some(MessageColumn::Subject),
                ..MessageTableSettings::default()
            },
            peek_count: 37,
        };
        let save = |settings| TriageViewEdit::Save {
            name: "Orders".into(),
            settings,
        };
        let first_id = first
            .edit_triage_view(save(settings.clone()))
            .unwrap()
            .unwrap();
        let west_settings = TriageViewSettings {
            table: MessageTableSettings {
                query: "retry".into(),
                ..MessageTableSettings::default()
            },
            peek_count: 12,
        };
        let second_id = second
            .edit_triage_view(save(west_settings.clone()))
            .unwrap()
            .unwrap();

        assert_ne!(first_id, second_id);
        assert_eq!(
            second.edit_triage_view(TriageViewEdit::Delete(first_id)),
            Err(TriageViewError::MissingView),
        );
        let mut config = AppConfig::default();
        config.upsert_profile(first.clone());
        config.upsert_profile(second.clone());
        config.save_to(&path).unwrap();
        let loaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(loaded, config);
        assert_eq!(
            loaded.profile(first.id).unwrap().triage_views()[0].settings,
            settings
        );
        assert_eq!(
            loaded.profile(second.id).unwrap().triage_views()[0].settings,
            west_settings
        );
    }

    #[test]
    fn saved_triage_view_names_and_edits_preserve_identity() {
        let mut profile = NamespaceProfile::new_connection_string("orders".into());
        let settings = TriageViewSettings {
            table: MessageTableSettings::default(),
            peek_count: 30,
        };
        let save = |name: &str| TriageViewEdit::Save {
            name: name.into(),
            settings: settings.clone(),
        };
        let id = profile
            .edit_triage_view(save("  Orders  "))
            .unwrap()
            .unwrap();
        assert_eq!(profile.triage_views()[0].name, "Orders");
        assert_eq!(
            profile.edit_triage_view(save(" orders ")),
            Err(TriageViewError::DuplicateName)
        );
        assert_eq!(
            profile.edit_triage_view(save("  ")),
            Err(TriageViewError::EmptyName)
        );

        let updated = TriageViewSettings {
            peek_count: 84,
            ..settings.clone()
        };
        assert_eq!(
            profile.edit_triage_view(TriageViewEdit::Update {
                id,
                settings: updated.clone()
            }),
            Ok(Some(id)),
        );
        assert_eq!(
            profile.edit_triage_view(TriageViewEdit::Rename {
                id,
                name: "Alerts".into()
            }),
            Ok(Some(id)),
        );
        assert_eq!(
            profile.triage_views(),
            &[TriageView {
                id,
                name: "Alerts".into(),
                settings: updated
            }]
        );
        assert_eq!(
            profile.edit_triage_view(TriageViewEdit::Delete(id)),
            Ok(None)
        );
        assert_eq!(profile.triage_views(), []);
    }

    #[test]
    fn saved_triage_view_updates_do_not_overwrite_other_writers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = AppConfig::default();
        let east = NamespaceProfile::new_connection_string("East".into());
        let west = NamespaceProfile::new_connection_string("West".into());
        config.upsert_profile(east.clone());
        config.upsert_profile(west.clone());
        config.save_to(&path).unwrap();

        let simultaneous = std::sync::Barrier::new(2);
        let save = |id| {
            AppConfig::update_at(&path, |latest| -> Result<_, ConfigError> {
                Ok(latest
                    .profile_mut(id)
                    .unwrap()
                    .edit_triage_view(TriageViewEdit::Save {
                        name: "Orders".into(),
                        settings: TriageViewSettings {
                            table: MessageTableSettings::default(),
                            peek_count: 30,
                        },
                    })?)
            })
            .map(|(_, id)| id.unwrap())
        };
        let (east_view, west_view) = std::thread::scope(|scope| {
            let east = scope.spawn(|| {
                simultaneous.wait();
                save(east.id)
            });
            let west = scope.spawn(|| {
                simultaneous.wait();
                save(west.id)
            });
            (east.join().unwrap(), west.join().unwrap())
        });
        let retry = |result, id| {
            match result {
                Err(ConfigError::Busy) => save(id),
                other => other,
            }
            .unwrap()
        };
        let east_view = retry(east_view, east.id);
        let west_view = retry(west_view, west.id);

        let mut stale_east = east.clone();
        stale_east.name = "Renamed East connection".into();
        AppConfig::update_at(&path, |latest| -> Result<_, ConfigError> {
            latest.save_profile_connection(stale_east.clone(), Some(&east))?;
            let east = latest.profile_mut(stale_east.id).unwrap();
            east.edit_triage_view(TriageViewEdit::Update {
                id: east_view,
                settings: TriageViewSettings {
                    table: MessageTableSettings::default(),
                    peek_count: 45,
                },
            })?;
            east.edit_triage_view(TriageViewEdit::Rename {
                id: east_view,
                name: "Priority".into(),
            })?;
            Ok(())
        })
        .unwrap();
        let saved = AppConfig::load_from(&path).unwrap();
        let east = saved.profile(stale_east.id).unwrap();
        assert_eq!(east.name, "Renamed East connection");
        assert_eq!(east.triage_views()[0].name, "Priority");
        assert_eq!(east.triage_views()[0].settings.peek_count, 45);
        assert_eq!(
            saved.profile(west.id).unwrap().triage_views()[0].id,
            west_view
        );

        AppConfig::update_at(&path, |latest| -> Result<_, ConfigError> {
            Ok(latest
                .profile_mut(stale_east.id)
                .unwrap()
                .edit_triage_view(TriageViewEdit::Delete(east_view))?)
        })
        .unwrap();
        let saved = AppConfig::load_from(&path).unwrap();
        assert_eq!(saved.profile(stale_east.id).unwrap().triage_views(), []);
        assert_eq!(
            saved.profile(west.id).unwrap().triage_views()[0].id,
            west_view
        );
    }

    #[test]
    fn stale_connection_cannot_clear_a_production_marker_or_recreate_deleted_profile() {
        let mut config = AppConfig::default();
        let stale = NamespaceProfile::new_connection_string("Orders".into());
        let mut latest = stale.clone();
        latest.environment = Some(ProfileEnvironment::Prod);
        config.upsert_profile(latest.clone());
        assert!(matches!(
            config.save_profile_connection(stale.clone(), Some(&stale)),
            Err(ConfigError::ProfileChanged),
        ));
        assert_eq!(config.profile(stale.id), Some(&latest));
        config.remove_profile(stale.id);
        assert!(matches!(
            config.save_profile_connection(stale.clone(), Some(&stale)),
            Err(ConfigError::ProfileChanged),
        ));
        assert!(config.profile(stale.id).is_none());
    }

    #[test]
    fn config_transaction_returns_busy_without_running_the_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let _lock = lock_config(&path).unwrap();
        let result = AppConfig::update_at(&path, |_| -> Result<(), ConfigError> {
            panic!("should not edit a locked config");
        });
        assert!(matches!(result, Err(ConfigError::Busy)));
    }

    #[test]
    fn profile_environments_round_trip_as_explicit_toml_labels() {
        for (environment, label) in [
            (ProfileEnvironment::Prod, "prod"),
            (ProfileEnvironment::Staging, "staging"),
            (ProfileEnvironment::Dev, "dev"),
        ] {
            let mut config = AppConfig::default();
            let mut profile = NamespaceProfile::new_connection_string("orders".into());
            profile.environment = Some(environment);
            config.upsert_profile(profile);

            let text = toml::to_string(&config).unwrap();
            assert!(text.contains(&format!("environment = \"{label}\"")));
            assert_eq!(toml::from_str::<AppConfig>(&text).unwrap(), config);
        }
    }

    #[test]
    fn missing_file_loads_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let loaded = AppConfig::load_from(&dir.path().join("nope.toml")).unwrap();
        assert_eq!(loaded, AppConfig::default());
    }

    #[test]
    fn config_override_requires_an_absolute_isolated_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            overridden_config_path(dir.path()).unwrap(),
            dir.path().join("config.toml")
        );
        for path in [Path::new(""), Path::new("relative")] {
            assert!(matches!(
                overridden_config_path(path),
                Err(ConfigError::InvalidConfigDir(_))
            ));
        }
    }

    #[test]
    fn unknown_fields_are_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "schema_version = 1\nfuture_field = true\n").unwrap();
        let loaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(loaded.schema_version, 1);
    }

    #[test]
    fn legacy_config_without_schema_preserves_profile_identity_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let id = Uuid::new_v4();
        std::fs::write(
            &path,
            format!("[[profiles]]\nid = '{id}'\nname = 'prod-legacy'\n[profiles.auth]\nkind = 'connection_string'\n"),
        )
        .unwrap();
        let loaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(loaded.schema_version, AppConfig::SCHEMA_VERSION);
        assert_eq!(loaded.profiles[0].id, id);
        assert_eq!(loaded.profiles[0].environment, None);
        assert_eq!(loaded.profiles[0].transport, TransportType::AmqpTcp);
        assert!(!loaded.profiles[0].auto_connect);
        assert_eq!(loaded.profiles[0].triage_views(), []);
        loaded.save_to(&path).unwrap();
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("environment")
        );
        assert_eq!(AppConfig::load_from(&path).unwrap(), loaded);
    }

    #[test]
    fn rejects_unsupported_config_without_overwriting_it_after_startup_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "schema_version = 2\nfuture_field = 'preserve this data'\n";
        std::fs::write(&path, original).unwrap();
        assert!(matches!(
            AppConfig::load_from(&path),
            Err(ConfigError::UnsupportedVersion { version: 2, .. })
        ));
        assert!(matches!(
            AppConfig::default().save_to(&path),
            Err(ConfigError::UnsupportedVersion { version: 2, .. })
        ));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn semantically_invalid_schema_one_config_is_preserved_after_startup_fallback() {
        let id = Uuid::new_v4();
        let documents = [
            "schema_version = 1\n[ui]\npeek_batch = 'invalid'\n".to_owned(),
            "schema_version = 1\n[[profiles]]\nid = 'invalid-uuid'\nname = 'keep this profile'\n[profiles.auth]\nkind = 'connection_string'\n".to_owned(),
            format!("schema_version = 1\n[[profiles]]\nid = '{id}'\nname = 'keep this profile'\n[profiles.auth]\nkind = 'unsupported_authentication'\n"),
        ];
        for original in documents {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            std::fs::write(&path, &original).unwrap();
            assert!(matches!(
                AppConfig::load_from(&path),
                Err(ConfigError::Parse { .. })
            ));
            assert!(matches!(
                AppConfig::default().save_to(&path),
                Err(ConfigError::Parse { .. })
            ));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        }
    }

    #[test]
    fn parse_errors_do_not_echo_config_contents_on_load_or_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let marker = "fixture-plaintext-secret";
        for invalid in [
            format!("schema_version = '{marker}'\n"),
            format!("schema_version = 1\n[ui]\npeek_batch = '{marker}'\n"),
        ] {
            std::fs::write(&path, &invalid).unwrap();
            for error in [
                AppConfig::load_from(&path).unwrap_err(),
                AppConfig::default().save_to(&path).unwrap_err(),
            ] {
                assert!(matches!(error, ConfigError::Parse { .. }));
                assert!(!format!("{error:?} {error}").contains(marker));
                assert!(error.to_string().contains(" at line "));
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), invalid);
        }
    }

    #[test]
    fn rejects_unsupported_in_memory_schema_without_creating_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config = AppConfig {
            schema_version: 0,
            ..AppConfig::default()
        };
        assert!(matches!(
            config.save_to(&path),
            Err(ConfigError::UnsupportedVersion { version: 0, .. })
        ));
        assert!(!path.exists());
    }

    #[test]
    fn upsert_replaces_existing_profile() {
        let mut config = AppConfig::default();
        let mut profile = NamespaceProfile::new_connection_string("a".into());
        config.upsert_profile(profile.clone());
        profile.name = "b".into();
        config.upsert_profile(profile.clone());
        assert_eq!(config.profiles.len(), 1);
        assert_eq!(config.profiles[0].name, "b");
    }

    #[test]
    fn ui_and_retry_bounds_validate_and_clamp() {
        let mut ui = UiConfig::default();
        assert!(ui.validate().is_ok());
        assert_eq!(ui.clamped_peek_batch(), 100);

        ui.peek_batch = 0;
        assert!(ui.validate().is_err());
        assert_eq!(ui.clamped_peek_batch(), UiConfig::MIN_PEEK_BATCH);

        ui.peek_batch = UiConfig::MAX_PEEK_BATCH + 1;
        assert!(ui.validate().is_err());
        assert_eq!(ui.clamped_peek_batch(), UiConfig::MAX_PEEK_BATCH);

        let mut retry = RetryConfig::default();
        assert!(retry.validate().is_ok());

        retry.count = 0;
        assert!(retry.validate().is_ok());

        retry.count = RetryConfig::MAX_COUNT + 1;
        assert!(retry.validate().is_err());
        assert_eq!(retry.clamped().count, RetryConfig::MAX_COUNT);

        retry.count = 3;
        retry.backoff_ms = RetryConfig::MIN_BACKOFF_MS - 1;
        assert!(retry.validate().is_err());
        assert_eq!(retry.clamped().backoff_ms, RetryConfig::MIN_BACKOFF_MS);

        retry.backoff_ms = RetryConfig::MAX_BACKOFF_MS + 1;
        assert!(retry.validate().is_err());
        assert_eq!(retry.clamped().backoff_ms, RetryConfig::MAX_BACKOFF_MS);
    }

    #[test]
    fn settings_update_preserves_saved_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut initial = AppConfig::default();
        let profile = NamespaceProfile::new_connection_string("prod".into());
        initial.upsert_profile(profile.clone());
        initial.save_to(&path).unwrap();

        let (updated, ()) = AppConfig::update_at::<(), ConfigError>(&path, |cfg| {
            cfg.ui.theme = ThemePreference::Light;
            cfg.ui.peek_batch = 250;
            cfg.ui.confirm_delete_typed_name = false;
            cfg.retry = RetryConfig {
                count: 5,
                backoff_ms: 750,
            };
            Ok(())
        })
        .unwrap();

        let reloaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(reloaded, updated);
        assert_eq!(reloaded.ui.theme, ThemePreference::Light);
        assert_eq!(reloaded.ui.peek_batch, 250);
        assert!(!reloaded.ui.confirm_delete_typed_name);
        assert_eq!(
            reloaded.retry,
            RetryConfig {
                count: 5,
                backoff_ms: 750,
            }
        );
        assert_eq!(reloaded.profiles, vec![profile]);
    }

    #[test]
    fn v1_saved_triage_view_deserializes_with_opt_in_columns_hidden_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let profile_id = Uuid::new_v4();
        let view_id = Uuid::new_v4();
        std::fs::write(
            &path,
            format!(
                "schema_version = 1\n\
                 [[profiles]]\n\
                 id = '{profile_id}'\n\
                 name = 'prod'\n\
                 [profiles.auth]\n\
                 kind = 'connection_string'\n\
                 [[profiles.triage_views]]\n\
                 id = '{view_id}'\n\
                 name = 'Legacy view'\n\
                 [profiles.triage_views.settings]\n\
                 peek_count = 50\n\
                 [profiles.triage_views.settings.table]\n\
                 hidden = ['size']\n\
                 query = 'Priority'\n\
                 scope = 'subject'\n"
            ),
        )
        .unwrap();

        let loaded = AppConfig::load_from(&path).unwrap();
        let view = &loaded.profile(profile_id).unwrap().triage_views()[0];
        let table = &view.settings.table;
        assert_eq!(table.hidden, vec![MessageColumn::Size]);
        assert_eq!(table.shown, []);
        assert_eq!(table.query, "Priority");
        assert_eq!(table.scope, Some(MessageColumn::Subject));
        assert_eq!(table.sort, None);
        assert!(!table.search_body);

        // Existing default columns remain visible (except Size), while all opt-in columns stay hidden.
        assert!(table.is_column_visible(MessageColumn::Sequence));
        assert!(!table.is_column_visible(MessageColumn::Size));
        for opt_in in [
            MessageColumn::SessionId,
            MessageColumn::CorrelationId,
            MessageColumn::ContentType,
            MessageColumn::ExpiresAt,
            MessageColumn::ScheduledEnqueueTime,
        ] {
            assert!(opt_in.is_opt_in());
            assert!(
                !table.is_column_visible(opt_in),
                "{opt_in:?} should stay hidden for legacy v1 triage views"
            );
        }
    }

    #[test]
    fn power_triage_settings_round_trip_through_config_toml() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut profile = NamespaceProfile::new_connection_string("prod".into());
        let mut table = MessageTableSettings {
            query: "prop:tenant=acme body:timeout".into(),
            scope: Some(MessageColumn::CorrelationId),
            sort: Some(MessageSort {
                column: MessageColumn::Deliveries,
                direction: SortDirection::Descending,
            }),
            search_body: true,
            ..MessageTableSettings::default()
        };
        table.set_column_visible(MessageColumn::Size, false);
        table.set_column_visible(MessageColumn::SessionId, true);
        table.set_column_visible(MessageColumn::ScheduledEnqueueTime, true);

        let settings = TriageViewSettings {
            table,
            peek_count: 250,
        };
        profile
            .edit_triage_view(TriageViewEdit::Save {
                name: "Hot retries".into(),
                settings: settings.clone(),
            })
            .unwrap();

        let mut config = AppConfig::default();
        config.upsert_profile(profile.clone());
        config.save_to(&path).unwrap();

        let loaded = AppConfig::load_from(&path).unwrap();
        let loaded_settings = &loaded.profile(profile.id).unwrap().triage_views()[0].settings;
        assert_eq!(loaded_settings, &settings);
        assert!(!loaded_settings.table.is_column_visible(MessageColumn::Size));
        assert!(
            loaded_settings
                .table
                .is_column_visible(MessageColumn::SessionId)
        );
        assert!(
            loaded_settings
                .table
                .is_column_visible(MessageColumn::ScheduledEnqueueTime)
        );
        assert!(
            !loaded_settings
                .table
                .is_column_visible(MessageColumn::ExpiresAt)
        );
    }

    #[test]
    fn schema_v1_theme_pairing_custom_themes_and_unknown_id_fallback_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        // Legacy schema-v1 config with only System/Light/Dark loads defaults cleanly.
        for (raw, expected) in [
            ("system", ThemePreference::System),
            ("light", ThemePreference::Light),
            ("dark", ThemePreference::Dark),
        ] {
            std::fs::write(
                &path,
                format!("schema_version = 1\n[ui]\ntheme = '{raw}'\n"),
            )
            .unwrap();
            let loaded = AppConfig::load_from(&path).unwrap();
            assert_eq!(loaded.schema_version, 1);
            assert_eq!(loaded.ui.theme, expected);
            assert_eq!(loaded.ui.dark_theme, DEFAULT_DARK_THEME_ID);
            assert_eq!(loaded.ui.light_theme, DEFAULT_LIGHT_THEME_ID);
            assert_eq!(loaded.custom_themes, []);
        }

        // System mode pairs independent dark and light presets and preserves custom themes.
        let mut config = AppConfig::default();
        config.ui.theme = ThemePreference::System;
        config.ui.dark_theme = "tokyo-night".into();
        config.ui.light_theme = "github-light".into();
        let custom = CustomTheme {
            id: "team-night".into(),
            name: "Team Night".into(),
            mode: ThemeMode::Dark,
            palette: crate::theme::builtin_theme("nord").unwrap().palette,
        };
        config.custom_themes.push(custom);
        config.save_to(&path).unwrap();

        let loaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(loaded, config);
        assert_eq!(loaded.resolve_theme(true).theme.id, "tokyo-night");
        assert_eq!(loaded.resolve_theme(false).theme.id, "github-light");

        // Hand-edited unknown ID loads cleanly and falls back safely without losing the ID.
        std::fs::write(
            &path,
            "schema_version = 1\n[ui]\ntheme = 'dark'\ndark_theme = 'deleted-custom'\n",
        )
        .unwrap();
        let recovered = AppConfig::load_from(&path).unwrap();
        assert_eq!(recovered.ui.dark_theme, "deleted-custom");
        let resolved = recovered.resolve_theme(true);
        assert_eq!(resolved.theme.id, DEFAULT_DARK_THEME_ID);
        assert!(resolved.fallback.is_some());
    }
}
