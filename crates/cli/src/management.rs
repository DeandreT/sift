use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Args;
use crossbeam_channel::bounded;
use serde_json::{Map, Value, json};
use sift_backend::{
    BackendError, Command, EntityDescription, EntityInfo, EntityPath, Event, MutationOp,
};
use sift_core::config::{AuthMethod, NamespaceProfile};
use sift_core::connection::NamespaceConnection;
use sift_core::write_confirmation::{WriteEndpoint, authorize_apply};
use sift_mgmt::{
    ImportPolicy, NamespaceExport, QueueProperties, SubscriptionProperties, TopicProperties,
    transfer::{ImportBlock, ImportDecision, ImportDefinition, ImportResult, ImportReview},
};

use crate::driver::{self, Connection, Deadline};
use crate::output::{ErrorKind, Failure, ImportProgress};
use crate::{profile, records};

const MAX_DESCRIPTION_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Args)]
pub struct Approval {
    /// Apply the change. Without this option only a local preview is returned.
    #[arg(long)]
    apply: bool,
    /// Confirm the exact Production target name (namespace for imports).
    #[arg(long, requires = "apply")]
    confirm: Option<String>,
}

impl Approval {
    fn authorize(&self, saved: &NamespaceProfile, actual: &str) -> Result<(), Failure> {
        authorize_apply(
            self.apply,
            None,
            Some(WriteEndpoint {
                actual_name: actual,
                environment: saved.environment,
                typed_name: self.confirm.as_deref(),
            }),
        )
        .map_err(|_| {
            Failure::new(
                ErrorKind::InvalidInput,
                "Applying to a Production target requires its confirmed name.",
            )
        })
    }
}

#[derive(Debug)]
pub enum Management {
    Create {
        path: EntityPath,
        file: Option<PathBuf>,
        approval: Approval,
    },
    Update {
        path: EntityPath,
        file: PathBuf,
        approval: Approval,
    },
    Delete {
        path: EntityPath,
        approval: Approval,
    },
    Export {
        file: PathBuf,
    },
    Import {
        file: PathBuf,
        overwrite: bool,
        review: bool,
        approval: Approval,
    },
}

enum Change {
    Create(Box<EntityDescription>),
    Update {
        path: EntityPath,
        patch: Map<String, Value>,
    },
    Delete(EntityPath),
    Import {
        export: Box<NamespaceExport>,
        policy: ImportPolicy,
    },
}

pub fn run(selector: &str, request: Management, timeout: Duration) -> Result<Vec<Value>, Failure> {
    let (change, approval) = match request {
        Management::Export { file } => {
            return export_namespace(selector, &file, timeout);
        }
        Management::Create {
            path,
            file,
            approval,
        } => {
            let patch = file
                .as_deref()
                .map(read_json)
                .transpose()?
                .unwrap_or_default();
            (
                Change::Create(Box::new(description(&path, None, &patch)?)),
                approval,
            )
        }
        Management::Update {
            path,
            file,
            approval,
        } => {
            let patch = read_json(&file)?;
            if patch.is_empty() {
                return Err(invalid_description());
            }
            // Validate the supplied field names and types even when only previewing.
            description(&path, None, &patch)?;
            (Change::Update { path, patch }, approval)
        }
        Management::Delete { path, approval } => (Change::Delete(path), approval),
        Management::Import {
            file,
            overwrite,
            review,
            approval,
        } => {
            let export: NamespaceExport = serde_json::from_value(Value::Object(read_json(&file)?))
                .map_err(|_| invalid_description())?;
            validate_import(&export)?;
            let policy = if overwrite {
                ImportPolicy::Overwrite
            } else {
                ImportPolicy::Skip
            };
            if review {
                return review_namespace_import(selector, Box::new(export), policy, timeout);
            }
            (
                Change::Import {
                    export: Box::new(export),
                    policy,
                },
                approval,
            )
        }
    };

    if !approval.apply {
        let config = profile::load()?;
        let saved = profile::select(&config, selector)?;
        return Ok(vec![change.preview(saved)]);
    }
    let deadline = Deadline::new(timeout)?;
    let (saved, secret, retry) = driver::management_credentials(selector, &deadline)?;
    let namespace = write_namespace(&saved, &secret)?;
    approval.authorize(&saved, &change.target().unwrap_or(namespace))?;
    let connection = Connection::open(saved, secret, retry, &deadline)?;
    change.apply(&connection, &deadline)
}

pub(crate) fn write_namespace(
    saved: &NamespaceProfile,
    secret: &sift_core::secrets::SecretString,
) -> Result<String, Failure> {
    let namespace = management_namespace(saved, secret, true)?;
    if matches!(saved.auth, AuthMethod::ConnectionString) && saved.endpoint.is_none() {
        return Err(Failure::new(
            ErrorKind::Unsupported,
            "This saved SAS profile does not identify a namespace. Re-save it before applying changes.",
        ));
    }
    Ok(namespace)
}

impl Change {
    fn target(&self) -> Option<String> {
        match self {
            Self::Create(desc) => Some(desc.path().name().to_owned()),
            Self::Update { path, .. } | Self::Delete(path) => Some(path.name().to_owned()),
            Self::Import { .. } => None,
        }
    }

    fn preview(&self, saved: &NamespaceProfile) -> Value {
        let target = match self {
            Self::Create(desc) => records::address(&desc.path()),
            Self::Update { path, .. } | Self::Delete(path) => records::address(path),
            Self::Import { export, policy } => json!({
                "entities": export.entity_count(),
                "overwrite": *policy == ImportPolicy::Overwrite,
            }),
        };
        json!({
            "applied": false, "profile_id": saved.id, "environment": saved.environment,
            "namespace": saved.endpoint.as_ref().and_then(|endpoint| endpoint.host_str()),
            "target": target,
        })
    }

    fn apply(self, connection: &Connection, deadline: &Deadline) -> Result<Vec<Value>, Failure> {
        match self {
            Self::Create(desc) => mutate(
                connection,
                deadline,
                MutationOp::Created,
                &desc.path(),
                |req, ns| Command::CreateEntity {
                    req,
                    ns,
                    desc: *desc,
                },
            ),
            Self::Update { path, patch } => {
                let (current, revision) = get_for_write(connection, &path, deadline)?;
                let desc = description(&path, Some(current), &patch)?;
                mutate(
                    connection,
                    deadline,
                    MutationOp::Updated,
                    &path,
                    |req, ns| Command::UpdateEntityAtRevision {
                        req,
                        ns,
                        desc,
                        revision,
                    },
                )
            }
            Self::Delete(path) => {
                let (_, revision) = get_for_write(connection, &path, deadline)?;
                mutate(
                    connection,
                    deadline,
                    MutationOp::Deleted,
                    &path,
                    |req, ns| Command::DeleteEntityAtRevision {
                        req,
                        ns,
                        path: path.clone(),
                        revision,
                    },
                )
            }
            Self::Import { export, policy } => {
                import_namespace(connection, deadline, export, policy)
            }
        }
    }
}

fn get_for_write(
    connection: &Connection,
    path: &EntityPath,
    deadline: &Deadline,
) -> Result<(EntityInfo, sift_mgmt::EntityRevision), Failure> {
    deadline.check()?;
    let (reply, response) = bounded(1);
    if !connection.handle.try_send(Command::GetEntityForWrite {
        ns: connection.namespace,
        path: path.clone(),
        reply,
    }) {
        return Err(driver::stopped());
    }
    deadline.wait(&response)?.map_err(|error| {
        if error.message == "the service did not provide a strong entity revision" {
            Failure::new(
                ErrorKind::Unsupported,
                "Service Bus did not provide a strong revision; no change was sent.",
            )
        } else {
            driver::broker_failure(&error, false)
        }
    })
}

pub(crate) fn mutate(
    connection: &Connection,
    deadline: &Deadline,
    operation: MutationOp,
    path: &EntityPath,
    command: impl FnOnce(sift_backend::RequestId, sift_backend::NamespaceId) -> Command,
) -> Result<Vec<Value>, Failure> {
    let entity = connection
        .exchange_write(deadline, command, |event, request, namespace| match event {
            Event::Mutated {
                req,
                ns,
                op,
                path: actual,
                result,
            } if req == request && ns == namespace && op == operation && *path == actual => {
                Some(result)
            }
            _ => None,
        })?
        .map_err(|error| match path {
            EntityPath::Rule { .. } => crate::rule::write_error(&error),
            _ => write_failure(&error),
        })?;
    if matches!(path, EntityPath::Rule { .. }) {
        match (operation, &entity) {
            (MutationOp::Deleted, None) => {}
            (MutationOp::Created | MutationOp::Updated, Some(info)) if info.path() == *path => {}
            _ => return Err(Failure::unknown_write()),
        }
    }
    let mut record = entity
        .as_ref()
        .map_or_else(|| records::address(path), records::entity);
    record["applied"] = json!(true);
    Ok(vec![record])
}

fn description(
    path: &EntityPath,
    current: Option<EntityInfo>,
    fields_to_set: &Map<String, Value>,
) -> Result<EntityDescription, Failure> {
    let mut base = match current {
        Some(EntityInfo::Queue(info)) => json!(info.properties),
        Some(EntityInfo::Topic(info)) => json!(info.properties),
        Some(EntityInfo::Subscription(info)) => json!(info.properties),
        Some(EntityInfo::Rule(_)) => return Err(Failure::invalid_target()),
        None => match path {
            EntityPath::Queue(_) => json!(QueueProperties::default()),
            EntityPath::Topic(_) => json!(TopicProperties::default()),
            EntityPath::Subscription { .. } => json!(SubscriptionProperties::default()),
            EntityPath::Rule { .. } => return Err(Failure::invalid_target()),
        },
    };
    let fields = base.as_object_mut().ok_or_else(invalid_description)?;
    fields.insert("name".to_owned(), json!(path.name()));
    if let EntityPath::Subscription { topic, .. } = path {
        fields.insert("topic".to_owned(), json!(topic));
    }
    for (key, value) in fields_to_set {
        let field = fields.get_mut(key).ok_or_else(invalid_description)?;
        if matches!(key.as_str(), "name" | "topic") && field != value {
            return Err(Failure::invalid_target());
        }
        *field = value.clone();
    }
    match path {
        EntityPath::Queue(_) => serde_json::from_value(base).map(EntityDescription::Queue),
        EntityPath::Topic(_) => serde_json::from_value(base).map(EntityDescription::Topic),
        EntityPath::Subscription { .. } => {
            serde_json::from_value(base).map(EntityDescription::Subscription)
        }
        EntityPath::Rule { .. } => return Err(Failure::invalid_target()),
    }
    .map_err(|_| invalid_description())
}

fn management_namespace(
    saved: &NamespaceProfile,
    secret: &sift_core::secrets::SecretString,
    applying: bool,
) -> Result<String, Failure> {
    if matches!(saved.auth, AuthMethod::ConnectionString) {
        let connection = NamespaceConnection::parse(secret.expose()).map_err(|_| {
            Failure::new(
                ErrorKind::InvalidInput,
                "The saved connection string is invalid.",
            )
        })?;
        if applying
            && (connection.use_development_emulator || saved.management_endpoint.is_some())
            && saved.management_endpoint.as_ref() != Some(&connection.https_base())
        {
            return Err(Failure::new(
                ErrorKind::Conflict,
                "The saved profile does not match this emulator management endpoint. Re-save its SAS credential before applying changes.",
            ));
        }
        Ok(connection.fully_qualified_namespace)
    } else {
        saved
            .endpoint
            .as_ref()
            .and_then(|endpoint| endpoint.host_str())
            .map(str::to_owned)
            .ok_or_else(Failure::invalid_profile)
    }
}

fn export_namespace(selector: &str, file: &Path, timeout: Duration) -> Result<Vec<Value>, Failure> {
    let parent = file
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if file == Path::new("-") || file.exists() {
        return Err(Failure::new(
            ErrorKind::InvalidInput,
            "Use a new output path for the namespace export.",
        ));
    }
    let deadline = Deadline::new(timeout)?;
    let (saved, secret, retry) = driver::management_credentials(selector, &deadline)?;
    management_namespace(&saved, &secret, false)?;
    let connection = Connection::open(saved, secret, retry, &deadline)?;
    let (reply, response) = bounded(1);
    deadline.check()?;
    if !connection.handle.try_send(Command::ReadNamespaceExport {
        ns: connection.namespace,
        reply,
    }) {
        return Err(driver::stopped());
    }
    let export = deadline
        .wait(&response)?
        .map_err(|error| driver::broker_failure(&error, false))?;
    let failure = || Failure::new(ErrorKind::Failed, "Could not save the namespace export.");
    let mut output = tempfile::NamedTempFile::new_in(parent).map_err(|_| failure())?;
    serde_json::to_writer_pretty(&mut output, &export).map_err(|_| failure())?;
    output.persist_noclobber(file).map_err(|_| failure())?;
    Ok(vec![json!({"exported": export.entity_count()})])
}

fn review_namespace_import(
    selector: &str,
    export: Box<NamespaceExport>,
    policy: ImportPolicy,
    timeout: Duration,
) -> Result<Vec<Value>, Failure> {
    let deadline = Deadline::new(timeout)?;
    let (saved, secret, retry) = driver::management_credentials(selector, &deadline)?;
    let namespace = management_namespace(&saved, &secret, false)?;
    let profile_id = saved.id;
    let environment = saved.environment;
    let connection = Connection::open(saved, secret, retry, &deadline)?;
    let review = read_import_review(&connection, &deadline, export, policy)?;
    Ok(vec![json!({
        "applied": false, "profile_id": profile_id, "namespace": namespace, "environment": environment,
        "overwrite": policy == ImportPolicy::Overwrite, "can_apply": review.can_apply(), "rows": review.rows(),
    })])
}

fn read_import_review(
    connection: &Connection,
    deadline: &Deadline,
    export: Box<NamespaceExport>,
    policy: ImportPolicy,
) -> Result<ImportReview, Failure> {
    let (reply, response) = bounded(1);
    deadline.check()?;
    if !connection
        .handle
        .try_send(Command::ReadNamespaceImportReview {
            ns: connection.namespace,
            export,
            policy,
            reply,
        })
    {
        return Err(driver::stopped());
    }
    deadline
        .wait(&response)?
        .map_err(|error| driver::broker_failure(&error, false))
}

fn import_namespace(
    connection: &Connection,
    deadline: &Deadline,
    export: Box<NamespaceExport>,
    policy: ImportPolicy,
) -> Result<Vec<Value>, Failure> {
    let review = read_import_review(connection, deadline, export, policy)?;
    let blocked = review.rows().iter().find_map(|row| match row.decision {
        ImportDecision::Blocked(reason) => Some(reason),
        _ => None,
    });
    let (reply, response) = bounded(1);
    deadline.check()?;
    if !connection.handle.try_send(Command::ApplyNamespaceImport {
        ns: connection.namespace,
        review: Box::new(review),
        deadline: deadline.until,
        reply,
    }) {
        return Err(driver::stopped());
    }
    driver::set_receipt_at_risk(true);
    let applied = match deadline.wait(&response) {
        // The worker stops at the same deadline. Allow the bounded shutdown
        // grace for the already-classified receipt, rather than losing it.
        Err(failure) if matches!(failure.kind, ErrorKind::Timeout) => response
            .recv_timeout(driver::SHUTDOWN_GRACE)
            .map_err(|_| Failure::unknown_write())?,
        result => result.map_err(|_| Failure::unknown_write())?,
    }
    .map_err(|error| write_failure(&error))?;
    import_receipt(applied, blocked)
}

fn import_receipt(
    applied: sift_mgmt::transfer::ImportReceipt,
    blocked: Option<ImportBlock>,
) -> Result<Vec<Value>, Failure> {
    let mut progress = ImportProgress {
        created: 0,
        updated: 0,
        skipped: 0,
        errors: 0,
    };
    let conflict = applied
        .rows
        .iter()
        .any(|row| row.result == ImportResult::Conflict);
    let mut rows = Vec::with_capacity(applied.rows.len());
    for row in applied.rows {
        match row.result {
            ImportResult::Created => progress.created += 1,
            ImportResult::Updated => progress.updated += 1,
            ImportResult::Unchanged | ImportResult::Skipped => progress.skipped += 1,
            _ => progress.errors += 1,
        }
        let path = match row.definition {
            ImportDefinition::Queue(q) => EntityPath::Queue(q.name),
            ImportDefinition::Topic(t) => EntityPath::Topic(t.name),
            ImportDefinition::Subscription(s) => EntityPath::Subscription {
                topic: s.topic,
                name: s.name,
            },
            ImportDefinition::Rule(r) => EntityPath::Rule {
                topic: r.topic,
                subscription: r.subscription,
                name: r.name,
            },
        };
        rows.push(json!({"target": records::address(&path), "result": row.result}));
    }
    let mut failure = match blocked {
        Some(ImportBlock::RuleReplacementUnavailable | ImportBlock::InitialRuleUnavailable) => {
            Failure::new(
                ErrorKind::Unsupported,
                "Import cannot safely apply the requested subscription rule.",
            )
        }
        Some(ImportBlock::ForwardingTargetMissing) => Failure::new(
            ErrorKind::Unsupported,
            "Create the forwarding destination before importing the source.",
        ),
        Some(ImportBlock::LookupDenied) => Failure::new(
            ErrorKind::Authorization,
            "Namespace import was denied during the destination review.",
        ),
        Some(ImportBlock::LookupUnverified) => Failure::new(
            ErrorKind::Failed,
            "Namespace import could not verify the destination.",
        ),
        Some(ImportBlock::SubscriptionDisappeared) => Failure::new(
            ErrorKind::Conflict,
            "The subscription disappeared during review. Refresh before retrying.",
        ),
        Some(ImportBlock::MissingRevision) => Failure::new(
            ErrorKind::Unsupported,
            "Namespace import made no changes: a strong destination revision was unavailable.",
        ),
        None if conflict && progress.created == 0 && progress.updated == 0 => Failure::new(
            ErrorKind::Conflict,
            "The destination changed during import; refresh before retrying.",
        ),
        None if progress.errors == 0 => {
            return Ok(vec![json!({
                "applied": progress.created != 0 || progress.updated != 0, "created": progress.created, "updated": progress.updated, "skipped": progress.skipped,
                "errors": progress.errors, "rows": rows,
            })]);
        }
        None => Failure::new(
            ErrorKind::PartialOrUnknown,
            "Namespace import stopped; review the per-entity results before retrying.",
        ),
    };
    failure.import_progress = Some(progress);
    failure.import_rows = Some(rows);
    Err(failure)
}

fn validate_import(export: &NamespaceExport) -> Result<(), Failure> {
    export
        .validate_version()
        .map_err(|_| invalid_description())?;
    export
        .validate_contents()
        .map_err(|_| invalid_description())
}

fn read_json(file: &Path) -> Result<Map<String, Value>, Failure> {
    let mut bytes = Vec::new();
    if file == Path::new("-") {
        io::stdin()
            .lock()
            .take(MAX_DESCRIPTION_BYTES + 1)
            .read_to_end(&mut bytes)
    } else {
        File::open(file)
            .and_then(|file| file.take(MAX_DESCRIPTION_BYTES + 1).read_to_end(&mut bytes))
    }
    .map_err(|_| invalid_description())?;
    if bytes.len() as u64 > MAX_DESCRIPTION_BYTES {
        return Err(invalid_description());
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid_description())
}

const fn invalid_description() -> Failure {
    Failure::new(
        ErrorKind::InvalidInput,
        "Provide a valid Sift management JSON file up to 16 MiB.",
    )
}

pub(crate) fn write_failure(error: &BackendError) -> Failure {
    let classified = driver::broker_failure(error, false);
    match classified.kind {
        ErrorKind::Authorization | ErrorKind::NotFound => return classified,
        _ => {}
    }
    if error.message.starts_with("conflict:")
        || error.message.starts_with("The entity status changed.")
        || error.message == "the entity revision changed"
    {
        Failure::new(
            ErrorKind::Conflict,
            "The entity already exists or changed; refresh it before retrying.",
        )
    } else if error.message == sift_mgmt::MgmtError::RevisionUnavailable.to_string() {
        Failure::new(
            ErrorKind::Unsupported,
            "The service did not provide a strong revision. No entity write was attempted.",
        )
    } else if error.message == sift_mgmt::MgmtError::RuleReplacementUnavailable.to_string() {
        Failure::new(
            ErrorKind::Unsupported,
            "Import cannot safely replace an existing rule. No import writes were attempted.",
        )
    } else if error.message == sift_mgmt::MgmtError::InitialRuleUnavailable.to_string() {
        Failure::new(
            ErrorKind::Unsupported,
            "Creating a subscription requires its exported match-all $Default rule. No import writes were attempted.",
        )
    } else if error
        .message
        .starts_with("the request was rejected as invalid:")
    {
        Failure::new(
            ErrorKind::InvalidInput,
            "Service Bus rejected the entity description.",
        )
    } else {
        Failure::unknown_write()
    }
}
