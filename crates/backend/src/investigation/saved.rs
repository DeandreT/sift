//! Portable investigation definitions. A definition is never a report or a live route.
use std::fmt;
use std::io::{Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sift_core::config::{AppConfig, NamespaceProfile, ProfileEnvironment};
use sift_core::message::{PropertyKind, PropertyValue};

use super::search::{Mode, Query, valid_id};
use super::{Limits, MAX_SOURCES, Target};
use crate::EntityPath;
use crate::archive::namespace_host;

const MAX_FILE: u64 = 256 * 1024;
const INVALID: &str = "Invalid investigation. Check the format, sources, criteria and limits.";
const OUTPUT: &str = "Choose a new writable private file. Existing files are never replaced.";
const INPUT: &str = "Choose a regular investigation file up to 256 KiB, not a link.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdType {
    String,
    Ulong,
    Uuid,
    Binary,
}

impl IdType {
    pub fn kind(self) -> PropertyKind {
        match self {
            Self::String => PropertyKind::String,
            Self::Ulong => PropertyKind::Ulong,
            Self::Uuid => PropertyKind::Uuid,
            Self::Binary => PropertyKind::Binary,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Criteria {
    Search {
        mode: Mode,
        id_type: IdType,
        id: Option<PropertyValue>,
    },
    DeadLetters {
        needs_property: bool,
    },
}

impl fmt::Debug for Criteria {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl Criteria {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Search {
                mode: Mode::Message,
                ..
            } => "Message ID",
            Self::Search {
                mode: Mode::Correlation,
                ..
            } => "Correlation ID",
            Self::Search {
                mode: Mode::Trace, ..
            } => "Trace correlation",
            Self::DeadLetters { .. } => "Dead-letter groups",
        }
    }

    pub fn needs_input(&self) -> bool {
        matches!(
            self,
            Self::Search { id: None, .. }
                | Self::DeadLetters {
                    needs_property: true
                }
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    pub target: Target,
    pub profile_name: String,
    pub environment: Option<ProfileEnvironment>,
    pub scoped: bool,
    // Detect a different endpoint, authority, transport or credential revision
    // without copying account settings or secret references into the file.
    binding: [u8; 32],
}

fn profile_for<'a>(
    target: &Target,
    config: &'a AppConfig,
) -> Result<&'a NamespaceProfile, &'static str> {
    let mut profiles = config.profiles.iter().filter(|p| p.id == target.profile);
    let profile = profiles.next().ok_or("Missing profile")?;
    if profiles.next().is_some() {
        return Err("Ambiguous profile ID");
    }
    Ok(profile)
}

fn scoped(profile: &NamespaceProfile) -> bool {
    profile.data_scope.is_some() || profile.sas_credential_scope.is_some()
}

fn binding(profile: &NamespaceProfile) -> [u8; 32] {
    let bytes = serde_json::to_vec(&(
        &profile.auth,
        &profile.endpoint,
        &profile.management_endpoint,
        profile.cloud,
        &profile.data_scope,
        &profile.sas_credential_scope,
        profile.sas_entity_is_topic,
        &profile.scope_session_id,
        profile.transport,
        profile.credential_revision(),
    ))
    .expect("profile binding serializes");
    Sha256::digest(bytes).into()
}

impl Pin {
    fn capture(mut target: Target, config: &AppConfig) -> Result<Self, &'static str> {
        target.broker_count = None;
        let profile = profile_for(&target, config)?;
        let pin = Self {
            target,
            profile_name: profile.name.clone(),
            environment: profile.environment,
            scoped: scoped(profile),
            binding: binding(profile),
        };
        pin.check_profile(profile)?;
        Ok(pin)
    }

    pub fn check(&self, config: &AppConfig) -> Result<(), &'static str> {
        self.check_profile(profile_for(&self.target, config)?)
    }

    pub fn check_profile(&self, profile: &NamespaceProfile) -> Result<(), &'static str> {
        if profile.id != self.target.profile {
            return Err("Profile ID changed");
        }
        if profile.name != self.profile_name {
            return Err("Profile renamed");
        }
        if profile.environment != self.environment {
            return Err("Environment changed");
        }
        let host = profile
            .endpoint
            .as_ref()
            .and_then(|url| url.host_str())
            .and_then(namespace_host);
        if host.as_ref() != Some(&self.target.host) {
            return Err("Namespace host changed or missing");
        }
        if self.scoped != scoped(profile)
            || profile
                .data_scope
                .iter()
                .chain(&profile.sas_credential_scope)
                .any(|s| EntityPath::from(s.clone()) != self.target.source.entity)
        {
            return Err("Profile scope changed or excludes this source");
        }
        if binding(profile) != self.binding {
            return Err("Stale profile binding or credential revision");
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    version: u8,
    pub name: String,
    pub sources: Vec<Pin>,
    pub limits: Limits,
    pub criteria: Criteria,
    pub source_filter: String,
    pub selected_only: bool,
}

impl fmt::Debug for Definition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Definition")
            .field("version", &self.version)
            .field("criteria", &self.criteria)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
pub struct Settings {
    pub name: String,
    pub include_values: bool,
    pub selected_only: bool,
}

fn safe_text(text: &str, max: usize) -> bool {
    if text.len() > max || text.chars().any(char::is_control) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    ![
        "sharedaccesskey",
        "sharedaccesssignature",
        "endpoint=sb:",
        "client_secret=",
        "bearer ",
        "password=",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

impl Settings {
    pub fn search(
        &self,
        config: &AppConfig,
        query: &Query,
        filter: &str,
    ) -> Result<Definition, &'static str> {
        query.validate().map_err(|_| INVALID)?;
        let id_type = match query.id.kind() {
            PropertyKind::String => IdType::String,
            PropertyKind::Ulong => IdType::Ulong,
            PropertyKind::Uuid => IdType::Uuid,
            PropertyKind::Binary => IdType::Binary,
            _ => return Err(INVALID),
        };
        self.capture(
            config,
            &query.targets,
            query.limits.clone(),
            filter,
            Criteria::Search {
                mode: query.mode,
                id_type,
                id: self.include_values.then(|| query.id.clone()),
            },
        )
    }

    pub fn dead_letters(
        &self,
        config: &AppConfig,
        targets: &[Target],
        mut limits: Limits,
        filter: &str,
    ) -> Result<Definition, &'static str> {
        limits.validate(targets).map_err(|_| INVALID)?;
        let needs_property = !self.include_values && limits.property.take().is_some();
        self.capture(
            config,
            targets,
            limits,
            filter,
            Criteria::DeadLetters { needs_property },
        )
    }

    fn capture(
        &self,
        config: &AppConfig,
        targets: &[Target],
        limits: Limits,
        filter: &str,
        criteria: Criteria,
    ) -> Result<Definition, &'static str> {
        let definition = Definition {
            version: 1,
            name: self.name.trim().into(),
            sources: targets
                .iter()
                .cloned()
                .map(|t| Pin::capture(t, config))
                .collect::<Result<_, _>>()?,
            limits,
            criteria,
            selected_only: self.selected_only,
            source_filter: if self.include_values {
                filter.into()
            } else {
                String::new()
            },
        };
        definition.validate()?;
        Ok(definition)
    }
}

impl Definition {
    pub fn targets(&self) -> Vec<Target> {
        self.sources.iter().map(|p| p.target.clone()).collect()
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version != 1 {
            return Err("Unsupported investigation version");
        }
        if !(1..=MAX_SOURCES).contains(&self.sources.len())
            || self.name.trim().is_empty()
            || !safe_text(&self.name, 100)
            || !safe_text(&self.source_filter, 512)
            || self
                .sources
                .iter()
                .any(|pin| pin.profile_name.trim().is_empty() || !safe_text(&pin.profile_name, 512))
        {
            return Err(INVALID);
        }
        let mut limits = self.limits.clone();
        let targets = self.targets();
        match &self.criteria {
            Criteria::Search { id_type, id, .. } => {
                if id.as_ref().is_some_and(|value| {
                    !valid_id(value)
                        || value.kind() != id_type.kind()
                        || matches!(value, PropertyValue::String(text) if !safe_text(text,4096))
                }) {
                    return Err(INVALID);
                }
            }
            Criteria::DeadLetters { needs_property } => {
                limits.validate(&targets).map_err(|_| INVALID)?;
                if limits
                    .property
                    .take()
                    .is_some_and(|key| *needs_property || !safe_text(&key, 128))
                {
                    return Err(INVALID);
                }
            }
        }
        // Apply the same target grammar to placeholders and DLQ plans as to
        // complete search queries. No placeholder is ever used for execution.
        Query {
            version: 1,
            targets,
            limits,
            mode: Mode::Message,
            id: PropertyValue::Ulong(0),
        }
        .validate()
        .map_err(|_| INVALID)
    }

    pub fn load(path: &Path) -> Result<Self, &'static str> {
        #[cfg(unix)]
        let file = {
            use rustix::fs::{Mode, OFlags, open};
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            std::fs::File::from(open(path, flags, Mode::empty()).map_err(|_| INPUT)?)
        };
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt as _;
            let file = std::fs::File::options()
                .read(true)
                .share_mode(1)
                .custom_flags(0x0020_0000)
                .open(path)
                .map_err(|_| INPUT)?;
            if winapi_util::file::information(&file)
                .map_err(|_| INPUT)?
                .file_attributes()
                & 0x400
                != 0
            {
                return Err(INPUT);
            }
            file
        };
        let meta = file.metadata().map_err(|_| INPUT)?;
        if !meta.is_file() || meta.len() > MAX_FILE {
            return Err(INPUT);
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| INPUT)?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(INPUT);
        }
        let plan: Self = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
        plan.validate()?;
        // Also reject ignored nested fields in shared transport types.
        if serde_json::from_slice::<serde_json::Value>(&bytes).map_err(|_| INVALID)?
            != serde_json::to_value(&plan).map_err(|_| INVALID)?
        {
            return Err(INVALID);
        }
        Ok(plan)
    }

    pub fn save(&self, path: &Path) -> Result<(), &'static str> {
        self.validate()?;
        let bytes = serde_json::to_vec_pretty(self).map_err(|_| INVALID)?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(INPUT);
        }
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| OUTPUT)?;
        file.write_all(&bytes).map_err(|_| OUTPUT)?;
        file.as_file().sync_all().map_err(|_| OUTPUT)?;
        file.persist_noclobber(path).map_err(|_| OUTPUT)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MessageSource;
    use sift_core::connection::DataScope;

    #[test]
    fn private_grouping_is_omitted_and_changed_bindings_are_blocked() {
        let mut profile = NamespaceProfile::new_connection_string("East".into());
        profile.endpoint = Some(
            "sb://sample.servicebus.windows.net/"
                .parse()
                .expect("endpoint"),
        );
        let target = Target {
            profile: profile.id,
            host: "sample.servicebus.windows.net".into(),
            source: MessageSource::dead_letter(EntityPath::Queue("input".into())),
            broker_count: Some(53),
        };
        let mut config = AppConfig::default();
        config.upsert_profile(profile.clone());
        let settings = Settings {
            name: "Example".into(),
            ..Settings::default()
        };
        let limits = Limits {
            property: Some("private-key".into()),
            ..Limits::default()
        };
        let plan = settings
            .dead_letters(&config, &[target], limits, "private-filter")
            .expect("capture");
        assert!(plan.criteria.needs_input());
        assert!(plan.sources[0].target.broker_count.is_none());
        assert!(
            !serde_json::to_string(&plan)
                .expect("json")
                .contains("private-")
        );
        let pin = &plan.sources[0];
        profile.mark_credential_changed();
        assert!(pin.check_profile(&profile).is_err());
        profile.data_scope = Some(DataScope::Queue {
            name: "other".into(),
        });
        assert_eq!(
            pin.check_profile(&profile),
            Err("Profile scope changed or excludes this source")
        );
        let dir = tempfile::tempdir().expect("fixture");
        let path = dir.path().join("plan.json");
        let raw = serde_json::to_value(&plan).expect("json");
        for (pointer, value) in [
            ("/version", 2),
            ("/limits/total", 0),
            ("/sources/0/target/broker_count", 4),
        ] {
            let mut changed = raw.clone();
            *changed.pointer_mut(pointer).expect("field") = value.into();
            std::fs::write(&path, changed.to_string()).expect("write");
            assert!(Definition::load(&path).is_err());
        }
        let mut changed = raw;
        changed["limits"]["body"] = true.into();
        std::fs::write(&path, changed.to_string()).expect("write");
        assert!(Definition::load(&path).is_err());
        std::fs::write(&path, vec![0; 262_145]).expect("write");
        assert_eq!(Definition::load(&path).expect_err("oversize"), INPUT);
    }
}
