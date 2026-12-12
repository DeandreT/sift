use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Subcommand};
use serde::Deserialize;
use serde_json::{Value, json};
use sift_backend::bridge::ManagementFailure;
use sift_backend::{
    BackendError, Command as BackendCommand, EntityDescription, EntityPath, MutationOp,
};
use sift_core::message_file::MessageFile;
use sift_core::write_confirmation::{ApplyError, WriteEndpoint, authorize_apply};
use sift_mgmt::rule_preview::{FilterSample, PreparedFilter, PreviewError};
use sift_mgmt::{RuleFilter, RuleProperties};

use crate::args::{Listing, Read, name};
use crate::driver::{self, Connection, Deadline};
use crate::management;
use crate::output::{ErrorKind, Failure};

const MAX_DEFINITION_BYTES: u64 = 128 * 1024;
const MAX_SAMPLE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// List the saved rules for a subscription.
    List {
        #[command(flatten)]
        target: RuleParent,
    },
    /// Show a saved rule's filter, types, and SQL action.
    Show {
        #[command(flatten)]
        target: Address,
    },
    /// Evaluate a filter locally using metadata from a Sift message template.
    Preview {
        /// Rule definition JSON path, or "-" for standard input.
        #[arg(long, value_name = "FILE")]
        definition: PathBuf,
        /// Sift message template path, or "-" for standard input.
        #[arg(long, value_name = "FILE")]
        sample: PathBuf,
    },
    /// Create a subscription rule with an explicit apply.
    Create {
        #[command(flatten)]
        target: WriteTarget,
        /// Rule definition JSON path, or "-" for standard input.
        #[arg(long, value_name = "FILE")]
        definition: PathBuf,
    },
    /// Replace a subscription rule and attempt verified rollback on rejection.
    Edit {
        #[command(flatten)]
        target: WriteTarget,
        /// Full replacement definition JSON path, or "-" for standard input.
        #[arg(long, value_name = "FILE")]
        definition: PathBuf,
    },
    /// Delete one saved subscription rule.
    #[command(visible_alias = "remove")]
    Delete {
        #[command(flatten)]
        target: WriteTarget,
    },
}

#[derive(Debug, Args)]
pub struct RuleParent {
    #[arg(long)]
    profile: String,
    #[arg(long)]
    topic: String,
    #[arg(long)]
    subscription: String,
}

impl RuleParent {
    fn resolve(self) -> Result<(String, String, String), Failure> {
        if self.profile.trim().is_empty() {
            return Err(Failure::invalid_profile());
        }
        Ok((
            self.profile,
            name(self.topic, true)?,
            name(self.subscription, false)?,
        ))
    }
}

#[derive(Debug, Args)]
pub struct Address {
    #[command(flatten)]
    subscription: RuleParent,
    #[arg(long)]
    rule: String,
}

impl Address {
    fn resolve(self) -> Result<(String, EntityPath), Failure> {
        let (profile, topic, subscription) = self.subscription.resolve()?;
        Ok((
            profile,
            EntityPath::Rule {
                topic,
                subscription,
                name: name(self.rule, false)?,
            },
        ))
    }
}

#[derive(Debug, Args)]
pub struct WriteTarget {
    #[command(flatten)]
    address: Address,
    /// Explicitly authorize the write.
    #[arg(long)]
    apply: bool,
    /// Type the rule name when using a Production profile.
    #[arg(long)]
    confirm_target: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Definition {
    filter: RuleFilter,
    action: Option<String>,
}

enum Write {
    Create(Definition),
    Edit(Definition),
    Delete,
}

impl Write {
    const fn operation(&self) -> MutationOp {
        match self {
            Self::Create(_) => MutationOp::Created,
            Self::Edit(_) => MutationOp::Updated,
            Self::Delete => MutationOp::Deleted,
        }
    }
}

impl Command {
    pub const fn name(&self) -> &'static str {
        match self {
            Self::List { .. } => "rule.list",
            Self::Show { .. } => "rule.show",
            Self::Preview { .. } => "rule.preview",
            Self::Create { .. } => "rule.create",
            Self::Edit { .. } => "rule.edit",
            Self::Delete { .. } => "rule.delete",
        }
    }

    pub fn run(self, timeout: Duration) -> Result<Vec<Value>, Failure> {
        match self {
            Self::List { target } => {
                let (profile, topic, subscription) = target.resolve()?;
                driver::remote(
                    &profile,
                    Read::List(Listing::Rules {
                        topic,
                        subscription,
                    }),
                    timeout,
                )
            }
            Self::Show { target } => {
                let (profile, path) = target.resolve()?;
                driver::remote(&profile, Read::Get(path), timeout)
            }
            Self::Preview { definition, sample } => preview(&definition, &sample),
            Self::Create { target, definition } => target.run(timeout, || {
                load_authoring_definition(&definition).map(Write::Create)
            }),
            Self::Edit { target, definition } => target.run(timeout, || {
                load_authoring_definition(&definition).map(Write::Edit)
            }),
            Self::Delete { target } => target.run(timeout, || Ok(Write::Delete)),
        }
    }
}

impl WriteTarget {
    fn run(
        self,
        timeout: Duration,
        operation: impl FnOnce() -> Result<Write, Failure>,
    ) -> Result<Vec<Value>, Failure> {
        if !self.apply {
            return Err(apply_error(ApplyError::ApplyRequired));
        }
        let (selector, path) = self.address.resolve()?;
        let EntityPath::Rule {
            topic,
            subscription,
            name,
        } = &path
        else {
            return Err(Failure::invalid_target());
        };
        let operation = operation()?;
        let kind = operation.operation();
        let deadline = Deadline::new(timeout)?;
        let (profile, secret, retry) = driver::management_credentials(&selector, &deadline)?;
        management::write_namespace(&profile, &secret)?;
        authorize_apply(
            self.apply,
            None,
            Some(WriteEndpoint {
                actual_name: name,
                environment: profile.environment,
                typed_name: self.confirm_target.as_deref(),
            }),
        )
        .map_err(apply_error)?;
        let connection = Connection::open_write(profile, secret, retry, &deadline, None)?;
        management::mutate(
            &connection,
            &deadline,
            kind,
            &path,
            |req, ns| match operation {
                Write::Create(definition) | Write::Edit(definition) => {
                    let desc = EntityDescription::Rule(RuleProperties {
                        topic: topic.clone(),
                        subscription: subscription.clone(),
                        name: name.clone(),
                        filter: definition.filter,
                        action: definition.action,
                    });
                    if kind == MutationOp::Created {
                        BackendCommand::CreateEntity { req, ns, desc }
                    } else {
                        BackendCommand::UpdateEntity { req, ns, desc }
                    }
                }
                Write::Delete => BackendCommand::DeleteEntity {
                    req,
                    ns,
                    path: path.clone(),
                },
            },
        )
    }
}

fn apply_error(error: ApplyError) -> Failure {
    match error {
        ApplyError::ApplyRequired => invalid("A rule write requires --apply."),
        ApplyError::ConfirmSource | ApplyError::ConfirmDestination => {
            invalid("Use --confirm-target with the Production rule name.")
        }
        _ => Failure::invalid_target(),
    }
}

pub(crate) fn write_error(error: &BackendError) -> Failure {
    match error.management_failure {
        Some(ManagementFailure::Authorization) => Failure::new(
            ErrorKind::Authorization,
            "The saved profile is not authorized to manage rules.",
        ),
        Some(ManagementFailure::NotFound) => Failure::new(
            ErrorKind::NotFound,
            "The requested rule or parent was not found.",
        ),
        Some(ManagementFailure::Rejected) => {
            Failure::new(ErrorKind::Failed, "The rule change was rejected.")
        }
        Some(ManagementFailure::RuleReadFailed) => Failure::new(
            ErrorKind::Failed,
            "The saved rule could not be read. No change was sent.",
        ),
        Some(ManagementFailure::RuleStale) => Failure::new(
            ErrorKind::Failed,
            "The saved rule changed or disappeared. Read the current rule before editing.",
        ),
        Some(ManagementFailure::RuleRestored) => Failure::new(
            ErrorKind::RuleReplacementRestored,
            "The replacement failed. The original rule was restored.",
        ),
        Some(ManagementFailure::RuleRestorationFailed) => Failure::new(
            ErrorKind::RuleRestorationFailed,
            "The replacement and restoration failed. Read the current subscription rules before retrying.",
        ),
        Some(ManagementFailure::Uncertain) | None => Failure::unknown_write(),
    }
}

fn preview(definition: &Path, sample: &Path) -> Result<Vec<Value>, Failure> {
    if definition == Path::new("-") && sample == Path::new("-") {
        return Err(invalid(
            "Only one rule preview input can use standard input.",
        ));
    }
    let Definition { filter, action } = load_definition(definition)?;
    let filter = PreparedFilter::new(&filter).map_err(|error| preview_error(&error))?;
    let text = read_text(sample, MAX_SAMPLE_BYTES)?;
    let message = MessageFile::from_json(&text)
        .and_then(|file| file.to_outbound())
        .map_err(|_| invalid("Expected a valid Sift message template."))?;
    let result = filter
        .preview(&FilterSample::from(&message))
        .map_err(|error| preview_error(&error))?;
    Ok(vec![json!({
        "matches": result.matches,
        "explanation": result.explanation,
        "action_ignored": action.is_some(),
    })])
}

fn load_definition(path: &Path) -> Result<Definition, Failure> {
    let text = read_text(path, MAX_DEFINITION_BYTES)?;
    serde_json::from_str(&text).map_err(|_| invalid("Expected a valid rule definition."))
}

fn load_authoring_definition(path: &Path) -> Result<Definition, Failure> {
    let definition = load_definition(path)?;
    definition
        .filter
        .validate_for_authoring()
        .map_err(|_| invalid("The Correlation filter contains invalid fields or types."))?;
    if matches!(&definition.filter, RuleFilter::Sql { expression } if expression.trim().is_empty())
    {
        return Err(invalid("The SQL filter expression cannot be empty."));
    }
    Ok(definition)
}

fn read_text(path: &Path, limit: u64) -> Result<String, Failure> {
    let mut bytes = Vec::new();
    let result = if path == Path::new("-") {
        io::stdin().lock().take(limit + 1).read_to_end(&mut bytes)
    } else {
        File::open(path).and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
    };
    result.map_err(|_| invalid("Could not read the rule input."))?;
    if bytes.len() as u64 > limit {
        return Err(invalid("The rule input exceeds its size limit."));
    }
    if bytes.starts_with(b"\xef\xbb\xbf") {
        bytes.drain(..3);
    }
    String::from_utf8(bytes).map_err(|_| invalid("Rule input must be UTF-8 JSON."))
}

const fn invalid(message: &'static str) -> Failure {
    Failure::new(ErrorKind::InvalidInput, message)
}

fn preview_error(error: &PreviewError) -> Failure {
    match error {
        PreviewError::Invalid(_) => invalid("The filter is invalid."),
        PreviewError::Unsupported(_) => Failure::new(
            ErrorKind::Unsupported,
            "The filter uses a feature that local preview does not support.",
        ),
        PreviewError::Evaluation(_) => {
            invalid("The filter cannot be evaluated against this sample.")
        }
        PreviewError::Limit(_) | PreviewError::WorkLimit => {
            invalid("The filter or sample exceeds local evaluation limits.")
        }
    }
}
