//! The Command/Event vocabulary shared between the UI and the backend, plus
//! the handle the UI uses to talk to the backend.

use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicU64, Ordering};

use sift_core::config::{NamespaceProfile, RetryConfig};
use sift_core::connection::DataScope;
use sift_core::message::{OutboundMessage, SiftMessage};
use sift_core::message_batch::ImportedBatch;
use sift_core::secrets::SecretString;
use sift_mgmt::{
    MgmtError, NamespaceInfo, QueueInfo, QueueProperties, RuleInfo, RuleProperties,
    SubscriptionInfo, SubscriptionProperties, TopicInfo, TopicProperties,
};
use uuid::Uuid;

/// Correlates a one-shot request with its response event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RequestId(pub u64);

/// Identifies a long-running, cancellable operation (purge, resubmit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpId(pub u64);

/// Namespaces are identified by their profile id.
pub type NamespaceId = Uuid;

/// The kind of long-running operation, for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Purge,
    Resubmit,
}

impl OpKind {
    #[must_use]
    pub fn verb(self) -> &'static str {
        match self {
            Self::Purge => "Purge",
            Self::Resubmit => "Resubmit",
        }
    }
}

/// Final tally of a completed operation.
#[derive(Debug, Clone)]
pub struct OpSummary {
    pub kind: OpKind,
    pub processed: u64,
    /// What was purged/resubmitted, for the toast/log.
    pub target: String,
}

/// Consecutive ranges in input order: acknowledged, unconfirmed, then never sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchSendReport {
    pub sent: usize,
    pub unknown: usize,
    pub not_sent: usize,
    pub detail: Option<String>,
}

/// Keep the acknowledged prefix and the one possible in-flight chunk when a
/// caller reaches its deadline. Stopping prevents any later chunk from starting.
#[derive(Clone, Debug, Default)]
pub struct BatchProgress(Arc<std::sync::Mutex<BatchProgressState>>);

#[derive(Debug, Default)]
struct BatchProgressState {
    sent: usize,
    in_flight: usize,
    stopped: bool,
}

impl BatchProgress {
    fn lock(&self) -> std::sync::MutexGuard<'_, BatchProgressState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn stop_and_report(&self, total: usize) -> BatchSendReport {
        let mut state = self.lock();
        state.stopped = true;
        state.report(total, None)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn begin(&self, count: usize) -> bool {
        let mut state = self.lock();
        if state.stopped {
            return false;
        }
        state.in_flight = count;
        true
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn disposition(&self, accepted: bool) {
        let mut state = self.lock();
        let count = std::mem::take(&mut state.in_flight);
        if accepted {
            state.sent += count;
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn report(&self, total: usize, detail: Option<String>) -> BatchSendReport {
        self.lock().report(total, detail)
    }
}

impl BatchProgressState {
    fn report(&self, total: usize, detail: Option<String>) -> BatchSendReport {
        BatchSendReport {
            sent: self.sent,
            unknown: self.in_flight,
            not_sent: total
                .saturating_sub(self.sent)
                .saturating_sub(self.in_flight),
            detail,
        }
    }
}

/// Addresses one entity inside the connected namespace.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum EntityPath {
    Queue(String),
    Topic(String),
    Subscription {
        topic: String,
        name: String,
    },
    Rule {
        topic: String,
        subscription: String,
        name: String,
    },
}

impl EntityPath {
    /// The entity's own name (last path segment).
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Queue(name)
            | Self::Topic(name)
            | Self::Subscription { name, .. }
            | Self::Rule { name, .. } => name,
        }
    }

    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Queue(_) => "queue",
            Self::Topic(_) => "topic",
            Self::Subscription { .. } => "subscription",
            Self::Rule { .. } => "rule",
        }
    }
}

impl From<DataScope> for EntityPath {
    fn from(scope: DataScope) -> Self {
        match scope {
            DataScope::Queue { name } => Self::Queue(name),
            DataScope::Topic { name } => Self::Topic(name),
            DataScope::Subscription { topic, name } => Self::Subscription { topic, name },
        }
    }
}

impl std::fmt::Display for EntityPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Queue(name) | Self::Topic(name) => f.write_str(name),
            Self::Subscription { topic, name } => write!(f, "{topic}/{name}"),
            Self::Rule {
                topic,
                subscription,
                name,
            } => write!(f, "{topic}/{subscription}/{name}"),
        }
    }
}

/// Full user-settable description, for create/update commands.
#[derive(Debug, Clone)]
pub enum EntityDescription {
    Queue(QueueProperties),
    Topic(TopicProperties),
    Subscription(SubscriptionProperties),
    Rule(RuleProperties),
}

impl EntityDescription {
    #[must_use]
    pub fn status(&self) -> Option<sift_mgmt::EntityStatus> {
        match self {
            Self::Queue(p) => Some(p.status),
            Self::Topic(p) => Some(p.status),
            Self::Subscription(p) => Some(p.status),
            Self::Rule(_) => None,
        }
    }

    #[must_use]
    pub fn path(&self) -> EntityPath {
        match self {
            Self::Queue(p) => EntityPath::Queue(p.name.clone()),
            Self::Topic(p) => EntityPath::Topic(p.name.clone()),
            Self::Subscription(p) => EntityPath::Subscription {
                topic: p.topic.clone(),
                name: p.name.clone(),
            },
            Self::Rule(p) => EntityPath::Rule {
                topic: p.topic.clone(),
                subscription: p.subscription.clone(),
                name: p.name.clone(),
            },
        }
    }
}

/// Full entity state as returned by the service.
#[derive(Debug, Clone)]
pub enum EntityInfo {
    Queue(QueueInfo),
    Topic(TopicInfo),
    Subscription(SubscriptionInfo),
    Rule(RuleInfo),
}

impl EntityInfo {
    #[must_use]
    pub fn status(&self) -> Option<sift_mgmt::EntityStatus> {
        match self {
            Self::Queue(q) => Some(q.properties.status),
            Self::Topic(t) => Some(t.properties.status),
            Self::Subscription(s) => Some(s.properties.status),
            Self::Rule(_) => None,
        }
    }

    #[must_use]
    pub fn path(&self) -> EntityPath {
        match self {
            Self::Queue(q) => EntityPath::Queue(q.properties.name.clone()),
            Self::Topic(t) => EntityPath::Topic(t.properties.name.clone()),
            Self::Subscription(s) => EntityPath::Subscription {
                topic: s.properties.topic.clone(),
                name: s.properties.name.clone(),
            },
            Self::Rule(r) => EntityPath::Rule {
                topic: r.properties.topic.clone(),
                subscription: r.properties.subscription.clone(),
                name: r.properties.name.clone(),
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationOp {
    Created,
    Updated,
    Deleted,
}

/// One held message session. The lease identifies the receiver, so commands
/// from an old view can never settle messages on a replacement session.
#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub lease_id: Uuid,
    pub session_id: String,
    pub locked_until: time::OffsetDateTime,
    pub state: SessionState,
    pub messages: Vec<SiftMessage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSettlement {
    /// The disposition was submitted on the owning delivery link.
    Submitted,
    /// A management settlement returned a positive broker reply.
    Confirmed,
}

/// Opaque session state, including an explicit empty value and an unknown read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SessionState {
    #[default]
    Missing,
    Present(Arc<[u8]>),
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStateChange {
    Set(Arc<[u8]>),
    Clear,
}

/// Bind commands and replies to the exact held receiver and visible session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStateTarget {
    pub ns: NamespaceId,
    pub source: MessageSource,
    pub lease_id: Uuid,
    pub session_id: String,
}

#[derive(Debug, Clone)]
pub struct SessionStateError {
    pub error: BackendError,
    pub outcome_unknown: bool,
}

impl From<BackendError> for SessionStateError {
    fn from(error: BackendError) -> Self {
        Self {
            error,
            outcome_unknown: false,
        }
    }
}

impl SessionSnapshot {
    #[must_use]
    pub fn lock_expired(&self, now: time::OffsetDateTime) -> bool {
        self.locked_until <= now
    }
}

/// Selects one broker source; transfer dead letters are browse-only in Sift.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum MessageSubQueue {
    Main,
    DeadLetter,
    TransferDeadLetter,
}

/// Where messages are browsed from. `entity` is a queue or subscription.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct MessageSource {
    pub entity: EntityPath,
    pub sub_queue: MessageSubQueue,
}

impl std::fmt::Display for MessageSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.sub_queue {
            MessageSubQueue::Main => self.entity.fmt(f),
            MessageSubQueue::DeadLetter => write!(f, "{}/$DeadLetterQueue", self.entity),
            MessageSubQueue::TransferDeadLetter => {
                write!(f, "{}/$Transfer/$DeadLetterQueue", self.entity)
            }
        }
    }
}

impl MessageSource {
    #[must_use]
    pub const fn main(entity: EntityPath) -> Self {
        Self {
            entity,
            sub_queue: MessageSubQueue::Main,
        }
    }

    #[must_use]
    pub const fn dead_letter(entity: EntityPath) -> Self {
        Self {
            entity,
            sub_queue: MessageSubQueue::DeadLetter,
        }
    }

    #[must_use]
    pub const fn is_dead_letter(&self) -> bool {
        matches!(self.sub_queue, MessageSubQueue::DeadLetter)
    }

    pub fn require_receivable(&self) -> Result<(), BackendError> {
        if self.sub_queue == MessageSubQueue::TransferDeadLetter {
            return Err(BackendError::new(
                "Transfer dead letters are browse-only in Sift.",
            ));
        }
        Ok(())
    }

    /// A queue receives its own replay. A subscription can only replay via its topic.
    #[must_use]
    pub fn replay_destination(&self) -> Option<EntityPath> {
        if !self.is_dead_letter() {
            return None;
        }
        match &self.entity {
            EntityPath::Queue(_) => Some(self.entity.clone()),
            EntityPath::Subscription { topic, .. } => Some(EntityPath::Topic(topic.clone())),
            _ => None,
        }
    }
}

/// Match the exact delivery already peek-locked by this namespace's receiver.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HeldDelivery {
    pub sequence_number: i64,
    pub lock_token: String,
}

pub type ReplaySelection = HeldDelivery;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayOutcome {
    /// The destination explicitly refused the publication. No source settlement was sent.
    Rejected {
        destination_id: String,
        reason: String,
    },
    /// Destination accepted a Copy; no source disposition was sent.
    Copied { destination_id: String },
    /// Destination accepted a Move, but its source completion was not confirmed.
    PublishedNotCompleted {
        destination_id: String,
        reason: String,
        /// The owning receiver was retired; other locks on this source are gone.
        source_receiver_lost: bool,
    },
    /// Publication could have succeeded. Do not retry without reconciling.
    PublishUncertain {
        destination_id: String,
        reason: String,
        original_lock_retained: bool,
    },
    /// The broker accepted the replay; completion was not confirmed.
    Published {
        destination_id: String,
        completion_requested: bool,
    },
    /// Both publish and completion were confirmed.
    Completed { destination_id: String },
    /// No publish was attempted.
    Failed { reason: String },
    /// A delivery or settlement could not be confirmed. Do not blindly retry.
    Ambiguous {
        destination_id: Option<String>,
        publication_confirmed: bool,
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayPublishEffect {
    Confirmed,
    NotSent,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplaySourceEffect {
    Untouched,
    Submitted,
    Confirmed,
    Unknown,
}

/// The portable facts about one replay. Never includes a lock token or a broker diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayEffects<'a> {
    pub publish: ReplayPublishEffect,
    pub source: ReplaySourceEffect,
    pub destination_id: Option<&'a str>,
}

impl ReplayOutcome {
    pub fn effects(&self) -> ReplayEffects<'_> {
        use ReplayPublishEffect as Publish;
        use ReplaySourceEffect as Source;

        let (publish, source, destination_id) = match self {
            Self::Rejected { destination_id, .. } => (
                Publish::NotSent,
                Source::Untouched,
                Some(destination_id.as_str()),
            ),
            Self::Failed { .. } => (Publish::NotSent, Source::Untouched, None),
            Self::Copied { destination_id } => (
                Publish::Confirmed,
                Source::Untouched,
                Some(destination_id.as_str()),
            ),
            Self::Completed { destination_id } => (
                Publish::Confirmed,
                Source::Confirmed,
                Some(destination_id.as_str()),
            ),
            Self::Published {
                destination_id,
                completion_requested,
            } => (
                Publish::Confirmed,
                if *completion_requested {
                    Source::Submitted
                } else {
                    Source::Untouched
                },
                Some(destination_id.as_str()),
            ),
            Self::PublishedNotCompleted { destination_id, .. } => (
                Publish::Confirmed,
                Source::Unknown,
                Some(destination_id.as_str()),
            ),
            Self::PublishUncertain { destination_id, .. } => (
                Publish::Unknown,
                Source::Untouched,
                Some(destination_id.as_str()),
            ),
            Self::Ambiguous {
                destination_id,
                publication_confirmed: true,
                ..
            } => (
                Publish::Confirmed,
                Source::Unknown,
                destination_id.as_deref(),
            ),
            Self::Ambiguous {
                destination_id,
                publication_confirmed: false,
                ..
            } => (
                Publish::Unknown,
                Source::Untouched,
                destination_id.as_deref(),
            ),
        };
        ReplayEffects {
            publish,
            source,
            destination_id,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReplayEntry {
    pub selection: ReplaySelection,
    pub outcome: ReplayOutcome,
}

#[derive(Debug)]
pub struct ReplayReport {
    pub source: MessageSource,
    pub destination: EntityPath,
    pub entries: Vec<ReplayEntry>,
    /// Why a nonempty bulk operation ended before draining its source.
    pub stopped: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReceiveMode {
    PeekLock,
    ReceiveAndDelete,
}

/// How to settle a peek-locked message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disposition {
    Complete,
    Abandon,
    Defer,
    DeadLetter {
        reason: Option<String>,
        description: Option<String>,
    },
}

impl Disposition {
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Complete => "Complete",
            Self::Abandon => "Abandon",
            Self::Defer => "Defer",
            Self::DeadLetter { .. } => "Dead-letter",
        }
    }

    #[must_use]
    pub fn verb(&self) -> &'static str {
        match self {
            Self::Complete => "Completed",
            Self::Abandon => "Abandoned",
            Self::Defer => "Deferred",
            Self::DeadLetter { .. } => "Dead-lettered",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockAction {
    Renew,
    Settle(Disposition),
}

impl LockAction {
    /// Validate UTF-8 bytes, including characters that take more than one byte.
    pub fn validate(&self, source: &MessageSource) -> Result<(), BackendError> {
        source.require_receivable()?;
        if let Self::Settle(Disposition::DeadLetter {
            reason,
            description,
        }) = self
        {
            if source.is_dead_letter() {
                return Err(BackendError::new(
                    "This source is already a dead-letter queue.",
                ));
            }
            if !reason
                .as_ref()
                .is_some_and(|text| !text.trim().is_empty() && text.len() <= 4096)
                || !description
                    .as_ref()
                    .is_some_and(|text| !text.trim().is_empty() && text.len() <= 4096)
            {
                return Err(BackendError::new(
                    "Enter a dead-letter reason and description, each at most 4,096 UTF-8 bytes.",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum LockOutcome {
    Renewed(time::OffsetDateTime),
    Settled,
    /// The disposition was queued by the SDK; there is no broker acknowledgment.
    Submitted,
    Expired(time::OffsetDateTime),
    Unavailable(String),
    /// No request was made for this delivery.
    NotAttempted(String),
    /// An attempted operation did not return a verifiable result.
    Uncertain(String),
    /// The response is uncertain and this source's receiver was retired.
    ReceiverLost(String),
}

#[derive(Debug)]
pub struct LockEntry {
    pub delivery: HeldDelivery,
    pub outcome: LockOutcome,
}

#[derive(Debug)]
pub struct LockReport {
    pub action: LockAction,
    pub entries: Vec<LockEntry>,
}

/// A reviewed file bound to the exact connection generation that read it.
#[cfg(not(target_arch = "wasm32"))]
pub struct ReviewedNamespaceFile {
    pub(crate) ns: NamespaceId,
    pub(crate) generation: RequestId,
    pub(crate) path: std::path::PathBuf,
    pub(crate) contents: Vec<u8>,
    pub(crate) review: sift_mgmt::transfer::ImportReview,
}

#[cfg(not(target_arch = "wasm32"))]
impl ReviewedNamespaceFile {
    #[must_use]
    pub fn review(&self) -> &sift_mgmt::transfer::ImportReview {
        &self.review
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl std::fmt::Debug for ReviewedNamespaceFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReviewedNamespaceFile")
            .field("ns", &self.ns)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// UI → backend.
#[derive(Debug)]
pub enum Command {
    /// Resolve the profile's secret, build a management client, and validate
    /// the connection with `GET /$namespaceinfo`.
    Connect {
        req: RequestId,
        profile: NamespaceProfile,
        secret: SecretString,
    },
    /// Launch Azure CLI browser sign-in, then connect the saved Entra profile.
    SignIn {
        req: RequestId,
        profile: NamespaceProfile,
    },
    Disconnect {
        ns: NamespaceId,
    },
    ListQueues {
        req: RequestId,
        ns: NamespaceId,
    },
    ListTopics {
        req: RequestId,
        ns: NamespaceId,
    },
    ListSubscriptions {
        req: RequestId,
        ns: NamespaceId,
        topic: String,
    },
    ListRules {
        req: RequestId,
        ns: NamespaceId,
        topic: String,
        subscription: String,
    },
    GetEntity {
        req: RequestId,
        ns: NamespaceId,
        path: EntityPath,
    },
    CreateEntity {
        req: RequestId,
        ns: NamespaceId,
        desc: EntityDescription,
    },
    UpdateEntity {
        req: RequestId,
        ns: NamespaceId,
        desc: EntityDescription,
    },
    /// Compare the desktop review with the broker before replacing the rule.
    ReplaceReviewedRule {
        req: RequestId,
        ns: NamespaceId,
        original: Box<RuleInfo>,
        draft: Box<RuleProperties>,
    },
    /// Apply a full properties update only if its status is still current.
    UpdateEntityIfStatusUnchanged {
        req: RequestId,
        ns: NamespaceId,
        desc: EntityDescription,
    },
    /// Read the expected entity kind and its server-side write validator.
    #[cfg(not(target_arch = "wasm32"))]
    GetEntityForWrite {
        ns: NamespaceId,
        path: EntityPath,
        reply: crossbeam_channel::Sender<
            Result<(EntityInfo, sift_mgmt::EntityRevision), BackendError>,
        >,
    },
    #[cfg(not(target_arch = "wasm32"))]
    UpdateEntityAtRevision {
        req: RequestId,
        ns: NamespaceId,
        desc: EntityDescription,
        revision: sift_mgmt::EntityRevision,
    },
    #[cfg(not(target_arch = "wasm32"))]
    DeleteEntityAtRevision {
        req: RequestId,
        ns: NamespaceId,
        path: EntityPath,
        revision: sift_mgmt::EntityRevision,
    },
    DeleteEntity {
        req: RequestId,
        ns: NamespaceId,
        path: EntityPath,
    },
    PeekMessages {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        /// Peek from this sequence number onward; `None` starts at the front.
        from_seq: Option<i64>,
        count: u32,
    },
    /// One isolated, cancellable, zero-prefetch archive reader.
    #[cfg(not(target_arch = "wasm32"))]
    OpenArchive(crate::archive::reader::ReadSession),
    /// Read the same broker page as Peek without formatting or inflating bodies.
    #[cfg(not(target_arch = "wasm32"))]
    InspectMessages {
        req: RequestId,
        generation: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        from_seq: Option<i64>,
        count: u32,
        /// `None` omits bytes; `Some` caps the whole page before copying bodies.
        payload_budget: Option<usize>,
        reply: crossbeam_channel::Sender<crate::InspectionPage>,
    },
    ReceiveMessages {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        mode: ReceiveMode,
        count: u32,
    },
    ActOnLocks {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        selected: Vec<HeldDelivery>,
        action: LockAction,
    },
    SendMessages {
        req: RequestId,
        ns: NamespaceId,
        target: EntityPath,
        messages: Vec<OutboundMessage>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    AdvancedBulk(Box<crate::bulk::Job>),
    SendImportedBatch {
        op: OpId,
        route: crate::RouteConnection,
        target: EntityPath,
        batch: ImportedBatch,
        progress: BatchProgress,
    },
    StatelessWrite {
        op: OpId,
        route: crate::RouteConnection,
        target: EntityPath,
        write: crate::StatelessWrite,
        phase: crate::WritePhase,
    },
    /// Schedule messages for future enqueue; the response carries their
    /// scheduled sequence numbers.
    ScheduleMessages {
        req: RequestId,
        ns: NamespaceId,
        target: EntityPath,
        messages: Vec<OutboundMessage>,
        enqueue_at: time::OffsetDateTime,
    },
    /// Cancel a scheduled message by its sequence number.
    CancelScheduled {
        req: RequestId,
        ns: NamespaceId,
        target: EntityPath,
        sequence_number: i64,
    },
    /// Retrieve previously deferred messages by sequence number (peek-lock).
    ReceiveDeferred {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        sequence_numbers: Vec<i64>,
    },
    /// Accept and hold a named or next available session, then peek it.
    BrowseSession {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        /// `None` accepts the next available session.
        session_id: Option<String>,
        count: u32,
    },
    ReceiveSession {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        lease_id: Uuid,
        count: u32,
        /// Empty receives active messages; otherwise retrieves deferred ones.
        sequence_numbers: Vec<i64>,
    },
    RenewSession {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        lease_id: Uuid,
        /// `Some` verifies a received delivery is still held. Both renew its
        /// owning session: Azure session messages share the session lock.
        lock_token: Option<String>,
    },
    SessionState {
        req: RequestId,
        target: SessionStateTarget,
        /// A read when absent; otherwise submit the change once.
        change: Option<SessionStateChange>,
    },
    SettleSessionMessage {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        lease_id: Uuid,
        lock_token: String,
        disposition: Disposition,
    },
    ReleaseSession {
        ns: NamespaceId,
        source: MessageSource,
        lease_id: Uuid,
    },
    /// Export the namespace's entity descriptions to a JSON file.
    ExportNamespace {
        req: RequestId,
        ns: NamespaceId,
        path: std::path::PathBuf,
    },
    #[cfg(not(target_arch = "wasm32"))]
    ReviewNamespaceImport {
        req: RequestId,
        ns: NamespaceId,
        generation: RequestId,
        path: std::path::PathBuf,
        policy: sift_mgmt::ImportPolicy,
    },
    #[cfg(not(target_arch = "wasm32"))]
    ApplyReviewedNamespaceImport {
        req: RequestId,
        review: Box<ReviewedNamespaceFile>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    ReadNamespaceExport {
        ns: NamespaceId,
        reply: crossbeam_channel::Sender<Result<sift_mgmt::NamespaceExport, BackendError>>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    ReadNamespaceImportReview {
        ns: NamespaceId,
        export: Box<sift_mgmt::NamespaceExport>,
        policy: sift_mgmt::ImportPolicy,
        reply: crossbeam_channel::Sender<Result<sift_mgmt::transfer::ImportReview, BackendError>>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    ApplyNamespaceImport {
        ns: NamespaceId,
        review: Box<sift_mgmt::transfer::ImportReview>,
        deadline: std::time::Instant,
        reply: crossbeam_channel::Sender<Result<sift_mgmt::transfer::ImportReceipt, BackendError>>,
    },
    /// Drain all messages from a queue/subscription (or its dead-letter
    /// sub-queue) using receive-and-delete.
    StartPurge {
        op: OpId,
        ns: NamespaceId,
        source: MessageSource,
    },
    /// Move every message from a dead-letter sub-queue back onto `target`.
    StartResubmit {
        op: OpId,
        ns: NamespaceId,
        source: MessageSource,
        target: EntityPath,
    },
    ReplaySelected {
        op: OpId,
        ns: NamespaceId,
        source: MessageSource,
        selected: Vec<ReplaySelection>,
    },
    ReplayRouted {
        op: OpId,
        source: MessageSource,
        plan: crate::ReplayPlan,
        progress: crate::ReplayProgress,
    },
    CancelOp(OpId),
    /// Update the live retry policy for read-only management `GET` requests.
    UpdateRetryConfig(RetryConfig),
    Shutdown,
}

/// Backend → UI.
#[derive(Debug)]
pub enum Event {
    Connected {
        req: RequestId,
        ns: NamespaceId,
        result: Result<NamespaceInfo, BackendError>,
    },
    /// A messaging-only connection has no namespace or entity metadata.
    ConnectedEntity {
        req: RequestId,
        ns: NamespaceId,
        host: String,
        entity: EntityPath,
        session_id: Option<String>,
        requires_session: bool,
    },
    Disconnected {
        ns: NamespaceId,
    },
    Queues {
        req: RequestId,
        ns: NamespaceId,
        result: Result<Vec<QueueInfo>, BackendError>,
    },
    Topics {
        req: RequestId,
        ns: NamespaceId,
        result: Result<Vec<TopicInfo>, BackendError>,
    },
    Subscriptions {
        req: RequestId,
        ns: NamespaceId,
        topic: String,
        result: Result<Vec<SubscriptionInfo>, BackendError>,
    },
    Rules {
        req: RequestId,
        ns: NamespaceId,
        topic: String,
        subscription: String,
        result: Result<Vec<RuleInfo>, BackendError>,
    },
    Entity {
        req: RequestId,
        ns: NamespaceId,
        path: EntityPath,
        result: Result<EntityInfo, BackendError>,
    },
    Mutated {
        req: RequestId,
        ns: NamespaceId,
        op: MutationOp,
        path: EntityPath,
        result: Result<Option<EntityInfo>, BackendError>,
    },
    Messages {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        /// The `from_seq` of the request; `Some` means "append to the view".
        from_seq: Option<i64>,
        /// True when these came from a receive (destructive or locking)
        /// rather than a peek.
        received: bool,
        /// Backend completion time, independent of the UI event queue.
        completed_at: time::OffsetDateTime,
        result: Result<Vec<SiftMessage>, BackendError>,
    },
    /// A fetch retired its delivery receiver. Existing rows remain inspectable.
    LocksInvalidated {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
    },
    LocksFinished {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        report: LockReport,
    },
    Sent {
        req: RequestId,
        ns: NamespaceId,
        target: EntityPath,
        count: usize,
        /// Sequence numbers when this was a schedule; empty for a plain send.
        result: Result<Vec<i64>, BackendError>,
    },
    BatchSendFinished {
        op: OpId,
        ns: NamespaceId,
        target: EntityPath,
        report: BatchSendReport,
    },
    StatelessWriteFinished {
        op: OpId,
        route: crate::RouteConnection,
        target: EntityPath,
        receipt: crate::StatelessReceipt,
    },
    ScheduledCancelled {
        req: RequestId,
        ns: NamespaceId,
        target: EntityPath,
        sequence_number: i64,
        result: Result<(), BackendError>,
    },
    /// One-line summary of an import/export, e.g. "exported 12 entities".
    NamespaceTransfer {
        req: RequestId,
        ns: NamespaceId,
        result: Result<String, BackendError>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    NamespaceImportReviewed {
        req: RequestId,
        result: Result<Box<ReviewedNamespaceFile>, BackendError>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    NamespaceImportApplied {
        req: RequestId,
        result: Result<sift_mgmt::transfer::ImportReceipt, BackendError>,
    },
    OpProgress {
        op: OpId,
        ns: NamespaceId,
        kind: OpKind,
        /// Items processed so far.
        done: u64,
        /// Human-readable target, e.g. `orders/$DeadLetterQueue`.
        target: String,
    },
    OpFinished {
        op: OpId,
        ns: NamespaceId,
        result: Result<OpSummary, BackendError>,
        cancelled: bool,
    },
    ReplayFinished {
        op: OpId,
        ns: NamespaceId,
        result: Result<ReplayReport, BackendError>,
    },
    Session {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        result: Result<SessionSnapshot, BackendError>,
    },
    SessionSettled {
        req: RequestId,
        ns: NamespaceId,
        source: MessageSource,
        lease_id: Uuid,
        lock_token: String,
        disposition: Disposition,
        result: Result<SessionSettlement, BackendError>,
    },
    SessionState {
        req: RequestId,
        target: SessionStateTarget,
        result: Result<SessionState, SessionStateError>,
    },
}

/// Management outcomes kept separate from user-facing diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagementFailure {
    Authorization,
    NotFound,
    Rejected,
    Uncertain,
    RuleReadFailed,
    RuleStale,
    RuleRestored,
    RuleRestorationFailed,
}

impl From<&MgmtError> for ManagementFailure {
    fn from(error: &MgmtError) -> Self {
        match error {
            MgmtError::Unauthorized { .. }
            | MgmtError::Forbidden { .. }
            | MgmtError::Authentication(_) => Self::Authorization,
            MgmtError::NotFound { .. } => Self::NotFound,
            MgmtError::BadRequest { .. } | MgmtError::Conflict { .. } | MgmtError::Url(_) => {
                Self::Rejected
            }
            _ => Self::Uncertain,
        }
    }
}

/// A user-presentable error from a backend operation.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct BackendError {
    pub message: String,
    /// Raw server/library detail for a "show details" expander.
    pub detail: Option<String>,
    pub management_failure: Option<ManagementFailure>,
}

impl BackendError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            detail: None,
            management_failure: None,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn management(kind: ManagementFailure, message: impl Into<String>) -> Self {
        Self {
            management_failure: Some(kind),
            ..Self::new(message)
        }
    }

    /// Known REST and pinned SDK authorization errors. The broker detail is
    /// deliberately not needed for classification.
    pub fn authorization_denied(&self) -> bool {
        authorization_denied(&self.message)
    }

    /// The pinned SDK exposes a definitive management rejection through its
    /// transparent error display. Transport and decode errors have no status.
    #[must_use]
    pub fn management_status(&self) -> Option<u16> {
        let rest = self
            .message
            .strip_prefix("StatusError {code: StatusCode(")?;
        let (status, _) = rest.split_once("), description: ")?;
        status.parse().ok()
    }

    /// Service Bus reports lock loss in AMQP condition text. These errors
    /// cannot be retried against the same receiver or delivery.
    #[must_use]
    pub fn lock_lost(&self) -> bool {
        let message = self.message.to_ascii_lowercase();
        self.session_lock_lost()
            || message.contains("message-lock-lost")
            || (message.contains("lock")
                && (message.contains("expired")
                    || message.contains("lost")
                    || message.contains("invalid")))
            || message.contains("lock is no longer held")
    }

    #[must_use]
    pub fn session_lock_lost(&self) -> bool {
        let message = self.message.to_ascii_lowercase();
        message.contains("session-lock-lost")
            || (message.contains("session")
                && message.contains("lock")
                && (message.contains("expired") || message.contains("lost")))
            || message.contains("session is no longer held")
    }
}

pub(crate) fn authorization_denied(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.starts_with("unauthorized:")
        || message.starts_with("forbidden:")
        || message.starts_with("authentication failed:")
        || message.contains("unauthorizedaccess")
        || message.contains("unauthorized-access")
        || message.contains("sign-in is required")
        || message.contains("status code: 401")
        || message.contains("status code: 403")
        || message.contains("statuscode(401)")
        || message.contains("statuscode(403)")
}

impl From<MgmtError> for BackendError {
    fn from(e: MgmtError) -> Self {
        let detail = match &e {
            MgmtError::Unauthorized { detail }
            | MgmtError::Forbidden { detail }
            | MgmtError::Conflict { detail }
            | MgmtError::BadRequest { detail }
            | MgmtError::Throttled { detail }
            | MgmtError::Server { detail, .. } => Some(detail.clone()).filter(|d| !d.is_empty()),
            _ => None,
        };
        Self {
            message: e.to_string(),
            detail,
            management_failure: Some(ManagementFailure::from(&e)),
        }
    }
}

/// Cloneable handle the UI uses to mint request ids and send commands.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone)]
pub struct BackendHandle {
    cmd_tx: tokio::sync::mpsc::UnboundedSender<Command>,
    next_id: Arc<AtomicU64>,
}

#[cfg(not(target_arch = "wasm32"))]
impl BackendHandle {
    pub(crate) fn new(cmd_tx: tokio::sync::mpsc::UnboundedSender<Command>) -> Self {
        Self {
            cmd_tx,
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    #[must_use]
    pub fn next_request(&self) -> RequestId {
        RequestId(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    #[must_use]
    pub fn next_op(&self) -> OpId {
        OpId(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Send a command, logging a closed command channel.
    pub fn send(&self, cmd: Command) {
        if !self.try_send(cmd) {
            tracing::warn!("backend command channel is closed; command dropped");
        }
    }

    /// Report whether the backend accepted the command into its queue.
    #[must_use]
    pub fn try_send(&self, cmd: Command) -> bool {
        self.cmd_tx.send(cmd).is_ok()
    }
}
