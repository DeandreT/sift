use std::collections::HashSet;
use std::fs::File;
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use sift_backend::EntityPath;
use sift_core::config::{AppConfig, AuthMethod, ConfigError, NamespaceProfile, ProfileEnvironment};
use sift_core::connection::{
    AzureCloud, DataScope, NamespaceConnection, TransportType, entra_endpoint,
};
use sift_core::legacy_import::{import_from_xml, verify_saved_identity};
use sift_core::secrets::{
    CredentialJournal as Journal, SecretError, SecretRef, SecretStore, SecretString,
    stage_sas_credential_binding,
};
use sift_core::write_confirmation::{WriteEndpoint, authorize_apply};
use uuid::Uuid;

use crate::driver::{self, Connection, Deadline};
use crate::output::{ErrorKind, Failure, ImportProgress};
use crate::vault::UnlockedVault;
use crate::{profile, records};

#[derive(Debug, Subcommand)]
pub enum ProfileEdit {
    /// List saved profiles without opening the vault.
    List,
    /// Show safe settings for a saved profile.
    Get {
        #[arg(long)]
        profile: String,
    },
    /// Verify a saved profile using its normal connection path.
    Check {
        #[arg(long)]
        profile: String,
    },
    /// Save a SAS, Azure CLI or service-principal profile.
    Add(AddProfile),
    /// Edit local settings or rotate the credential without changing its authentication identity.
    Update {
        #[arg(long)]
        profile: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, requires = "apply")]
        secret_stdin: bool,
        #[command(flatten)]
        settings: Settings,
        #[command(flatten)]
        approval: LocalApproval,
    },
    /// Remove a profile and its saved credential.
    Remove {
        #[arg(long)]
        profile: String,
        #[command(flatten)]
        approval: LocalApproval,
    },
    /// Import legacy .NET namespace profiles and their SAS credentials.
    ImportLegacy {
        #[arg(long)]
        file: PathBuf,
        #[command(flatten)]
        approval: LocalApproval,
    },
}

impl ProfileEdit {
    pub const fn command_name(&self) -> &'static str {
        match self {
            Self::List => "profile.list",
            Self::Get { .. } => "profile.get",
            Self::Check { .. } => "profile.check",
            Self::Add(_) => "profile.add",
            Self::Update { .. } => "profile.update",
            Self::Remove { .. } => "profile.remove",
            Self::ImportLegacy { .. } => "profile.import-legacy",
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Auth {
    Sas,
    AzureCli,
    ServicePrincipal,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Cloud {
    Public,
    UsGovernment,
    China,
}

impl From<Cloud> for AzureCloud {
    fn from(value: Cloud) -> Self {
        match value {
            Cloud::Public => Self::Public,
            Cloud::UsGovernment => Self::UsGovernment,
            Cloud::China => Self::China,
        }
    }
}

#[derive(Debug, Args)]
pub struct AddProfile {
    #[arg(long)]
    name: String,
    #[arg(long, value_enum)]
    auth: Auth,
    #[arg(long)]
    namespace: Option<String>,
    #[arg(long, value_enum)]
    cloud: Option<Cloud>,
    #[arg(long)]
    tenant: Option<String>,
    #[arg(long)]
    client_id: Option<Uuid>,
    /// Restrict an Entra profile to this exact queue.
    #[arg(long, conflicts_with = "topic")]
    queue: Option<String>,
    /// Restrict an Entra profile to this exact topic or a subscription on it.
    #[arg(long)]
    topic: Option<String>,
    #[arg(long, requires = "topic")]
    subscription: Option<String>,
    /// Treat a bare SAS `EntityPath` as a topic instead of a queue.
    #[arg(long)]
    sas_entity_is_topic: bool,
    /// Named session to use when checking a scoped queue or subscription.
    #[arg(long)]
    scope_session_id: Option<String>,
    /// Read a SAS connection string or client secret from a pipe.
    #[arg(long, requires = "apply")]
    secret_stdin: bool,
    #[command(flatten)]
    settings: Settings,
    #[arg(long)]
    apply: bool,
}

impl AddProfile {
    fn run(self) -> Result<Value, Failure> {
        let mut saved = NamespaceProfile::new_connection_string(normalized_name(&self.name)?);
        saved.scope_session_id = self.scope_session_id;
        saved.sas_entity_is_topic = self.sas_entity_is_topic;
        saved.data_scope = match (self.queue, self.topic, self.subscription) {
            (Some(name), None, None) => Some(DataScope::Queue { name }),
            (None, Some(name), None) => Some(DataScope::Topic { name }),
            (None, Some(topic), Some(name)) => Some(DataScope::Subscription { topic, name }),
            (None, None, None) => None,
            _ => return Err(Failure::invalid_target()),
        };
        let cloud = self.cloud.map(AzureCloud::from);
        match self.auth {
            Auth::Sas => {
                if self.namespace.is_some()
                    || cloud.is_some()
                    || self.tenant.is_some()
                    || self.client_id.is_some()
                    || saved.data_scope.is_some()
                {
                    return Err(invalid_credential());
                }
            }
            Auth::AzureCli | Auth::ServicePrincipal => {
                if saved.sas_entity_is_topic {
                    return Err(invalid_credential());
                }
                let (endpoint, selected_cloud) =
                    entra_endpoint(self.namespace.as_deref().unwrap_or_default(), cloud)
                        .map_err(|_| invalid_credential())?;
                saved.endpoint = Some(endpoint);
                saved.cloud = Some(selected_cloud);
                saved.auth = match self.auth {
                    Auth::AzureCli if self.client_id.is_none() && !self.secret_stdin => {
                        AuthMethod::AzureAd {
                            tenant_id: self.tenant,
                        }
                    }
                    Auth::ServicePrincipal if cloud.is_some() => AuthMethod::ServicePrincipal {
                        tenant_id: self
                            .tenant
                            .as_deref()
                            .and_then(|id| Uuid::parse_str(id).ok())
                            .ok_or_else(invalid_credential)?,
                        client_id: self.client_id.ok_or_else(invalid_credential)?,
                    },
                    _ => return Err(invalid_credential()),
                };
            }
        }
        profile::validate_connection_settings(&saved)?;
        if !self.apply {
            self.settings.apply(&mut saved);
            return Ok(
                json!({"applied": false, "name": saved.name, "environment": saved.environment}),
            );
        }
        if self.secret_stdin != saved.auth.secret_kind().is_some() {
            return Err(invalid_credential());
        }
        let secret = self.secret_stdin.then(read_secret).transpose()?;
        if let Some(secret) = &secret {
            configure_credential(&mut saved, secret)?;
        }
        self.settings.apply(&mut saved);
        update_config(|config, vault| save(config, vault, saved, None, secret.as_ref()))
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Environment {
    Unset,
    Prod,
    Staging,
    Dev,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Transport {
    AmqpTcp,
    AmqpWebSockets,
}

#[derive(Debug, Args)]
pub struct Settings {
    #[arg(long, value_enum)]
    environment: Option<Environment>,
    #[arg(long, value_enum)]
    transport: Option<Transport>,
    #[arg(long)]
    auto_connect: Option<bool>,
}

impl Settings {
    fn apply(self, profile: &mut NamespaceProfile) {
        if let Some(environment) = self.environment {
            profile.environment = match environment {
                Environment::Unset => None,
                Environment::Prod => Some(ProfileEnvironment::Prod),
                Environment::Staging => Some(ProfileEnvironment::Staging),
                Environment::Dev => Some(ProfileEnvironment::Dev),
            };
        }
        if let Some(transport) = self.transport {
            profile.transport = match transport {
                Transport::AmqpTcp => TransportType::AmqpTcp,
                Transport::AmqpWebSockets => TransportType::AmqpWebSockets,
            };
        }
        if let Some(auto_connect) = self.auto_connect {
            profile.auto_connect = auto_connect;
        }
    }
}

#[derive(Debug, Args)]
pub struct LocalApproval {
    #[arg(long)]
    apply: bool,
    /// Confirm the saved Production profile name when applying.
    #[arg(long, requires = "apply")]
    confirm: Option<String>,
}

impl LocalApproval {
    fn check(&self, saved: &NamespaceProfile) -> Result<(), Failure> {
        authorize_apply(
            self.apply,
            Some(WriteEndpoint {
                actual_name: &saved.name,
                environment: saved.environment,
                typed_name: self.confirm.as_deref(),
            }),
            None,
        )
        .map_err(|_| {
            Failure::new(
                ErrorKind::InvalidInput,
                "Applying to a Production profile requires its confirmed name.",
            )
        })
    }
}

pub fn run(command: ProfileEdit, timeout: Duration) -> Result<Vec<Value>, Failure> {
    let item = match command {
        ProfileEdit::List => return Ok(profile::list(&profile::load()?)),
        ProfileEdit::Get { profile: selector } => {
            record(profile::select(&profile::load()?, &selector)?)
        }
        ProfileEdit::Check { profile: selector } => check(&selector, timeout)?,
        ProfileEdit::Add(add) => add.run()?,
        ProfileEdit::Update {
            profile: selector,
            name,
            settings,
            secret_stdin,
            approval,
        } => {
            if !approval.apply {
                return Ok(vec![
                    json!({"applied": false, "profile": record(profile::select(&profile::load()?, &selector)?)}),
                ]);
            }
            let secret = secret_stdin.then(read_secret).transpose()?;
            update_config_with_cleanup(|config, vault| {
                let previous = profile::select(config, &selector)?.clone();
                approval.check(&previous)?;
                let mut saved = previous.clone();
                if let Some(name) = name {
                    saved.name = normalized_name(&name)?;
                }
                if let Some(secret) = &secret {
                    profile::validate_connection_settings(&saved)?;
                    // An explicit transport on update may override the SAS default.
                    configure_credential(&mut saved, secret)?;
                }
                settings.apply(&mut saved);
                let obsolete = previous
                    .secret_ref()
                    .filter(|old| Some(*old) != saved.secret_ref());
                let result = save(config, vault, saved, Some(&previous), secret.as_ref())?;
                Ok((result, obsolete))
            })?
        }
        ProfileEdit::Remove {
            profile: selector,
            approval,
        } => remove(&selector, &approval)?,
        ProfileEdit::ImportLegacy { file, approval } => import(&file, &approval)?,
    };
    Ok(vec![item])
}

fn record(saved: &NamespaceProfile) -> Value {
    let mut item = profile::summary(saved);
    item["namespace"] = json!(
        saved
            .endpoint
            .as_ref()
            .and_then(|endpoint| endpoint.host_str())
    );
    item["transport"] = json!(saved.transport);
    item["auto_connect"] = json!(saved.auto_connect);
    item["cloud"] = json!(saved.cloud);
    if let Some(scope) = &saved.data_scope {
        item["scope"] = records::address(&EntityPath::from(scope.clone()));
    }
    item
}

fn check(selector: &str, timeout: Duration) -> Result<Value, Failure> {
    let deadline = Deadline::new(timeout)?;
    let (saved, secret, retry) = driver::credentials(selector, &deadline)?;
    let profile = record(&saved);
    let connection = Connection::open(saved, secret, retry, &deadline)?;
    let scope = &connection.scope;
    Ok(json!({
        "connection": "verified",
        "profile": profile,
        "access": if scope.is_some() { "messaging_only" } else { "management" },
        "scope": scope.as_ref().map(records::address),
    }))
}

fn remove(selector: &str, approval: &LocalApproval) -> Result<Value, Failure> {
    if !approval.apply {
        return Ok(
            json!({"applied": false, "profile": record(profile::select(&profile::load()?, selector)?)}),
        );
    }
    let approved_profile = |config: &AppConfig| {
        let saved = profile::select(config, selector)?;
        approval.check(saved)?;
        Ok::<_, Failure>(saved.clone())
    };

    #[cfg(target_os = "linux")]
    let removed = update_config(|config, vault| {
        let saved = approved_profile(config)?;
        if let Some(reference) = saved.secret_ref() {
            // Delete under the config lock, before the save. A service that
            // refuses without interaction must leave the profile in place.
            vault
                .delete(&reference)
                .map_err(|error| vault_write_failure(&error))?;
        }
        config.remove_profile(saved.id);
        Ok(saved)
    })?;

    #[cfg(not(target_os = "linux"))]
    let (_, removed) = AppConfig::update_then(
        |config| {
            let saved = approved_profile(config).map_err(EditError::Failed)?;
            let reference = if let Some(reference) = saved.secret_ref() {
                UnlockedVault
                    .prepare_delete(&reference)
                    .map_err(|error| EditError::Failed(vault_write_failure(&error)))?
                    .then_some(reference)
            } else {
                None
            };
            config.remove_profile(saved.id);
            let binding = saved.sas_credential_binding_ref();
            Ok((saved, reference, binding))
        },
        |(removed, reference, binding)| {
            for reference in reference.into_iter().chain(binding) {
                UnlockedVault.delete(&reference).map_err(|_| {
                    EditError::Failed(Failure::new(
                        ErrorKind::PartialOrUnknown,
                        "Profile removed, but its credential could not be removed.",
                    ))
                })?;
            }
            Ok(removed)
        },
    )
    .map_err(edit_failure)?;
    Ok(json!({"applied": true, "profile_id": removed.id}))
}

fn import(file: &Path, approval: &LocalApproval) -> Result<Value, Failure> {
    const MAX_XML: u64 = 4 * 1024 * 1024;
    let error = || {
        Failure::new(
            ErrorKind::InvalidInput,
            "Provide a valid legacy XML file up to 4 MiB.",
        )
    };
    let mut xml = String::new();
    let read = File::open(file).and_then(|file| file.take(MAX_XML + 1).read_to_string(&mut xml));
    if read.map_err(|_| error())? as u64 > MAX_XML {
        return Err(error());
    }
    let xml = SecretString::new(xml);
    let entries =
        sift_core::legacy_import::parse_legacy_config(xml.expose()).map_err(|_| error())?;
    let mut incoming_names = HashSet::new();
    if entries.is_empty()
        || entries.iter().any(|(name, _)| {
            normalized_name(name).is_err() || !incoming_names.insert(name.to_lowercase())
        })
    {
        return Err(error());
    }
    if !approval.apply {
        return Ok(json!({"applied": false, "entries": entries.len()}));
    }
    let (report, vault_failures, prompt_unsupported) = update_config(|config, vault| {
        let mut ids = HashSet::new();
        let mut names = HashSet::new();
        for profile in &config.profiles {
            if !ids.insert(profile.id) || !names.insert(profile.name.to_lowercase()) {
                return Err(Failure::new(
                    ErrorKind::Conflict,
                    "Resolve ambiguous saved profiles before importing.",
                ));
            }
        }
        if entries.iter().any(|(name, _)| {
            config.profiles.iter().any(|saved| {
                saved.name != *name
                    && (saved.name.to_lowercase() == name.to_lowercase()
                        || saved.id.to_string().eq_ignore_ascii_case(name))
            })
        }) {
            return Err(Failure::new(
                ErrorKind::Conflict,
                "A legacy profile name collides with a saved profile selector.",
            ));
        }
        // Check the entire batch before the first credential write.
        for saved in &config.profiles {
            if saved.auth == AuthMethod::ConnectionString
                && entries.iter().any(|(name, _)| name == &saved.name)
            {
                approval.check(saved)?;
            }
        }
        let report = import_from_xml(file, xml.expose(), config, vault).map_err(|_| error())?;
        let (vault_failures, prompt_unsupported) = vault.failures();
        if vault_failures != 0 && report.imported.is_empty() && report.updated.is_empty() {
            if prompt_unsupported {
                return Err(vault_write_failure(&SecretError::HeadlessPromptUnsupported));
            }
            return Err(profile::vault_unavailable());
        }
        Ok((report, vault_failures, prompt_unsupported))
    })?;
    if vault_failures != 0 {
        let mut failure = Failure::new(
            ErrorKind::PartialOrUnknown,
            if prompt_unsupported {
                "Some credentials were saved. The remaining changes require interaction in the credential store."
            } else {
                "Some legacy credentials could not be saved in the credential store."
            },
        );
        failure.import_progress = Some(ImportProgress {
            created: report.imported.len(),
            updated: report.updated.len(),
            skipped: report.skipped.len(),
            errors: vault_failures,
        });
        return Err(failure);
    }
    Ok(json!({
        "applied": true, "imported": report.imported.len(), "updated": report.updated.len(),
        "skipped": report.skipped.len(), "warnings": report.warnings.len(),
    }))
}

fn save(
    config: &mut AppConfig,
    vault: &Journal<'_>,
    mut saved: NamespaceProfile,
    previous: Option<&NamespaceProfile>,
    secret: Option<&SecretString>,
) -> Result<Value, Failure> {
    if config.profiles.iter().any(|other| {
        other.id != saved.id
            && (other.name.to_lowercase() == saved.name.to_lowercase()
                || other.id.to_string().eq_ignore_ascii_case(&saved.name)
                || saved.id.to_string().eq_ignore_ascii_case(&other.name))
    }) {
        return Err(Failure::new(
            ErrorKind::Conflict,
            "A saved profile already uses that selector.",
        ));
    }
    if let Some(secret) = secret
        && saved.auth == AuthMethod::ConnectionString
    {
        let connection =
            NamespaceConnection::parse(secret.expose()).map_err(|_| invalid_credential())?;
        if let Some(old) = previous {
            let key = old.secret_ref().ok_or_else(invalid_credential)?;
            if old
                .endpoint
                .as_ref()
                .is_some_and(|endpoint| endpoint != &connection.endpoint)
                || old
                    .management_endpoint
                    .as_ref()
                    .is_some_and(|endpoint| endpoint != &connection.https_base())
                || old.sas_credential_scope.as_ref().is_some_and(|scope| {
                    connection
                        .data_scope(old.sas_entity_is_topic)
                        .ok()
                        .flatten()
                        .as_ref()
                        != Some(scope)
                })
                || verify_saved_identity(vault, &key, &connection).is_err()
            {
                return Err(Failure::new(
                    ErrorKind::Conflict,
                    "Cannot verify the same SAS policy and target. Use a new profile for a different identity.",
                ));
            }
        }
        stage_sas_credential_binding(&mut saved, &connection, vault)
            .map_err(|error| vault_write_failure(&error))?;
    }
    let reference = saved.secret_ref();
    let output = record(&saved);
    config
        .save_profile_connection(saved, previous)
        .map_err(config_failure)?;
    if let Some(secret) = secret {
        vault
            .set(&reference.ok_or_else(invalid_credential)?, secret)
            .map_err(|error| vault_write_failure(&error))?;
    }
    Ok(json!({"applied": true, "profile": output}))
}

fn configure_credential(
    saved: &mut NamespaceProfile,
    secret: &SecretString,
) -> Result<(), Failure> {
    match saved.auth {
        AuthMethod::ConnectionString => {
            let connection =
                NamespaceConnection::parse(secret.expose()).map_err(|_| invalid_credential())?;
            let scope = connection
                .data_scope(saved.sas_entity_is_topic)
                .map_err(|_| invalid_credential())?;
            if saved.sas_entity_is_topic && !matches!(scope, Some(DataScope::Topic { .. })) {
                return Err(invalid_credential());
            }
            saved
                .validate_scope_session(scope.as_ref())
                .map_err(|_| invalid_credential())?;
            saved.management_endpoint = connection
                .use_development_emulator
                .then(|| connection.https_base());
            saved.endpoint = Some(connection.endpoint);
            saved.transport = connection.transport;
        }
        AuthMethod::ServicePrincipal { .. } => saved.mark_credential_changed(),
        AuthMethod::AzureAd { .. } => return Err(invalid_credential()),
    }
    profile::validate_connection_settings(saved)?;
    Ok(())
}

fn normalized_name(name: &str) -> Result<String, Failure> {
    let name = name.trim();
    if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
        return Err(Failure::invalid_profile());
    }
    Ok(name.to_owned())
}

fn read_secret() -> Result<SecretString, Failure> {
    let stdin = io::stdin();
    if stdin.is_terminal() {
        return Err(invalid_credential());
    }
    let mut input = String::new();
    let read = stdin.lock().take(65_537).read_to_string(&mut input);
    let end = input.trim_end_matches(['\r', '\n']).len();
    input.truncate(end);
    let secret = SecretString::new(input);
    if read.map_err(|_| invalid_credential())? > 65_536
        || secret.is_empty()
        || secret.expose().contains(['\r', '\n', '\0'])
    {
        return Err(invalid_credential());
    }
    Ok(secret)
}

const fn invalid_credential() -> Failure {
    Failure::new(
        ErrorKind::InvalidInput,
        "Provide valid authentication settings and pipe credentials only through --secret-stdin.",
    )
}

fn config_failure(_: ConfigError) -> Failure {
    Failure::new(ErrorKind::Failed, "Could not save the Sift configuration.")
}

fn vault_write_failure(error: &SecretError) -> Failure {
    match error {
        SecretError::HeadlessPromptUnsupported => Failure::new(
            ErrorKind::Unsupported,
            "Linux Secret Service requires interaction for this credential change.",
        ),
        SecretError::Store(_) => profile::vault_unavailable(),
    }
}

enum EditError {
    Failed(Failure),
    Config(ConfigError),
}

impl From<ConfigError> for EditError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

fn edit_failure(error: EditError) -> Failure {
    match error {
        EditError::Failed(error) => error,
        EditError::Config(error) => config_failure(error),
    }
}

fn update_config<T>(
    edit: impl FnOnce(&mut AppConfig, &Journal<'_>) -> Result<T, Failure>,
) -> Result<T, Failure> {
    update_config_with_cleanup(|config, vault| edit(config, vault).map(|output| (output, None)))
}

fn update_config_with_cleanup<T>(
    edit: impl FnOnce(&mut AppConfig, &Journal<'_>) -> Result<(T, Option<SecretRef>), Failure>,
) -> Result<T, Failure> {
    let journal = Journal::new(&UnlockedVault);
    AppConfig::update_with_rollback(
        |config| journal.edit(config, edit).map_err(EditError::Failed),
        |error| {
            if journal.restore() {
                error
            } else {
                EditError::Failed(Failure::new(
                    ErrorKind::PartialOrUnknown,
                    "Config save failed and some credential changes could not be restored.",
                ))
            }
        },
        |((output, obsolete), proofs)| {
            for reference in obsolete.into_iter().chain(proofs) {
                UnlockedVault.delete(&reference).map_err(|_| {
                    EditError::Failed(Failure::new(
                        ErrorKind::PartialOrUnknown,
                        "Credential updated, but the previous credential could not be removed.",
                    ))
                })?;
            }
            Ok(output)
        },
    )
    .map(|(_, output)| output)
    .map_err(edit_failure)
}
