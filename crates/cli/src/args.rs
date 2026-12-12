use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use sift_backend::{EntityPath, MessageSource, MessageSubQueue, ReplayMode, ReplayTarget};

use crate::management::{Approval, Management};
use crate::output::Failure;
use crate::profile_edit::ProfileEdit;

pub const MAX_PEEK: u32 = 250;
pub const DEFAULT_TIMEOUT_MS: u64 = 15_000;
pub const MAX_TIMEOUT_MS: u64 = 120_000;

#[derive(Debug, Parser)]
#[command(version, about, disable_help_subcommand = true)]
pub struct Cli {
    /// Output format for command results.
    #[arg(long, global = true, value_enum, default_value = "json")]
    pub output: Output,
    /// Overall deadline for a remote read, in milliseconds.
    #[arg(
        long, global = true, default_value_t = DEFAULT_TIMEOUT_MS,
        value_parser = clap::value_parser!(u64).range(1..=MAX_TIMEOUT_MS)
    )]
    pub timeout_ms: u64,
    #[command(subcommand)]
    verb: Verb,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Output {
    Json,
    Jsonl,
}

#[derive(Debug, Subcommand)]
enum Verb {
    /// Describe commands and machine-output schemas without connecting.
    Capabilities,
    /// Inspect, verify, or edit saved profiles.
    #[command(subcommand)]
    Profile(ProfileEdit),
    /// Inspect or manage broker entities using a saved profile.
    #[command(subcommand)]
    Entity(Entity),
    /// Transfer a namespace's entity configuration.
    #[command(subcommand)]
    Namespace(Namespace),
    /// Inspect messages and validate message templates.
    #[command(subcommand)]
    Message(Message),
}

#[derive(Debug, Subcommand)]
enum Entity {
    /// List queues, topics, subscriptions of a topic, or rules of a subscription.
    List {
        #[arg(long)]
        profile: String,
        #[arg(long, value_enum, default_value = "queue")]
        kind: EntityKind,
        #[arg(long)]
        topic: Option<String>,
        #[arg(long)]
        subscription: Option<String>,
    },
    /// Read one explicitly addressed entity.
    Get {
        #[arg(long)]
        profile: String,
        #[command(flatten)]
        target: EntityTarget,
    },
    /// Create a queue, topic, or subscription with an optional JSON description.
    Create {
        #[command(flatten)]
        address: ManagementTarget,
        #[arg(long)]
        file: Option<PathBuf>,
        #[command(flatten)]
        approval: Approval,
    },
    /// Patch a queue, topic, or subscription from a JSON description.
    Update {
        #[command(flatten)]
        address: ManagementTarget,
        #[arg(long)]
        file: PathBuf,
        #[command(flatten)]
        approval: Approval,
    },
    /// Delete an explicitly addressed queue, topic, or subscription.
    Delete {
        #[command(flatten)]
        address: ManagementTarget,
        #[command(flatten)]
        approval: Approval,
    },
}

#[derive(Debug, Args)]
struct ManagementTarget {
    #[arg(long)]
    profile: String,
    #[command(flatten)]
    target: EntityTarget,
}

#[derive(Debug, Subcommand)]
enum Namespace {
    /// Export management descriptions to a version 1 Sift JSON file.
    Export {
        #[arg(long)]
        profile: String,
        #[arg(long)]
        file: PathBuf,
    },
    /// Import a Sift namespace file; leave existing entities alone by default.
    Import {
        #[arg(long)]
        profile: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        overwrite: bool,
        #[command(flatten)]
        approval: Approval,
    },
}

#[derive(Debug, Subcommand)]
enum Message {
    /// Peek one bounded page from a queue or a topic subscription.
    Peek {
        #[arg(long)]
        profile: String,
        #[command(flatten)]
        target: EntityTarget,
        #[arg(long, value_enum, default_value = "main")]
        source: Source,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_PEEK)))]
        limit: u32,
        /// Start at or after this decimal sequence number.
        #[arg(long, allow_negative_numbers = true)]
        from_sequence: Option<i64>,
        /// Include an explicitly encoded body; by default only metadata is returned.
        #[arg(long)]
        include_payload: bool,
    },
    /// Validate one Sift message template without connecting to a broker.
    Validate {
        /// Path to a message template, or "-" for standard input.
        #[arg(long, value_name = "FILE")]
        file: PathBuf,
    },
    /// Preview or explicitly apply a single-message send.
    Send(Publish),
    /// Preview or explicitly apply a JSONL or JSON-array batch send.
    Batch(Publish),
    /// Preview or explicitly copy or move a bounded set of ordinary dead letters.
    Replay(Replay),
}

#[derive(Debug, Args)]
pub struct Publish {
    #[arg(long)]
    pub profile: String,
    #[command(flatten)]
    target: EntityTarget,
    /// Path to a template file, or "-" for standard input.
    #[arg(long, value_name = "FILE")]
    pub file: PathBuf,
    /// On apply, read a SAS connection string for a saved loopback emulator from redirected stdin.
    #[arg(long)]
    pub emulator_connection_string_stdin: bool,
    /// Send to the broker. Without this flag, show a preview.
    #[arg(long)]
    pub apply: bool,
    /// Type the actual queue or topic name when applying to Production.
    #[arg(long, requires = "apply")]
    pub confirm_destination: Option<String>,
}

impl Publish {
    pub fn destination(&self) -> Result<EntityPath, Failure> {
        let target = self.target.clone().path()?;
        if !ReplayTarget::valid_entity(&target) {
            return Err(Failure::invalid_target());
        }
        Ok(target)
    }
}

#[derive(Debug, Args)]
pub struct Replay {
    #[arg(long)]
    pub profile: String,
    #[command(flatten)]
    source: EntityTarget,
    #[arg(
        long,
        conflicts_with = "to_topic",
        required_unless_present = "to_topic"
    )]
    to_queue: Option<String>,
    #[arg(long, required_unless_present = "to_queue")]
    to_topic: Option<String>,
    /// Saved profile for the destination. Defaults to the source profile.
    #[arg(long)]
    pub destination_profile: Option<String>,
    /// Copy leaves originals untouched. Move requests completion after confirmed publication.
    #[arg(long, value_enum)]
    mode: ReplayModeArg,
    /// Maximum number of available dead-letter messages to recover.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_PEEK)))]
    pub limit: u32,
    /// Optional JSON property overrides file, or "-" for standard input.
    #[arg(long)]
    pub overrides: Option<PathBuf>,
    /// Receive and replay. Without this flag, show a preview.
    #[arg(long)]
    pub apply: bool,
    /// Type the actual source entity name when applying to Production.
    #[arg(long, requires = "apply")]
    pub confirm_source: Option<String>,
    /// Type the actual destination entity name when applying to Production.
    #[arg(long, requires = "apply")]
    pub confirm_destination: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ReplayModeArg {
    Copy,
    Move,
}

impl Replay {
    pub fn route(&self) -> Result<(MessageSource, EntityPath), Failure> {
        let source = MessageSource::dead_letter(self.source.clone().path()?);
        let target = match (&self.to_queue, &self.to_topic) {
            (Some(queue), None) => EntityPath::Queue(queue.clone()),
            (None, Some(topic)) => EntityPath::Topic(topic.clone()),
            _ => return Err(Failure::invalid_target()),
        };
        if source
            .replay_destination()
            .is_none_or(|parent| !ReplayTarget::valid_entity(&parent))
            || !ReplayTarget::valid_entity(&target)
        {
            return Err(Failure::invalid_target());
        }
        Ok((source, target))
    }

    pub const fn mode(&self) -> ReplayMode {
        match self.mode {
            ReplayModeArg::Copy => ReplayMode::Copy,
            ReplayModeArg::Move => ReplayMode::Move,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum EntityKind {
    Queue,
    Topic,
    Subscription,
    Rule,
}

#[derive(Debug, Clone, Args)]
struct EntityTarget {
    #[arg(long, conflicts_with_all = ["topic", "subscription", "rule"])]
    queue: Option<String>,
    #[arg(long, required_unless_present = "queue")]
    topic: Option<String>,
    #[arg(long, requires = "topic")]
    subscription: Option<String>,
    #[arg(long, requires = "subscription")]
    rule: Option<String>,
}

impl EntityTarget {
    fn path(self) -> Result<EntityPath, Failure> {
        match (self.queue, self.topic, self.subscription, self.rule) {
            (Some(queue), None, None, None) => Ok(EntityPath::Queue(name(queue, true)?)),
            (None, Some(topic), None, None) => Ok(EntityPath::Topic(name(topic, true)?)),
            (None, Some(topic), Some(subscription), None) => Ok(EntityPath::Subscription {
                topic: name(topic, true)?,
                name: name(subscription, false)?,
            }),
            (None, Some(topic), Some(subscription), Some(rule)) => Ok(EntityPath::Rule {
                topic: name(topic, true)?,
                subscription: name(subscription, false)?,
                name: name(rule, false)?,
            }),
            _ => Err(Failure::invalid_target()),
        }
    }
}

pub(crate) fn name(value: String, path_allowed: bool) -> Result<String, Failure> {
    if (!path_allowed && value.contains('/'))
        || value.split('/').any(|part| {
            part.is_empty()
                || matches!(part, "." | "..")
                || matches!(
                    part.to_ascii_lowercase().as_str(),
                    "$deadletterqueue" | "$transfer" | "$management"
                )
        })
        || value
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\\' | '%' | '?' | '#'))
    {
        return Err(Failure::invalid_target());
    }
    Ok(value)
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Source {
    Main,
    DeadLetter,
    TransferDeadLetter,
}

impl From<Source> for MessageSubQueue {
    fn from(source: Source) -> Self {
        match source {
            Source::Main => Self::Main,
            Source::DeadLetter => Self::DeadLetter,
            Source::TransferDeadLetter => Self::TransferDeadLetter,
        }
    }
}

#[derive(Debug)]
pub enum Listing {
    Queues,
    Topics,
    Subscriptions(String),
    Rules { topic: String, subscription: String },
}

#[derive(Debug)]
pub enum Read {
    List(Listing),
    Get(EntityPath),
    Peek {
        source: MessageSource,
        from_sequence: Option<i64>,
        limit: u32,
        include_payload: bool,
    },
}

#[derive(Debug)]
pub enum Action {
    Capabilities,
    Profile(ProfileEdit),
    ValidateTemplate(PathBuf),
    Send(Publish),
    Batch(Publish),
    Replay(Replay),
    Manage {
        profile: String,
        request: Management,
    },
    Remote {
        profile: String,
        read: Read,
    },
}

impl Cli {
    pub const fn command_name(&self) -> &'static str {
        match self.verb {
            Verb::Capabilities => "capabilities",
            Verb::Profile(ref command) => command.command_name(),
            Verb::Entity(Entity::List { .. }) => "entity.list",
            Verb::Entity(Entity::Get { .. }) => "entity.get",
            Verb::Entity(Entity::Create { .. }) => "entity.create",
            Verb::Entity(Entity::Update { .. }) => "entity.update",
            Verb::Entity(Entity::Delete { .. }) => "entity.delete",
            Verb::Namespace(Namespace::Export { .. }) => "namespace.export",
            Verb::Namespace(Namespace::Import { .. }) => "namespace.import",
            Verb::Message(Message::Peek { .. }) => "message.peek",
            Verb::Message(Message::Validate { .. }) => "message.validate",
            Verb::Message(Message::Send(_)) => "message.send",
            Verb::Message(Message::Batch(_)) => "message.batch",
            Verb::Message(Message::Replay(_)) => "message.replay",
        }
    }

    pub fn action(self) -> Result<Action, Failure> {
        let (profile, read) = match self.verb {
            Verb::Capabilities => return Ok(Action::Capabilities),
            Verb::Profile(command) => return Ok(Action::Profile(command)),
            Verb::Message(Message::Validate { file }) => return Ok(Action::ValidateTemplate(file)),
            Verb::Message(Message::Send(publish)) => return Ok(Action::Send(publish)),
            Verb::Message(Message::Batch(publish)) => return Ok(Action::Batch(publish)),
            Verb::Message(Message::Replay(replay)) => return Ok(Action::Replay(replay)),
            Verb::Entity(Entity::List {
                profile,
                kind,
                topic,
                subscription,
            }) => {
                let listing = match (kind, topic, subscription) {
                    (EntityKind::Queue, None, None) => Listing::Queues,
                    (EntityKind::Topic, None, None) => Listing::Topics,
                    (EntityKind::Subscription, Some(topic), None) => {
                        Listing::Subscriptions(name(topic, true)?)
                    }
                    (EntityKind::Rule, Some(topic), Some(subscription)) => Listing::Rules {
                        topic: name(topic, true)?,
                        subscription: name(subscription, false)?,
                    },
                    _ => return Err(Failure::invalid_target()),
                };
                (profile, Read::List(listing))
            }
            Verb::Entity(Entity::Get { profile, target }) => (profile, Read::Get(target.path()?)),
            Verb::Entity(Entity::Create {
                address,
                file,
                approval,
            }) => {
                return address.action(|path| Management::Create {
                    path,
                    file,
                    approval,
                });
            }
            Verb::Entity(Entity::Update {
                address,
                file,
                approval,
            }) => {
                return address.action(|path| Management::Update {
                    path,
                    file,
                    approval,
                });
            }
            Verb::Entity(Entity::Delete { address, approval }) => {
                return address.action(|path| Management::Delete { path, approval });
            }
            Verb::Namespace(command) => return command.action(),
            Verb::Message(Message::Peek {
                profile,
                target,
                source,
                limit,
                from_sequence,
                include_payload,
            }) => {
                let entity = target.path()?;
                if !matches!(
                    entity,
                    EntityPath::Queue(_) | EntityPath::Subscription { .. }
                ) {
                    return Err(Failure::invalid_target());
                }
                (
                    profile,
                    Read::Peek {
                        source: MessageSource {
                            entity,
                            sub_queue: source.into(),
                        },
                        from_sequence,
                        limit,
                        include_payload,
                    },
                )
            }
        };
        if profile.trim().is_empty() {
            return Err(Failure::invalid_profile());
        }
        Ok(Action::Remote { profile, read })
    }
}

impl ManagementTarget {
    fn action(self, request: impl FnOnce(EntityPath) -> Management) -> Result<Action, Failure> {
        let path = self.target.path()?;
        if matches!(path, EntityPath::Rule { .. }) {
            return Err(Failure::invalid_target());
        }
        management_action(self.profile, request(path))
    }
}

impl Namespace {
    fn action(self) -> Result<Action, Failure> {
        match self {
            Self::Export { profile, file } => {
                management_action(profile, Management::Export { file })
            }
            Self::Import {
                profile,
                file,
                overwrite,
                approval,
            } => management_action(
                profile,
                Management::Import {
                    file,
                    overwrite,
                    approval,
                },
            ),
        }
    }
}

fn management_action(profile: String, request: Management) -> Result<Action, Failure> {
    if profile.trim().is_empty() {
        return Err(Failure::invalid_profile());
    }
    Ok(Action::Manage { profile, request })
}
