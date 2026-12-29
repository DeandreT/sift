use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use sift_backend::{EntityPath, MessageSource, MessageSubQueue, ReplayMode, ReplayTarget};

use crate::lock_session::{Approval as LockApproval, LOCK_LIMIT, Settlement};
use crate::management::{Approval, Management};
use crate::output::{ErrorKind, Failure};
use crate::profile_edit::ProfileEdit;
use crate::settings::Settings;
use crate::{dashboard, triage, views::View};

pub const MAX_DEMO_EVENTS: u32 = 250;
pub const MAX_PEEK: u32 = 250;
pub const DEFAULT_TIMEOUT_MS: u64 = 15_000;
pub const MAX_TIMEOUT_MS: u64 = 120_000;

#[derive(Debug, Parser)]
#[command(version, about, disable_help_subcommand = true)]
pub struct Cli {
    /// Output format for command results.
    #[arg(long, global = true, value_enum, default_value = "json")]
    pub output: Output,
    /// Deadline for a remote operation, in milliseconds.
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
    /// Explore the seeded offline sandbox without loading a profile.
    Demo(Demo),
    /// Describe commands and machine-output schemas without connecting.
    Capabilities,
    /// Inspect, verify, or edit saved profiles.
    #[command(subcommand)]
    Profile(ProfileEdit),
    /// Inspect or preview changes to saved table layouts. Persist only with --apply.
    #[command(subcommand)]
    View(View),
    /// Inspect or manage broker entities using a saved profile.
    #[command(subcommand)]
    Entity(Entity),
    /// Transfer a namespace's entity configuration.
    #[command(subcommand)]
    Namespace(Namespace),
    /// Inspect messages and validate message templates.
    #[command(subcommand)]
    Message(Message),
    /// Inspect, search, compare, or export a local message body without connecting.
    #[command(subcommand)]
    Payload(crate::payload::Command),
    /// Inspect, preview, and manage subscription rules.
    #[command(subcommand)]
    Rule(crate::rule::Command),
    /// Inspect and edit local Settings and Appearance without starting Sift.
    #[command(subcommand)]
    Settings(Settings),
    /// Report allowlisted support information without opening credentials.
    Diagnostics {
        /// Write the exact report text to a new file as well.
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Keep one local connection open for agent requests.
    #[command(subcommand)]
    Session(Session),
}

#[derive(Debug, Subcommand)]
enum Entity {
    /// List queues, topics, subscriptions of a topic, or rules of a subscription.
    List {
        #[arg(long)]
        profile: String,
        #[command(flatten)]
        listing: ListArgs,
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
    /// Review a saved investigation offline, or explicitly start a fresh scan.
    Reopen(crate::saved::Open),
    /// Find an exact typed message or correlation ID across selected sources.
    Find(crate::search::Options),
    /// Order exact correlation observations by broker enqueue time.
    Trace(crate::search::Options),
    /// Inspect selected dead-letter sources using bounded, read-only Peek.
    Investigate(crate::investigation::Options),
    /// Report queue and subscription counts, quotas, and observation time.
    Summary {
        #[arg(long)]
        profile: String,
        /// Restrict the snapshot to this exact queue.
        #[arg(long, conflicts_with_all = ["topic", "subscription"])]
        queue: Option<String>,
        /// Parent topic of the exact subscription to inspect.
        #[arg(long, requires = "subscription")]
        topic: Option<String>,
        #[arg(long, requires = "topic")]
        subscription: Option<String>,
        #[command(flatten)]
        options: dashboard::Options,
    },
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
        /// Read the destination and report a per-entity plan without writes.
        #[arg(long, conflicts_with = "apply")]
        review: bool,
        #[command(flatten)]
        approval: Approval,
    },
}

#[derive(Debug, Args)]
struct PageArgs {
    #[arg(long)]
    profile: String,
    #[command(flatten)]
    target: EntityTarget,
    #[arg(long, value_enum, default_value = "main")]
    source: Source,
    #[arg(long, required_unless_present = "view", value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_PEEK)))]
    limit: Option<u32>,
    /// Start at or after this decimal sequence number.
    #[arg(long, allow_negative_numbers = true)]
    from_sequence: Option<i64>,
    #[command(flatten)]
    triage: triage::Options,
}

impl PageArgs {
    fn request(
        self,
        include_payload: bool,
        export: Option<triage::ExportOptions>,
    ) -> Result<triage::Request, Failure> {
        if self.profile.trim().is_empty() {
            return Err(Failure::invalid_profile());
        }
        let entity = self.target.path()?;
        if !matches!(
            entity,
            EntityPath::Queue(_) | EntityPath::Subscription { .. }
        ) {
            return Err(Failure::invalid_target());
        }
        Ok(triage::Request {
            profile: self.profile,
            source: MessageSource {
                entity,
                sub_queue: self.source.into(),
            },
            limit: self.limit,
            from_sequence: self.from_sequence,
            include_payload,
            triage: self.triage,
            export,
        })
    }
}

#[derive(Debug, Args)]
pub struct Validation {
    /// Path to a message file, or "-" for standard input.
    #[arg(long, value_name = "FILE")]
    pub file: PathBuf,
    /// Preflight a JSONL file or JSON array rather than a single template.
    #[arg(long)]
    pub batch: bool,
    /// Include the local message contents or the detailed rejection.
    #[arg(long, requires = "batch")]
    pub include_message: bool,
}

#[derive(Debug, Args)]
pub struct PresetArgs {
    /// Saved profile name or ID. Only local configuration is read.
    #[arg(long)]
    pub profile: String,
    /// Local v1 send preset.
    #[arg(long)]
    pub preset: PathBuf,
    /// Raw payload file, or '-' for stdin.
    #[arg(long)]
    pub file: PathBuf,
    /// Read --file as a Sift template with draft properties instead of raw bytes.
    #[arg(long)]
    pub template: bool,
    /// Include resolved property values and the full message template.
    #[arg(long)]
    pub include_message: bool,
}

#[derive(Debug, Subcommand)]
enum Message {
    /// Preview a send preset offline without sending or connecting.
    Preset(PresetArgs),
    /// Peek one bounded page from a queue or a topic subscription.
    Peek {
        #[command(flatten)]
        page: PageArgs,
        /// Include an explicitly encoded body; by default only metadata is returned.
        #[arg(long)]
        include_payload: bool,
    },
    /// Archive original bodies and metadata using read-only, bounded Peek pages.
    Archive {
        #[arg(long)]
        profile: String,
        #[command(flatten)]
        target: EntityTarget,
        #[arg(long, value_enum, default_value = "main")]
        source: Source,
        #[command(flatten)]
        options: crate::archive::Options,
    },
    /// Export one bounded loaded, filtered or explicitly selected page to a new file.
    Export {
        #[command(flatten)]
        page: PageArgs,
        #[command(flatten)]
        export: triage::ExportOptions,
    },
    /// Receive under `PeekLock` and settle in the same invocation.
    ReceiveAndSettle {
        #[command(flatten)]
        binding: LockTarget,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(LOCK_LIMIT)))]
        limit: u32,
        #[arg(long, value_enum)]
        disposition: Settlement,
        #[command(flatten)]
        approval: LockApproval,
        #[arg(long)]
        reason: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        include_payload: bool,
    },
    /// Validate Sift message templates without connecting to a broker.
    Validate(Validation),
    /// Preview or explicitly apply a single-message send.
    Send(Publish),
    /// Preview or explicitly apply a JSONL or JSON-array batch send.
    Batch(Publish),
    /// Review or explicitly apply an advanced multi-destination JSONL job.
    Bulk(Box<crate::bulk::Bulk>),
    /// Preview or explicitly copy or move a bounded set of ordinary dead letters.
    Replay(Replay),
    /// Preview or schedule a template for future enqueue.
    Schedule(Schedule),
    /// Preview or cancel an explicitly addressed scheduled sequence.
    CancelScheduled(CancelScheduled),
    /// Receive and complete a bounded set of available messages.
    Receive(ReceiveDelete),
    /// Complete up to the limit of available messages from one exact source.
    Purge(SourceWrite),
    /// Move available dead letters to their default destination, up to the limit.
    ResubmitAll(ResubmitAll),
    /// Send a fresh copy of a row identified by its exact source and sequence.
    Resend(Resend),
}

#[derive(Debug, Subcommand)]
enum Session {
    /// Use one-request-at-a-time JSON Lines on stdin/stdout.
    Stdio {
        #[command(flatten)]
        binding: LockTarget,
        #[arg(long, default_value_t = 120_000, value_parser = clap::value_parser!(u64).range(1..=300_000))]
        lifetime_ms: u64,
    },
}

#[derive(Debug, Args)]
struct LockTarget {
    #[arg(long)]
    profile: String,
    #[command(flatten)]
    source: LockSource,
}

#[derive(Debug, Args)]
struct LockSource {
    #[command(flatten)]
    target: EntityTarget,
    #[arg(long, value_enum, default_value = "main")]
    source: Source,
}

impl LockTarget {
    fn resolve(self) -> Result<LockBinding, Failure> {
        if self.profile.trim().is_empty() {
            return Err(Failure::invalid_profile());
        }
        Ok(LockBinding {
            profile: self.profile,
            source: self.source.resolve()?,
        })
    }
}

impl LockSource {
    fn resolve(self) -> Result<MessageSource, Failure> {
        let entity = self.target.path()?;
        if !matches!(
            entity,
            EntityPath::Queue(_) | EntityPath::Subscription { .. }
        ) || matches!(self.source, Source::TransferDeadLetter)
        {
            return Err(Failure::invalid_target());
        }
        Ok(MessageSource {
            entity,
            sub_queue: self.source.into(),
        })
    }
}

#[derive(Debug)]
pub struct LockBinding {
    pub profile: String,
    pub source: MessageSource,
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
    /// Select an exact sequence from the bounded source scan; repeat for distinct sequences.
    #[arg(long = "sequence", allow_negative_numbers = true, conflicts_with_all = ["reason", "drain"])]
    pub sequences: Vec<i64>,
    /// Select available dead letters with this exact reason from the bounded scan.
    #[arg(long, conflicts_with = "drain")]
    pub reason: Option<String>,
    /// Continue through available messages until empty or the limit is reached (Move only).
    #[arg(long)]
    pub drain: bool,
    #[arg(skip)]
    pub default_resubmit: bool,
    /// JSON metadata overrides file or "-". For body corrections use stdio message.replay on held DLQ handles.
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

#[derive(Clone, Copy, Debug, ValueEnum, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReplayModeArg {
    Copy,
    Move,
}

impl ReplayModeArg {
    pub(crate) const fn mode(self) -> ReplayMode {
        match self {
            Self::Copy => ReplayMode::Copy,
            Self::Move => ReplayMode::Move,
        }
    }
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
        self.mode.mode()
    }
}

#[derive(Debug, Args)]
pub struct Schedule {
    #[command(flatten)]
    pub publish: Publish,
    /// Future enqueue time as an RFC 3339 timestamp.
    #[arg(long)]
    pub at: String,
}

#[derive(Debug, Args)]
pub struct DestinationWrite {
    #[arg(long)]
    pub profile: String,
    #[command(flatten)]
    target: EntityTarget,
    #[arg(long)]
    pub apply: bool,
    #[arg(long, requires = "apply")]
    pub confirm_destination: Option<String>,
}

impl DestinationWrite {
    pub fn path(&self) -> Result<EntityPath, Failure> {
        let path = self.target.clone().path()?;
        if ReplayTarget::valid_entity(&path) {
            Ok(path)
        } else {
            Err(Failure::invalid_target())
        }
    }
}

#[derive(Debug, Args)]
pub struct CancelScheduled {
    #[command(flatten)]
    pub destination: DestinationWrite,
    #[arg(long, allow_negative_numbers = true)]
    pub sequence: i64,
    /// On apply, read a SAS connection string for a saved loopback emulator from redirected stdin.
    #[arg(long)]
    pub emulator_connection_string_stdin: bool,
}

#[derive(Debug, Args)]
pub struct ReadableSource {
    #[command(flatten)]
    target: EntityTarget,
    #[arg(long, value_enum, default_value = "main")]
    source: Source,
}

impl ReadableSource {
    pub fn path(&self) -> Result<MessageSource, Failure> {
        let entity = self.target.clone().path()?;
        let valid = match &entity {
            EntityPath::Subscription { topic, name } => {
                ReplayTarget::valid_entity(&EntityPath::Topic(topic.clone()))
                    && ReplayTarget::valid_entity(&EntityPath::Queue(name.clone()))
            }
            _ => matches!(&entity, EntityPath::Queue(_)) && ReplayTarget::valid_entity(&entity),
        };
        if !valid || matches!(self.source, Source::TransferDeadLetter) {
            return Err(Failure::invalid_target());
        }
        Ok(MessageSource {
            entity,
            sub_queue: self.source.into(),
        })
    }
}

#[derive(Debug, Args)]
pub struct SourceWrite {
    #[arg(long)]
    pub profile: String,
    #[command(flatten)]
    pub source: ReadableSource,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_PEEK)))]
    pub limit: u32,
    #[arg(long)]
    pub apply: bool,
    #[arg(long, requires = "apply")]
    pub confirm_source: Option<String>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StatelessReceiveMode {
    ReceiveAndDelete,
}

#[derive(Debug, Args)]
pub struct ReceiveDelete {
    #[command(flatten)]
    pub source: SourceWrite,
    #[arg(long, value_enum)]
    mode: StatelessReceiveMode,
    #[arg(long)]
    pub include_payload: bool,
}

#[derive(Debug, Args)]
pub struct ResubmitAll {
    #[arg(long)]
    profile: String,
    #[command(flatten)]
    source: EntityTarget,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_PEEK)))]
    limit: u32,
    #[arg(long)]
    apply: bool,
    #[arg(long, requires = "apply")]
    confirm_source: Option<String>,
    #[arg(long, requires = "apply")]
    confirm_destination: Option<String>,
}

impl ResubmitAll {
    pub fn replay(self) -> Result<Replay, Failure> {
        let source = MessageSource::dead_letter(self.source.clone().path()?);
        let (to_queue, to_topic) = match source.replay_destination() {
            Some(EntityPath::Queue(queue)) => (Some(queue), None),
            Some(EntityPath::Topic(topic)) => (None, Some(topic)),
            _ => return Err(Failure::invalid_target()),
        };
        Ok(Replay {
            profile: self.profile,
            source: self.source,
            to_queue,
            to_topic,
            destination_profile: None,
            mode: ReplayModeArg::Move,
            limit: self.limit,
            sequences: Vec::new(),
            reason: None,
            drain: true,
            default_resubmit: true,
            overrides: None,
            apply: self.apply,
            confirm_source: self.confirm_source,
            confirm_destination: self.confirm_destination,
        })
    }
}

#[derive(Debug, Args)]
pub struct Resend {
    #[arg(long)]
    pub profile: String,
    #[command(flatten)]
    pub source: ReadableSource,
    #[arg(long, allow_negative_numbers = true)]
    pub sequence: i64,
    /// Queue to receive the new message; otherwise use the source's default destination.
    #[arg(long, conflicts_with = "to_topic")]
    pub to_queue: Option<String>,
    #[arg(long)]
    pub to_topic: Option<String>,
    #[arg(long)]
    pub apply: bool,
    #[arg(long, requires = "apply")]
    pub confirm_destination: Option<String>,
}

#[derive(Debug, Args)]
struct Demo {
    /// Replay this many synthetic events from the initial seed (zero resets the snapshot).
    #[arg(
        long, global = true, default_value_t = 0,
        value_parser = clap::value_parser!(u32).range(0..=i64::from(MAX_DEMO_EVENTS))
    )]
    events: u32,
    #[command(subcommand)]
    action: DemoVerb,
}

#[derive(Debug, Subcommand)]
enum DemoVerb {
    /// Browse the demo's seeded topology.
    #[command(subcommand)]
    Entity(DemoEntity),
    /// Browse the demo's messages without consuming them.
    #[command(subcommand)]
    Message(DemoMessage),
    /// Run a bounded, in-memory workflow using a JSON Lines session.
    Stdio {
        #[command(flatten)]
        source: LockSource,
        #[arg(long, default_value_t = 120_000, value_parser = clap::value_parser!(u64).range(1..=300_000))]
        lifetime_ms: u64,
    },
}

#[derive(Debug, Subcommand)]
enum DemoEntity {
    /// List sample queues, topics, subscriptions or rules.
    List(ListArgs),
    /// Look up an exact sample address.
    Get(EntityTarget),
}

#[derive(Debug, Subcommand)]
enum DemoMessage {
    /// Peek a bounded page from a demo queue or subscription.
    Peek(PeekArgs),
}

#[derive(Debug, Args)]
struct ListArgs {
    #[arg(long, value_enum, default_value = "queue")]
    kind: EntityKind,
    #[arg(long)]
    topic: Option<String>,
    #[arg(long)]
    subscription: Option<String>,
}

impl ListArgs {
    fn listing(self) -> Result<Listing, Failure> {
        match (self.kind, self.topic, self.subscription) {
            (EntityKind::Queue, None, None) => Ok(Listing::Queues),
            (EntityKind::Topic, None, None) => Ok(Listing::Topics),
            (EntityKind::Subscription, Some(topic), None) => {
                Ok(Listing::Subscriptions(name(topic, true)?))
            }
            (EntityKind::Rule, Some(topic), Some(subscription)) => Ok(Listing::Rules {
                topic: name(topic, true)?,
                subscription: name(subscription, false)?,
            }),
            _ => Err(Failure::invalid_target()),
        }
    }
}

#[derive(Debug, Args)]
struct PeekArgs {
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
}

impl PeekArgs {
    fn read(self) -> Result<Read, Failure> {
        let entity = self.target.path()?;
        if !matches!(
            entity,
            EntityPath::Queue(_) | EntityPath::Subscription { .. }
        ) {
            return Err(Failure::invalid_target());
        }
        Ok(Read::Peek {
            source: MessageSource {
                entity,
                sub_queue: self.source.into(),
            },
            from_sequence: self.from_sequence,
            limit: self.limit,
            include_payload: self.include_payload,
        })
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

#[derive(Clone, Copy, Debug, ValueEnum, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Source {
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
pub enum StdioBinding {
    Broker(LockBinding),
    Demo { source: MessageSource, events: u32 },
}

#[derive(Debug)]
pub enum Action {
    Demo {
        events: u32,
        read: Read,
    },
    Settings(Settings),
    Diagnostics(Option<PathBuf>),
    Payload(crate::payload::Command),
    View(View),
    Archive(crate::archive::Request),
    Search(crate::search::Options, bool),
    Reopen(crate::saved::Open),
    Investigate(crate::investigation::Options),
    Triage(triage::Request),
    Summary {
        profile: String,
        target: Option<EntityPath>,
        options: dashboard::Options,
    },
    Capabilities,
    Profile(ProfileEdit),
    ReceiveAndSettle {
        binding: LockBinding,
        limit: u32,
        action: sift_backend::LockAction,
        approval: LockApproval,
        include_payload: bool,
    },
    Stdio {
        binding: StdioBinding,
        lifetime_ms: u64,
    },
    ValidateTemplate(Validation),
    Preset(PresetArgs),
    Rule(crate::rule::Command),
    Send(Publish),
    Batch(Publish),
    /// Review or explicitly apply an advanced multi-destination JSONL job.
    Bulk(Box<crate::bulk::Bulk>),
    Replay(Replay),
    Schedule(Schedule),
    CancelScheduled(CancelScheduled),
    Receive(ReceiveDelete),
    Purge(SourceWrite),
    Resend(Resend),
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
            Verb::Demo(Demo {
                action: DemoVerb::Entity(DemoEntity::List(_)),
                ..
            }) => "demo.entity.list",
            Verb::Demo(Demo {
                action: DemoVerb::Entity(DemoEntity::Get(_)),
                ..
            }) => "demo.entity.get",
            Verb::Demo(Demo {
                action: DemoVerb::Message(DemoMessage::Peek(_)),
                ..
            }) => "demo.message.peek",
            Verb::Demo(Demo {
                action: DemoVerb::Stdio { .. },
                ..
            }) => "demo.stdio",

            Verb::Settings(ref settings) => settings.name(),
            Verb::Diagnostics { .. } => "diagnostics",
            Verb::Payload(ref command) => command.name(),
            Verb::View(ref view) => view.command_name(),
            Verb::Namespace(Namespace::Summary { .. }) => "namespace.summary",
            Verb::Namespace(Namespace::Reopen(_)) => "namespace.reopen",
            Verb::Namespace(Namespace::Find(_)) => "namespace.find",
            Verb::Namespace(Namespace::Trace(_)) => "namespace.trace",
            Verb::Namespace(Namespace::Investigate(_)) => "namespace.investigate",
            Verb::Message(Message::Archive { .. }) => "message.archive",
            Verb::Message(Message::Export { .. }) => "message.export",
            Verb::Rule(ref command) => command.name(),
            Verb::Profile(ref command) => command.command_name(),
            Verb::Entity(Entity::List { .. }) => "entity.list",
            Verb::Entity(Entity::Get { .. }) => "entity.get",
            Verb::Entity(Entity::Create { .. }) => "entity.create",
            Verb::Entity(Entity::Update { .. }) => "entity.update",
            Verb::Entity(Entity::Delete { .. }) => "entity.delete",
            Verb::Namespace(Namespace::Export { .. }) => "namespace.export",
            Verb::Namespace(Namespace::Import { .. }) => "namespace.import",
            Verb::Message(Message::Peek { .. }) => "message.peek",
            Verb::Message(Message::ReceiveAndSettle { .. }) => "message.receive_and_settle",
            Verb::Session(Session::Stdio { .. }) => "session.stdio",
            Verb::Message(Message::Validate { .. }) => "message.validate",
            Verb::Message(Message::Preset(_)) => "message.preset",
            Verb::Message(Message::Send(_)) => "message.send",
            Verb::Message(Message::Batch(_)) => "message.batch",
            Verb::Message(Message::Bulk(_)) => "message.bulk",
            Verb::Message(Message::Replay(_)) => "message.replay",
            Verb::Message(Message::Schedule(_)) => "message.schedule",
            Verb::Message(Message::CancelScheduled(_)) => "message.cancel-scheduled",
            Verb::Message(Message::Receive(_)) => "message.receive",
            Verb::Message(Message::Purge(_)) => "message.purge",
            Verb::Message(Message::ResubmitAll(_)) => "message.resubmit-all",
            Verb::Message(Message::Resend(_)) => "message.resend",
        }
    }

    pub fn action(self) -> Result<Action, Failure> {
        let (profile, read) = match self.verb {
            Verb::Capabilities => return Ok(Action::Capabilities),
            Verb::Settings(settings) => return Ok(Action::Settings(settings)),
            Verb::Diagnostics { file } => return Ok(Action::Diagnostics(file)),
            Verb::Payload(command) => return Ok(Action::Payload(command)),
            Verb::Rule(command) => return Ok(Action::Rule(command)),
            Verb::Profile(command) => return Ok(Action::Profile(command)),
            Verb::Message(Message::Validate(args)) => return Ok(Action::ValidateTemplate(args)),
            Verb::Message(Message::Preset(args)) => return Ok(Action::Preset(args)),
            Verb::Message(Message::Send(publish)) => return Ok(Action::Send(publish)),
            Verb::Message(Message::Batch(publish)) => return Ok(Action::Batch(publish)),
            Verb::Message(Message::Bulk(args)) => return Ok(Action::Bulk(args)),
            Verb::Message(Message::Replay(replay)) => return Ok(Action::Replay(replay)),
            Verb::Message(Message::Schedule(args)) => return Ok(Action::Schedule(args)),
            Verb::Message(Message::CancelScheduled(args)) => {
                return Ok(Action::CancelScheduled(args));
            }
            Verb::Message(Message::Receive(args)) => return Ok(Action::Receive(args)),
            Verb::Message(Message::Purge(args)) => return Ok(Action::Purge(args)),
            Verb::Message(Message::ResubmitAll(args)) => return Ok(Action::Replay(args.replay()?)),
            Verb::Message(Message::Resend(args)) => return Ok(Action::Resend(args)),
            Verb::Demo(demo) => return demo.action(),
            Verb::Entity(entity) => return entity.action(),
            Verb::View(view) => return Ok(Action::View(view)),
            Verb::Namespace(command) => return command.action(),
            Verb::Message(Message::Archive {
                profile,
                target,
                source,
                options,
            }) => return options.action(profile, target.path()?, source.into()),
            Verb::Message(Message::Export { page, export }) => {
                return Ok(Action::Triage(page.request(false, Some(export))?));
            }
            Verb::Session(Session::Stdio {
                binding,
                lifetime_ms,
            }) => {
                return Ok(Action::Stdio {
                    binding: StdioBinding::Broker(binding.resolve()?),
                    lifetime_ms,
                });
            }
            Verb::Message(Message::ReceiveAndSettle {
                binding,
                limit,
                disposition,
                approval,
                reason,
                description,
                include_payload,
            }) => {
                return Ok(Action::ReceiveAndSettle {
                    binding: binding.resolve()?,
                    action: disposition.action(reason, description)?,
                    limit,
                    approval,
                    include_payload,
                });
            }
            Verb::Message(Message::Peek {
                page,
                include_payload,
            }) => {
                let request = page.request(include_payload, None)?;
                if request.triage.is_active() {
                    return Ok(Action::Triage(request));
                }
                let limit = request.limit.ok_or_else(|| {
                    Failure::new(
                        ErrorKind::InvalidInput,
                        "Specify --limit for the peek page.",
                    )
                })?;
                (
                    request.profile,
                    Read::Peek {
                        source: request.source,
                        from_sequence: request.from_sequence,
                        limit,
                        include_payload,
                    },
                )
            }
        };
        remote(profile, read)
    }
}

fn remote(profile: String, read: Read) -> Result<Action, Failure> {
    if profile.trim().is_empty() {
        return Err(Failure::invalid_profile());
    }
    Ok(Action::Remote { profile, read })
}

impl Demo {
    fn action(self) -> Result<Action, Failure> {
        let Self { events, action } = self;
        let read = match action {
            DemoVerb::Entity(DemoEntity::List(args)) => Read::List(args.listing()?),
            DemoVerb::Entity(DemoEntity::Get(target)) => Read::Get(target.path()?),
            DemoVerb::Message(DemoMessage::Peek(peek)) => peek.read()?,
            DemoVerb::Stdio {
                source,
                lifetime_ms,
            } => {
                return Ok(Action::Stdio {
                    binding: StdioBinding::Demo {
                        source: source.resolve()?,
                        events,
                    },
                    lifetime_ms,
                });
            }
        };
        Ok(Action::Demo { events, read })
    }
}

impl Entity {
    fn action(self) -> Result<Action, Failure> {
        let (profile, read) = match self {
            Self::List { profile, listing } => (profile, Read::List(listing.listing()?)),
            Self::Get { profile, target } => (profile, Read::Get(target.path()?)),
            Self::Create {
                address,
                file,
                approval,
            } => {
                return address.action(|path| Management::Create {
                    path,
                    file,
                    approval,
                });
            }
            Self::Update {
                address,
                file,
                approval,
            } => {
                return address.action(|path| Management::Update {
                    path,
                    file,
                    approval,
                });
            }
            Self::Delete { address, approval } => {
                return address.action(|path| Management::Delete { path, approval });
            }
        };
        remote(profile, read)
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
            Self::Reopen(open) => Ok(Action::Reopen(open)),
            Self::Find(options) => Ok(Action::Search(options, false)),
            Self::Trace(options) => Ok(Action::Search(options, true)),
            Self::Investigate(options) => Ok(Action::Investigate(options)),
            Self::Summary {
                profile,
                queue,
                topic,
                subscription,
                options,
            } => {
                if profile.trim().is_empty() {
                    return Err(Failure::invalid_profile());
                }
                let target = if queue.is_none() && topic.is_none() {
                    None
                } else {
                    Some(
                        EntityTarget {
                            queue,
                            topic,
                            subscription,
                            rule: None,
                        }
                        .path()?,
                    )
                };
                Ok(Action::Summary {
                    profile,
                    target,
                    options,
                })
            }
            Self::Export { profile, file } => {
                management_action(profile, Management::Export { file })
            }
            Self::Import {
                profile,
                file,
                overwrite,
                review,
                approval,
            } => management_action(
                profile,
                Management::Import {
                    file,
                    overwrite,
                    review,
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
