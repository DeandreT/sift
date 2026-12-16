//! UI-side application state: plain data owned by the app, mutated only on
//! the UI thread.

use std::collections::{BTreeMap, HashMap, HashSet};

use sift_backend::{
    Disposition, EntityInfo, EntityPath, HeldDelivery, LockAction, LockOutcome, LockReport,
    MessageSource, MessageSubQueue, NamespaceId, OpId, OpKind, ReceiveMode, ReplayOutcome,
    ReplayReport, ReplaySelection, RequestId,
};
use sift_backend::{
    SessionSettlement, SessionState, SessionStateChange, SessionStateError, SessionStateTarget,
};
#[cfg(not(target_arch = "wasm32"))]
use sift_core::config::TriageViewEdit;
use sift_core::config::{MessageTableSettings, ProfileEnvironment, SortDirection};
use sift_core::message::{OutboundMessage, SiftMessage};
use sift_mgmt::{NamespaceInfo, QueueInfo, RuleInfo, SubscriptionInfo, TopicInfo};
use uuid::Uuid;

/// An entity qualified by the namespace connection it lives on, so multiple
/// simultaneous connections can hold same-named entities apart.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ScopedEntity {
    pub ns: NamespaceId,
    pub path: EntityPath,
}

impl ScopedEntity {
    #[must_use]
    pub fn new(ns: NamespaceId, path: EntityPath) -> Self {
        Self { ns, path }
    }
}

/// One namespace connection held by the UI. `info` is `None` while the
/// connection attempt is still in flight.
#[derive(Debug)]
pub struct Connection {
    pub profile_id: Uuid,
    pub name: String,
    /// Captured at connect time so editing a saved profile cannot relabel a
    /// live connection to a different endpoint.
    pub environment: Option<ProfileEnvironment>,
    pub generation: RequestId,
    pub info: Option<NamespaceInfo>,
    pub scope: Option<EntityPath>,
    pub scoped_session_required: bool,
    pub tree: EntityTree,
}

impl Connection {
    #[must_use]
    pub fn connecting(
        profile_id: Uuid,
        name: String,
        environment: Option<ProfileEnvironment>,
    ) -> Self {
        Self {
            profile_id,
            name,
            environment,
            generation: RequestId(0),
            info: None,
            scope: None,
            scoped_session_required: false,
            tree: EntityTree::default(),
        }
    }

    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.info.is_some()
    }

    pub fn can_manage(&self) -> bool {
        self.is_connected() && self.scope.is_none()
    }

    pub fn allows_entity(&self, entity: &EntityPath) -> bool {
        self.is_connected() && self.scope.as_ref().is_none_or(|scope| scope == entity)
    }
}

/// An in-flight connect attempt, tracked so a stale response can be ignored.
#[derive(Debug, Clone)]
pub struct PendingConnect {
    pub req: RequestId,
    pub profile_id: Uuid,
    pub name: String,
    pub environment: Option<ProfileEnvironment>,
}

/// Lifecycle of lazily-fetched data.
#[derive(Debug, Clone, Default)]
pub enum Loadable<T> {
    #[default]
    NotLoaded,
    Loading,
    Loaded(T),
    Failed(String),
}

/// The entity tree model for one connected namespace. Data-only; the tree
/// panel renders whatever is here and emits load actions for missing pieces.
#[derive(Debug, Default)]
pub struct EntityTree {
    pub queues: Loadable<Vec<QueueInfo>>,
    pub topics: Loadable<Vec<TopicInfo>>,
    /// Keyed by topic path.
    pub subscriptions: HashMap<String, Loadable<Vec<SubscriptionInfo>>>,
    /// Keyed by (topic, subscription).
    pub rules: HashMap<(String, String), Loadable<Vec<RuleInfo>>>,
}

/// Case-insensitive substring filter over the tree, with a short debounce so
/// typing doesn't recompute every keystroke. One filter applies across all
/// connections.
#[derive(Debug, Default)]
pub struct TreeFilter {
    /// The text currently in the filter box.
    pub text: String,
    /// The debounced text actually applied to matching.
    applied: String,
    /// Set to request focus on the next frame (from Ctrl+F).
    pub focus_requested: bool,
    apply_at: Option<f64>,
}

/// Debounce window for the tree filter.
const FILTER_DEBOUNCE: std::time::Duration = std::time::Duration::from_millis(250);

impl TreeFilter {
    /// Note that the text changed; starts the debounce timer.
    pub fn on_edit(&mut self, now: f64) {
        self.apply_at = Some(now + FILTER_DEBOUNCE.as_secs_f64());
    }

    /// Return the remaining delay if the repaint arrived before the deadline.
    pub fn tick(&mut self, now: f64) -> Option<std::time::Duration> {
        let deadline = self.apply_at?;
        if now < deadline {
            return Some(std::time::Duration::from_secs_f64(deadline - now));
        }
        self.applied = self.text.trim().to_lowercase();
        self.apply_at = None;
        None
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.applied.clear();
        self.apply_at = None;
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        !self.applied.is_empty()
    }

    /// Does `name` match the applied filter? An empty filter matches all.
    #[must_use]
    pub fn matches(&self, name: &str) -> bool {
        self.applied.is_empty() || name.to_lowercase().contains(&self.applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_countdown_rounds_up_and_expires_at_the_deadline() {
        let deadline = time::OffsetDateTime::UNIX_EPOCH;
        let early = deadline - time::Duration::milliseconds(1_001);
        let almost = deadline - time::Duration::milliseconds(1);
        let late = deadline + time::Duration::milliseconds(1);

        assert_eq!(
            LockCountdown::at(deadline, early),
            LockCountdown::Remaining(2)
        );
        assert_eq!(
            LockCountdown::at(deadline, almost),
            LockCountdown::Remaining(1)
        );
        assert_eq!(
            LockCountdown::at(deadline, deadline),
            LockCountdown::Expired
        );
        assert_eq!(LockCountdown::at(deadline, late), LockCountdown::Expired);
    }

    fn applied(text: &str) -> TreeFilter {
        let mut f = TreeFilter {
            text: text.to_owned(),
            ..TreeFilter::default()
        };
        f.on_edit(0.0);
        assert_eq!(f.tick(1.0), None);
        f
    }

    #[test]
    fn early_repaint_keeps_the_filter_pending() {
        let mut filter = TreeFilter::default();
        filter.text.push_str("orders");
        filter.on_edit(0.0);
        assert_eq!(
            filter.tick(0.24),
            Some(std::time::Duration::from_millis(10))
        );
        assert!(!filter.is_active());
        assert_eq!(filter.tick(0.25), None);
        assert!(!filter.matches("billing"));
    }

    #[test]
    fn empty_filter_matches_everything() {
        let f = TreeFilter::default();
        assert!(f.matches("anything"));
        assert!(!f.is_active());
    }

    #[test]
    fn matching_is_case_insensitive_substring() {
        let f = applied("Order");
        assert!(f.is_active());
        assert!(f.matches("orders"));
        assert!(f.matches("PROCESS-ORDERS"));
        assert!(!f.matches("invoices"));
    }

    #[test]
    fn clear_resets_active_state() {
        let mut f = applied("x");
        assert!(f.is_active());
        f.clear();
        assert!(!f.is_active());
        assert!(f.matches("anything"));
    }
}

impl EntityTree {
    /// Forget loaded data (on disconnect or refresh-all).
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Drop the cached list that contains `path`, forcing a reload.
    pub fn invalidate_list_for(&mut self, path: &EntityPath) {
        match path {
            EntityPath::Queue(_) => self.queues = Loadable::NotLoaded,
            EntityPath::Topic(_) => {
                self.topics = Loadable::NotLoaded;
            }
            EntityPath::Subscription { topic, .. } => {
                self.subscriptions.remove(topic);
            }
            EntityPath::Rule {
                topic,
                subscription,
                ..
            } => {
                self.rules.remove(&(topic.clone(), subscription.clone()));
            }
        }
    }
}

/// Inner page of an entity tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum EntityPage {
    #[default]
    Overview,
    Messages,
    DeadLetter,
    TransferDeadLetter,
    Sessions,
}

impl EntityPage {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Messages => "Messages",
            Self::DeadLetter => "Dead-letter",
            Self::TransferDeadLetter => "Transfer dead-letter",
            Self::Sessions => "Sessions",
        }
    }

    pub(crate) const fn message_sub_queue(self) -> Option<MessageSubQueue> {
        match self {
            Self::Messages => Some(MessageSubQueue::Main),
            Self::DeadLetter => Some(MessageSubQueue::DeadLetter),
            Self::TransferDeadLetter => Some(MessageSubQueue::TransferDeadLetter),
            Self::Overview | Self::Sessions => None,
        }
    }

    /// Return the entity page that displays messages from this sub-queue.
    #[must_use]
    pub const fn for_message_sub_queue(sub_queue: MessageSubQueue) -> Self {
        match sub_queue {
            MessageSubQueue::Main => Self::Messages,
            MessageSubQueue::DeadLetter => Self::DeadLetter,
            MessageSubQueue::TransferDeadLetter => Self::TransferDeadLetter,
        }
    }
}

/// Held session and pending request state for one entity.
#[derive(Debug, Default)]
pub struct SessionsView {
    /// Optional session id to accept; empty accepts the next available.
    pub session_id_input: String,
    pub(crate) deferred_sequence_input: String,
    pub loading: bool,
    pub error: Option<String>,
    pub snapshot: Option<sift_backend::SessionSnapshot>,
    pub(crate) selected_sequence: Option<i64>,
    pub(crate) recovery: Option<SessionRecovery>,
    pub(crate) settlement_receipt: Option<SessionReceipt>,
    pub(crate) body_generation: Uuid,
    pub(crate) inspector: crate::ui::messages_view::MessageInspector,
    pub(crate) state_editor: crate::ui::session_state::StateEditor,
    pending_state: Option<(SessionStateTarget, Option<SessionStateChange>)>,
    state_read_required: HashSet<String>,
    #[cfg(not(target_arch = "wasm32"))]
    state_endpoint: Option<String>,
    /// Responses must match this request before they can change the view.
    pub pending_request: Option<RequestId>,
    pub pending_message: Option<String>,
    pub deferred: Vec<i64>,
    pub dead_letter_reason: String,
    pub dead_letter_description: String,
    /// Messages fetched per operation.
    pub fetch_count: u32,
}

#[derive(Debug)]
pub(crate) struct SessionRecovery {
    pub session_id: String,
    pub sequence: Option<i64>,
    pub end: SessionEnd,
}

#[derive(Debug)]
pub(crate) struct SessionReceipt {
    pub session_id: String,
    pub sequence: i64,
    pub disposition: &'static str,
    pub effect: SessionEffect,
    pending: Option<PendingSessionSettlement>,
}

#[derive(Debug)]
struct PendingSessionSettlement {
    request: RequestId,
    lease_id: Uuid,
    token: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SessionEffect {
    Pending,
    Submitted,
    Confirmed,
    Unknown,
    ReceiverLost,
    Simulated,
}

impl SessionEffect {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Submitted => "Submitted · broker did not confirm",
            Self::Confirmed => "Confirmed",
            Self::Unknown => "Unknown · reconcile before retrying",
            Self::ReceiverLost => "Unknown · owning receiver lost",
            Self::Simulated => "Applied in simulation",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SessionEnd {
    Released,
    Expired,
    Lost,
}

impl SessionEnd {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Released => "Released locally",
            Self::Expired => "Session lock expired",
            Self::Lost => "Owning session receiver lost",
        }
    }
}

impl SessionsView {
    #[must_use]
    pub fn new(fetch_count: u32) -> Self {
        Self {
            fetch_count,
            ..Self::default()
        }
    }

    pub fn begin(&mut self, req: RequestId, token: Option<String>) {
        self.loading = true;
        self.error = None;
        self.pending_request = Some(req);
        self.pending_message = token;
    }

    /// Invalidate late responses while keeping the view's input preferences.
    pub fn release(&mut self) -> Option<Uuid> {
        let now = time::OffsetDateTime::now_utc();
        let end = if self
            .snapshot
            .as_ref()
            .is_some_and(|held| held.lock_expired(now))
        {
            SessionEnd::Expired
        } else {
            SessionEnd::Released
        };
        self.end_lease(end)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn receiver_lost(&mut self) {
        if self.snapshot.is_some() || self.loading {
            self.end_lease(SessionEnd::Lost);
            self.error =
                Some("The backend stopped. Accept the session again after reconnecting.".into());
        }
    }

    fn end_lease(&mut self, end: SessionEnd) -> Option<Uuid> {
        if let Some((target, Some(_))) = &self.pending_state {
            // Releasing during a write abandons the result, not the write.
            self.state_read_required.insert(target.session_id.clone());
        }
        let held = self.snapshot.take();
        if let Some(receipt) = &mut self.settlement_receipt
            && receipt.effect == SessionEffect::Pending
        {
            receipt.effect = if matches!(end, SessionEnd::Lost) {
                SessionEffect::ReceiverLost
            } else {
                SessionEffect::Unknown
            };
        }
        if let Some(held) = &held {
            self.recovery = Some(SessionRecovery {
                session_id: held.session_id.clone(),
                sequence: MessagesView::sequence(&self.deferred_sequence_input)
                    .or_else(|| {
                        let token = self.pending_message.as_deref()?;
                        held.messages
                            .iter()
                            .find(|row| row.lock_token.as_deref() == Some(token))
                            .map(|row| row.sequence_number)
                    })
                    .or(self.selected_sequence)
                    .or_else(|| {
                        self.settlement_receipt
                            .as_ref()
                            .filter(|receipt| receipt.session_id == held.session_id)
                            .map(|receipt| receipt.sequence)
                    }),
                end,
            });
        }
        self.loading = false;
        self.pending_request = None;
        self.pending_message = None;
        self.pending_state = None;
        self.state_editor.reset_preview();
        self.deferred.clear();
        self.selected_sequence = None;
        self.inspector = crate::ui::messages_view::MessageInspector::default();
        held.map(|snapshot| snapshot.lease_id)
    }

    /// Keep the selected delivery and its inspector position on refreshes of
    /// the same lease, including a receive replacing its peeked metadata.
    pub fn replace_snapshot(&mut self, mut next: sift_backend::SessionSnapshot) {
        if self.state_read_required.contains(&next.session_id) {
            next.state = SessionState::Unavailable;
        }
        if self
            .snapshot
            .as_ref()
            .is_none_or(|current| current.lease_id != next.lease_id)
        {
            self.state_editor.reset_preview();
        }
        self.selected_sequence = self.selected_sequence.filter(|&sequence| {
            self.snapshot
                .as_ref()
                .is_some_and(|current| current.lease_id == next.lease_id)
                && next
                    .messages
                    .iter()
                    .any(|row| row.sequence_number == sequence)
        });
        if let Some(sequence) = self.selected_sequence
            && let Some(old) = self.snapshot.as_mut().and_then(|current| {
                current
                    .messages
                    .iter_mut()
                    .find(|row| row.sequence_number == sequence)
            })
            && let Some(new) = next
                .messages
                .iter_mut()
                .find(|row| row.sequence_number == sequence)
            && old.body == new.body
            && old.content_type == new.content_type
        {
            std::mem::swap(&mut old.body, &mut new.body);
        } else {
            self.body_generation = Uuid::new_v4();
        }
        self.snapshot = Some(next);
    }

    pub fn state_target_is_current(
        &self,
        target: &SessionStateTarget,
        now: time::OffsetDateTime,
    ) -> bool {
        target.source.sub_queue == MessageSubQueue::Main
            && self.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.lease_id == target.lease_id
                    && snapshot.session_id == target.session_id
                    && !snapshot.lock_expired(now)
            })
    }

    pub fn state_change_reviewed(
        &self,
        target: &SessionStateTarget,
        change: &SessionStateChange,
    ) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| self.state_editor.reviewed(target, &snapshot.state, change))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn bind_state_endpoint(&mut self, endpoint: Option<&str>) {
        if self.state_endpoint.as_deref() != endpoint {
            self.state_editor.park_draft();
            self.recovery = None;
            self.settlement_receipt = None;
            self.session_id_input.clear();
            self.deferred_sequence_input.clear();
            self.state_endpoint = endpoint.map(str::to_owned);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn matches_endpoint(&self, profile: &sift_core::config::NamespaceProfile) -> bool {
        profile.data_scope.is_none()
            && profile.sas_credential_scope.is_none()
            && profile.scope_session_id.is_none()
            && self.state_endpoint.as_deref().is_some_and(|endpoint| {
                profile
                    .endpoint
                    .as_ref()
                    .is_some_and(|saved| saved.as_str() == endpoint)
            })
    }

    pub fn begin_state(
        &mut self,
        req: RequestId,
        target: SessionStateTarget,
        change: Option<SessionStateChange>,
    ) {
        self.begin(req, None);
        self.pending_state = Some((target, change));
    }

    pub fn finish_state(
        &mut self,
        req: RequestId,
        target: &SessionStateTarget,
        result: Result<SessionState, SessionStateError>,
    ) -> bool {
        if self.pending_request != Some(req)
            || self
                .pending_state
                .as_ref()
                .is_none_or(|(sent, _)| sent != target)
            || self.snapshot.as_ref().is_none_or(|current| {
                current.lease_id != target.lease_id || current.session_id != target.session_id
            })
        {
            return false;
        }
        self.loading = false;
        self.pending_request = None;
        let change = self.pending_state.take().and_then(|(_, change)| change);
        self.state_editor.reset_preview();
        match result {
            Ok(state) => {
                if change.is_none() {
                    self.state_read_required.remove(&target.session_id);
                }
                if let Some(snapshot) = &mut self.snapshot {
                    snapshot.state = state;
                }
                if matches!(change, Some(SessionStateChange::Set(_))) {
                    self.state_editor.discard();
                }
            }
            Err(failure) => {
                if failure.outcome_unknown {
                    self.state_read_required.insert(target.session_id.clone());
                }
                if failure.error.session_lock_lost() {
                    self.end_lease(SessionEnd::Lost);
                } else if (failure.outcome_unknown || change.is_none())
                    && let Some(snapshot) = &mut self.snapshot
                {
                    snapshot.state = SessionState::Unavailable;
                }
                self.error = Some(if failure.outcome_unknown {
                    format!(
                        "Session state write not confirmed. Read the current state before trying again. {}",
                        failure.error.message
                    )
                } else {
                    failure.error.message
                });
            }
        }
        true
    }

    pub fn finish(
        &mut self,
        req: RequestId,
        result: Result<sift_backend::SessionSnapshot, sift_backend::BackendError>,
    ) -> Option<Uuid> {
        if self.pending_request != Some(req) {
            return result
                .ok()
                .map(|snapshot| snapshot.lease_id)
                .filter(|lease_id| {
                    self.snapshot
                        .as_ref()
                        .is_none_or(|snapshot| snapshot.lease_id != *lease_id)
                });
        }
        self.loading = false;
        self.pending_request = None;
        match result {
            Ok(snapshot) => {
                self.deferred.retain(|sequence| {
                    !snapshot
                        .messages
                        .iter()
                        .any(|row| row.sequence_number == *sequence && row.lock_token.is_some())
                });
                self.replace_snapshot(snapshot);
                self.error = None;
            }
            Err(error) => {
                if error.session_lock_lost() {
                    self.end_lease(SessionEnd::Lost);
                } else if error.lock_lost()
                    && let (Some(snapshot), Some(token)) =
                        (&mut self.snapshot, &self.pending_message)
                {
                    for row in &mut snapshot.messages {
                        if row.lock_token.as_ref() == Some(token) {
                            row.lock_token = None;
                        }
                    }
                }
                self.error = Some(error.message);
            }
        }
        self.pending_message = None;
        None
    }

    /// Retain the submitted identity even if the operator releases the lease.
    pub fn begin_settlement(
        &mut self,
        req: RequestId,
        lease_id: Uuid,
        token: &str,
        disposition: &Disposition,
        now: time::OffsetDateTime,
    ) -> bool {
        let Some(sequence) = self
            .settlement_row(lease_id, token, now)
            .map(|row| row.sequence_number)
        else {
            return false;
        };
        self.record_session_settlement(
            sequence,
            disposition,
            SessionEffect::Pending,
            Some(PendingSessionSettlement {
                request: req,
                lease_id,
                token: token.to_owned(),
            }),
        );
        self.begin(req, Some(token.to_owned()));
        true
    }

    /// Update the receipt for a matching request. Only the active lease's
    /// request can change its rows or controls.
    /// Returns true when the entity counts should be refreshed.
    pub fn finish_settlement(
        &mut self,
        req: RequestId,
        lease_id: Uuid,
        token: &str,
        disposition: &Disposition,
        result: Result<SessionSettlement, sift_backend::BackendError>,
    ) -> bool {
        let Some(receipt) = &mut self.settlement_receipt else {
            return false;
        };
        if receipt.disposition != disposition.label()
            || receipt
                .pending
                .take_if(|pending| {
                    pending.request == req && pending.lease_id == lease_id && pending.token == token
                })
                .is_none()
        {
            return false;
        }
        receipt.effect = match &result {
            Ok(SessionSettlement::Confirmed) => SessionEffect::Confirmed,
            Ok(SessionSettlement::Submitted) => SessionEffect::Submitted,
            Err(error) if error.session_lock_lost() => SessionEffect::ReceiverLost,
            Err(_) => SessionEffect::Unknown,
        };
        if self.pending_request != Some(req)
            || self
                .snapshot
                .as_ref()
                .is_none_or(|snapshot| snapshot.lease_id != lease_id)
        {
            return result.is_ok();
        }
        self.loading = false;
        self.pending_request = None;
        self.pending_message = None;
        match result {
            Ok(_) => {
                if let Some(snapshot) = &mut self.snapshot {
                    if *disposition == Disposition::Defer
                        && let Some(row) = snapshot
                            .messages
                            .iter()
                            .find(|row| row.lock_token.as_deref() == Some(token))
                        && !self.deferred.contains(&row.sequence_number)
                    {
                        self.deferred.push(row.sequence_number);
                    }
                    snapshot
                        .messages
                        .retain(|row| row.lock_token.as_deref() != Some(token));
                }
                self.error = None;
                true
            }
            Err(error) => {
                if error.session_lock_lost() {
                    self.end_lease(SessionEnd::Lost);
                } else if let Some(snapshot) = &mut self.snapshot {
                    for row in &mut snapshot.messages {
                        if row.lock_token.as_deref() == Some(token) {
                            row.lock_token = None;
                            row.locked_until = None;
                        }
                    }
                }
                self.error = Some(
                    "Session settlement could not be confirmed. Inspect before retrying."
                        .to_owned(),
                );
                false
            }
        }
    }

    pub fn record_simulated_session_settlement(
        &mut self,
        sequence: i64,
        disposition: &Disposition,
    ) {
        self.record_session_settlement(sequence, disposition, SessionEffect::Simulated, None);
    }

    fn record_session_settlement(
        &mut self,
        sequence: i64,
        disposition: &Disposition,
        effect: SessionEffect,
        pending: Option<PendingSessionSettlement>,
    ) {
        if let Some(held) = &self.snapshot {
            self.settlement_receipt = Some(SessionReceipt {
                session_id: held.session_id.clone(),
                sequence,
                disposition: disposition.label(),
                effect,
                pending,
            });
        }
    }

    pub fn can_settle(&self, lease_id: Uuid, token: &str, now: time::OffsetDateTime) -> bool {
        self.settlement_row(lease_id, token, now).is_some()
    }

    fn settlement_row(
        &self,
        lease_id: Uuid,
        token: &str,
        now: time::OffsetDateTime,
    ) -> Option<&SiftMessage> {
        let snapshot = self.snapshot.as_ref()?;
        if self.loading || snapshot.lease_id != lease_id || snapshot.lock_expired(now) {
            return None;
        }
        snapshot.messages.iter().find(|row| {
            row.lock_token.as_deref() == Some(token)
                && row.locked_until.is_none_or(|until| until > now)
        })
    }
}

/// Countdown shared by ordinary message locks and session locks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockCountdown {
    Remaining(i64),
    Expired,
}

impl LockCountdown {
    pub(crate) fn at(until: time::OffsetDateTime, now: time::OffsetDateTime) -> Self {
        let remaining = until - now;
        if remaining.is_positive() {
            // Round up so a still-settleable lock never shows zero seconds.
            Self::Remaining(
                remaining.whole_seconds() + i64::from(remaining.subsec_nanoseconds() > 0),
            )
        } else {
            Self::Expired
        }
    }

    pub(crate) fn for_message(message: &SiftMessage, now: time::OffsetDateTime) -> Option<Self> {
        message.lock_token.as_ref()?;
        message.locked_until.map(|until| Self::at(until, now))
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PeekRead {
    pub from_seq: Option<i64>,
    pub count: u32,
    pub append: bool,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub(crate) enum MessageFetch {
    Receive(ReceiveMode),
    Peek(PeekRead),
    TrackedDeferred(Vec<i64>),
    Deferred(i64),
}

#[derive(Debug)]
enum PeekPosition {
    NotStarted,
    Empty,
    After(i64),
}

#[derive(Clone, Copy, Debug)]
pub enum LockReceiptOrigin {
    Broker,
    Simulation,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub(crate) struct PendingLockAction {
    pub request: RequestId,
    pub action: LockAction,
    pub selected: Vec<HeldDelivery>,
    pub earliest_deadline: Option<time::OffsetDateTime>,
}

/// UI state for one message browsing source.
#[derive(Debug)]
pub struct MessagesView {
    pub rows: Vec<SiftMessage>,
    /// Monotonic counter incremented on row mutations so cached table indices stay fresh.
    pub(crate) rows_revision: u64,
    /// Changes whenever a payload is replaced, even if its allocation is reused.
    pub body_generation: Uuid,
    pub selected: Option<usize>,
    /// Sequence numbers in this source, including rows hidden by filters.
    pub(crate) row_selection: HashSet<i64>,
    /// Independent of the single row displayed in the inspector.
    pub(crate) checked_locks: HashSet<String>,
    pub(crate) replay_pending: bool,
    pub last_replay_report: Option<crate::ui::replay::ReplayDialog>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) pending_locks: Option<PendingLockAction>,
    pub(crate) lock_report: Option<crate::ui::lock_report::LockReceipt>,
    pub loading: bool,
    pub error: Option<String>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fetch_error: Option<crate::ui::messages_view::FetchError>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) last_peek: Option<(time::OffsetDateTime, PeekRead)>,
    pub notice: Option<String>,
    pub(crate) sequence_input: String,
    // Keep paging from the last peek even if deferred retrieval changes the grid.
    peek_position: PeekPosition,
    /// Messages fetched per peek/receive.
    pub fetch_count: u32,
    pub(crate) table: MessageTableSettings,
    /// Exact loaded-row filter, local to this source and never part of a saved view.
    pub(crate) correlation_filter: Option<String>,
    pub(crate) row_cache: crate::ui::message_table::MessageTableCache,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) active_triage_view: Option<Uuid>,
    pub(crate) inspector: crate::ui::messages_view::MessageInspector,
    /// Sequence numbers of messages deferred from this view, so they can be
    /// retrieved later (the service returns nothing on defer).
    pub deferred_seqs: Vec<i64>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) pending_fetch: Option<(RequestId, MessageFetch)>,
}

impl MessagesView {
    pub(crate) fn sequence(input: &str) -> Option<i64> {
        input.trim().parse::<i64>().ok().filter(|&seq| seq >= 0)
    }

    pub(crate) fn needs_fetch_acknowledgement(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self
            .fetch_error
            .as_ref()
            .is_some_and(|error| error.destructive);
        #[cfg(target_arch = "wasm32")]
        false
    }

    pub(crate) fn can_fetch(&self) -> bool {
        !self.loading
            && !self.replay_pending
            && !self.lock_operation_pending()
            && !self.needs_fetch_acknowledgement()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn begin_fetch(&mut self, req: RequestId, fetch: MessageFetch) -> bool {
        if !self.can_fetch() {
            return false;
        }
        self.loading = true;
        self.error = None;
        self.fetch_error = None;
        self.notice = None;
        self.pending_fetch = Some((req, fetch));
        true
    }

    #[must_use]
    pub fn new(fetch_count: u32) -> Self {
        Self {
            rows: Vec::new(),
            rows_revision: 0,
            body_generation: Uuid::new_v4(),
            selected: None,
            row_selection: HashSet::new(),
            checked_locks: HashSet::new(),
            replay_pending: false,
            last_replay_report: None,
            #[cfg(not(target_arch = "wasm32"))]
            pending_locks: None,
            lock_report: None,
            loading: false,
            error: None,
            #[cfg(not(target_arch = "wasm32"))]
            fetch_error: None,
            #[cfg(not(target_arch = "wasm32"))]
            last_peek: None,
            notice: None,
            sequence_input: String::new(),
            peek_position: PeekPosition::NotStarted,
            fetch_count,
            table: MessageTableSettings::default(),
            correlation_filter: None,
            row_cache: crate::ui::message_table::MessageTableCache::default(),
            #[cfg(not(target_arch = "wasm32"))]
            active_triage_view: None,
            inspector: crate::ui::messages_view::MessageInspector::default(),
            deferred_seqs: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            pending_fetch: None,
        }
    }

    /// Mark the loaded rows as changed so filtered/sorted indices recompute once.
    pub fn invalidate_row_cache(&mut self) {
        self.rows_revision = self.rows_revision.wrapping_add(1);
    }

    /// Invalidate preview state without scanning or hashing the full payload.
    pub fn invalidate_body_cache(&mut self) {
        self.body_generation = Uuid::new_v4();
    }

    /// Sequence number to continue peeking from.
    #[must_use]
    pub fn next_seq(&self) -> Option<i64> {
        match self.peek_position {
            PeekPosition::NotStarted => self.rows.iter().map(|row| row.sequence_number).max(),
            PeekPosition::Empty => None,
            PeekPosition::After(sequence) => Some(sequence),
        }?
        .checked_add(1)
    }

    #[must_use]
    pub fn has_peeked(&self) -> bool {
        !matches!(self.peek_position, PeekPosition::NotStarted)
    }

    #[must_use]
    pub fn selected_message(&self) -> Option<&SiftMessage> {
        self.selected.and_then(|i| self.rows.get(i))
    }

    pub fn remove_by_lock_token(&mut self, token: &str) {
        self.checked_locks.remove(token);
        if let Some(pos) = self
            .rows
            .iter()
            .position(|m| m.lock_token.as_deref() == Some(token))
        {
            let removed = self.rows.remove(pos);
            self.row_selection.remove(&removed.sequence_number);
            self.invalidate_row_cache();
            match self.selected {
                Some(s) if s == pos => self.selected = None,
                Some(s) if s > pos => self.selected = Some(s - 1),
                _ => {}
            }
        }
    }

    pub(crate) fn clear_row_selection(&mut self) {
        self.row_selection.clear();
        self.row_cache.anchor = None;
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn blocks_reconnect(&self) -> bool {
        self.pending_locks.is_some()
            || self.replay_pending
            || self
                .pending_fetch
                .as_ref()
                .is_some_and(|(_, fetch)| !matches!(fetch, MessageFetch::Peek(_)))
            || self.needs_fetch_acknowledgement()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn reset_connection(&mut self) {
        self.pending_locks = None;
        self.lock_report = None;
        self.last_replay_report = None;
        self.pending_fetch = None;
        self.fetch_error = None;
        self.correlation_filter = None;
        self.last_peek = None;
        self.loading = false;
        self.error = None;
        self.notice = None;
        self.deferred_seqs.clear();
        self.replace_rows(Vec::new());
    }

    pub fn replace_rows(&mut self, rows: Vec<SiftMessage>) {
        self.invalidate_body_cache();
        self.invalidate_row_cache();
        self.rows = rows;
        self.peek_position = PeekPosition::NotStarted;
        self.selected = None;
        self.clear_row_selection();
        self.checked_locks.clear();
    }

    pub fn apply_peek(&mut self, mut rows: Vec<SiftMessage>, start: Option<i64>, append: bool) {
        let frontier = rows.iter().map(|row| row.sequence_number).max();
        self.notice = match (frontier, append, start) {
            (None, true, _) => Some("No more messages were returned.".to_owned()),
            (None, false, Some(sequence)) => Some(format!(
                "No messages were returned at or after sequence #{sequence}."
            )),
            (_, false, Some(sequence))
                if !rows.iter().any(|row| row.sequence_number == sequence) =>
            {
                Some(format!(
                    "Sequence #{sequence} was not returned; showing later messages."
                ))
            }
            _ => None,
        };
        if append {
            if let Some(frontier) = frontier {
                self.peek_position = PeekPosition::After(frontier);
                let mut visible: HashSet<_> =
                    self.rows.iter().map(|row| row.sequence_number).collect();
                rows.retain(|row| visible.insert(row.sequence_number));
                self.append_rows(&mut rows);
            }
        } else {
            let selected = self
                .selected_message()
                .filter(|row| row.lock_token.is_none())
                .map(|row| row.sequence_number);
            self.replace_rows(rows);
            self.selected = selected.and_then(|sequence| {
                self.rows
                    .iter()
                    .position(|row| row.sequence_number == sequence)
            });
            if let Some(index) = self.selected
                && !crate::ui::message_table::export_visible_rows(
                    self,
                    time::OffsetDateTime::now_utc(),
                )
                .contains(&index)
            {
                self.selected = None;
            }
            self.peek_position = frontier.map_or(PeekPosition::Empty, PeekPosition::After);
        }
    }

    pub fn apply_deferred(&mut self, sequence: i64, mut rows: Vec<SiftMessage>) {
        let Some(index) = rows.iter().position(|row| row.sequence_number == sequence) else {
            self.error = Some(format!(
                "No deferred message was returned for sequence #{sequence}."
            ));
            return;
        };
        let received = rows.swap_remove(index);
        self.deferred_seqs.retain(|&seq| seq != sequence);
        if let Some(index) = self
            .rows
            .iter()
            .position(|row| row.sequence_number == sequence)
        {
            if let Some(token) = &self.rows[index].lock_token {
                self.checked_locks.remove(token);
            }
            self.rows[index] = received;
            self.invalidate_body_cache();
        } else {
            self.rows.push(received);
        }
        self.invalidate_row_cache();
        self.notice = Some(format!(
            "Retrieved deferred message #{sequence} with a lock."
        ));
    }

    pub fn append_rows(&mut self, rows: &mut Vec<SiftMessage>) {
        if !rows.is_empty() {
            self.rows.append(rows);
            self.invalidate_row_cache();
        }
    }

    /// Keep the newest loaded rows when the browser simulation reaches its display cap.
    pub fn trim_front_rows(&mut self, keep: usize) {
        let excess = self.rows.len().saturating_sub(keep);
        if excess == 0 {
            return;
        }
        for row in self.rows.drain(..excess) {
            self.row_selection.remove(&row.sequence_number);
            if let Some(token) = row.lock_token {
                self.checked_locks.remove(&token);
            }
        }
        self.selected = self
            .selected
            .and_then(|selected| selected.checked_sub(excess));
        self.invalidate_row_cache();
    }

    pub fn retain_loaded_row_selection(&mut self) {
        let loaded: HashSet<_> = self.rows.iter().map(|row| row.sequence_number).collect();
        self.row_selection.retain(|seq| loaded.contains(seq));
    }

    pub fn clear_lock(&mut self, token: &str) {
        self.checked_locks.remove(token);
        if let Some(row) = self
            .rows
            .iter_mut()
            .find(|row| row.lock_token.as_deref() == Some(token))
        {
            row.lock_token = None;
            row.locked_until = None;
            self.invalidate_row_cache();
        }
    }

    #[cfg_attr(
        target_arch = "wasm32",
        allow(
            clippy::unused_self,
            reason = "shared UI; the demo settles synchronously"
        )
    )]
    pub(crate) fn lock_operation_pending(&self) -> bool {
        #[cfg(not(target_arch = "wasm32"))]
        return self.pending_locks.is_some();
        #[cfg(target_arch = "wasm32")]
        false
    }

    pub(crate) fn lock_selection(&self, now: time::OffsetDateTime) -> Vec<HeldDelivery> {
        let identity = |row: &SiftMessage, token: &str| HeldDelivery {
            sequence_number: row.sequence_number,
            lock_token: token.to_owned(),
        };
        if self.checked_locks.is_empty() {
            return self
                .selected_message()
                .and_then(|row| replay_lock(row, now).map(|token| identity(row, token)))
                .into_iter()
                .collect();
        }
        self.rows
            .iter()
            .filter_map(|row| {
                let token = row.lock_token.as_deref()?;
                self.checked_locks
                    .contains(token)
                    .then(|| identity(row, token))
            })
            .collect()
    }

    /// Apply a whole receipt in one pass without losing the inspected row
    /// when earlier rows are removed. An unconfirmed outcome leaves a copy
    /// of the row available for inspection without a usable lock.
    pub fn apply_lock_report(&mut self, report: LockReport, origin: LockReceiptOrigin) -> bool {
        let entries: HashMap<_, _> = report
            .entries
            .iter()
            .map(|entry| {
                (
                    (
                        entry.delivery.lock_token.as_str(),
                        entry.delivery.sequence_number,
                    ),
                    &entry.outcome,
                )
            })
            .collect();
        let mut deferred: HashSet<_> = self.deferred_seqs.iter().copied().collect();
        let settlement = match &report.action {
            LockAction::Settle(disposition) => Some(disposition),
            LockAction::Renew => None,
        };
        let receiver_lost = report
            .entries
            .iter()
            .any(|entry| matches!(entry.outcome, LockOutcome::ReceiverLost(_)));
        let refresh_counts = settlement.is_some()
            && report.entries.iter().any(|entry| {
                matches!(
                    entry.outcome,
                    LockOutcome::Settled
                        | LockOutcome::Submitted
                        | LockOutcome::Uncertain(_)
                        | LockOutcome::ReceiverLost(_)
                )
            });
        let mut old_index = 0;
        let mut new_index = 0;
        let mut inspected = None;
        self.rows.retain_mut(|row| {
            let mut keep = true;
            if let Some(token) = row.lock_token.as_deref()
                && let Some(outcome) = entries.get(&(token, row.sequence_number))
            {
                if !matches!(
                    outcome,
                    LockOutcome::Renewed(_) | LockOutcome::NotAttempted(_)
                ) {
                    self.checked_locks.remove(token);
                }
                match outcome {
                    LockOutcome::Renewed(until) | LockOutcome::Expired(until) => {
                        row.locked_until = Some(*until);
                    }
                    LockOutcome::Settled | LockOutcome::Submitted => {
                        if settlement == Some(&Disposition::Defer)
                            && deferred.insert(row.sequence_number)
                        {
                            self.deferred_seqs.push(row.sequence_number);
                        }
                        keep = **outcome == LockOutcome::Submitted
                            || settlement == Some(&Disposition::Abandon);
                        row.lock_token = None;
                        row.locked_until = None;
                    }
                    LockOutcome::Uncertain(_)
                    | LockOutcome::ReceiverLost(_)
                    | LockOutcome::Unavailable(_) => {
                        row.lock_token = None;
                        row.locked_until = None;
                    }
                    LockOutcome::NotAttempted(_) => {}
                }
            }
            if keep {
                if self.selected == Some(old_index) {
                    inspected = Some(new_index);
                }
                new_index += 1;
            } else {
                self.row_selection.remove(&row.sequence_number);
            }
            old_index += 1;
            keep
        });
        self.selected = inspected;
        if receiver_lost {
            self.invalidate_locks();
        } else {
            self.invalidate_row_cache();
        }
        self.lock_report = Some(crate::ui::lock_report::LockReceipt::new(report, origin));
        refresh_counts
    }

    pub(crate) fn invalidate_locks(&mut self) {
        for row in &mut self.rows {
            row.lock_token = None;
            row.locked_until = None;
        }
        self.checked_locks.clear();
        self.invalidate_row_cache();
    }

    pub fn apply_replay_report(&mut self, report: &ReplayReport) {
        self.replay_pending = false;
        for entry in &report.entries {
            let token = &entry.selection.lock_token;
            self.checked_locks.remove(token);
            match entry.outcome {
                ReplayOutcome::Completed { .. } => self.remove_by_lock_token(token),
                ReplayOutcome::Failed { .. }
                | ReplayOutcome::Rejected { .. }
                | ReplayOutcome::Copied { .. }
                | ReplayOutcome::PublishUncertain {
                    original_lock_retained: true,
                    ..
                } => {}
                ReplayOutcome::Published { .. }
                | ReplayOutcome::Ambiguous { .. }
                | ReplayOutcome::PublishedNotCompleted { .. }
                | ReplayOutcome::PublishUncertain {
                    original_lock_retained: false,
                    ..
                } => {
                    self.clear_lock(token);
                }
            }
        }
        if report.entries.iter().any(|entry| {
            matches!(
                entry.outcome,
                ReplayOutcome::PublishedNotCompleted {
                    source_receiver_lost: true,
                    ..
                }
            )
        }) {
            self.invalidate_locks();
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn remember_deferred(&mut self, seq: i64) {
        if !self.deferred_seqs.contains(&seq) {
            self.deferred_seqs.push(seq);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn merge_deferred_messages(&mut self, messages: Vec<SiftMessage>) {
        let selected_lock = self
            .selected_message()
            .and_then(|row| row.lock_token.clone());
        let now = time::OffsetDateTime::now_utc();
        let mut seen = HashSet::new();
        // A fresh delivery wins by sequence; keep only live deferred locks
        // from the previous result, never ordinary receive or peek rows.
        self.rows = messages
            .into_iter()
            .chain(self.rows.drain(..).filter(|row| {
                row.state == sift_core::message::MessageState::Deferred
                    && row.lock_token.is_some()
                    && row.locked_until.is_none_or(|until| until > now)
            }))
            .filter(|row| seen.insert(row.sequence_number))
            .collect();
        self.selected = selected_lock.and_then(|lock| {
            self.rows
                .iter()
                .position(|row| row.lock_token.as_deref() == Some(lock.as_str()))
        });
        self.checked_locks.clear();
        self.invalidate_row_cache();
        self.clear_row_selection();
    }
}

#[derive(Debug, Clone)]
pub struct ReplayPreview {
    pub selected: Vec<ReplaySelection>,
    pub reasons: BTreeMap<Option<String>, usize>,
}

impl ReplayPreview {
    pub(crate) fn from_view(view: &MessagesView, now: time::OffsetDateTime) -> Self {
        let mut selected = Vec::new();
        let mut reasons = BTreeMap::new();
        for row in &view.rows {
            if let Some(lock_token) = replay_lock(row, now)
                && view.checked_locks.contains(lock_token)
            {
                selected.push(ReplaySelection {
                    sequence_number: row.sequence_number,
                    lock_token: lock_token.to_owned(),
                });
                *reasons
                    .entry(replay_reason(row).map(str::to_owned))
                    .or_default() += 1;
            }
        }
        Self { selected, reasons }
    }
}

pub(crate) fn replay_lock(row: &SiftMessage, now: time::OffsetDateTime) -> Option<&str> {
    row.lock_token
        .as_deref()
        .filter(|_| row.locked_until.is_none_or(|until| until > now))
}

pub(crate) fn replay_reason(row: &SiftMessage) -> Option<&str> {
    row.dead_letter_reason
        .as_deref()
        .filter(|reason| !reason.trim().is_empty())
}

/// Everything an open entity tab owns.
#[derive(Debug)]
pub struct EntityTabState {
    pub info: Loadable<EntityInfo>,
    pub pending_info: Option<RequestId>,
    pub freshness: crate::ui::freshness::EntityFreshness,
    pub page: EntityPage,
    pub main: MessagesView,
    pub dead_letter: MessagesView,
    pub transfer_dead_letter: MessagesView,
    pub sessions: SessionsView,
}

impl EntityTabState {
    #[must_use]
    pub fn new(fetch_count: u32) -> Self {
        Self {
            info: Loadable::NotLoaded,
            pending_info: None,
            freshness: crate::ui::freshness::EntityFreshness::default(),
            page: EntityPage::default(),
            main: MessagesView::new(fetch_count),
            dead_letter: MessagesView::new(fetch_count),
            transfer_dead_letter: MessagesView::new(fetch_count),
            sessions: SessionsView::new(fetch_count),
        }
    }

    pub fn view_mut(&mut self, sub_queue: MessageSubQueue) -> &mut MessagesView {
        match sub_queue {
            MessageSubQueue::Main => &mut self.main,
            MessageSubQueue::DeadLetter => &mut self.dead_letter,
            MessageSubQueue::TransferDeadLetter => &mut self.transfer_dead_letter,
        }
    }

    pub(crate) fn requires_session(&self) -> bool {
        match &self.info {
            Loadable::Loaded(EntityInfo::Queue(queue)) => queue.properties.requires_session,
            Loadable::Loaded(EntityInfo::Subscription(sub)) => sub.properties.requires_session,
            _ => false,
        }
    }

    pub fn open_session_lookup(&mut self, sequence: i64, scoped_session_required: bool) {
        if (scoped_session_required || self.requires_session()) && sequence >= 0 {
            self.sessions.deferred_sequence_input = sequence.to_string();
            self.page = EntityPage::Sessions;
        }
    }
}

/// What kind of entity a create dialog is building.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateKind {
    Queue,
    Topic,
    Subscription { topic: String },
    Rule { topic: String, subscription: String },
}

/// Intents emitted by UI widgets during draw and executed by the app
/// afterwards, so widgets never mutate app state mid-frame.
#[derive(Debug, Clone)]
pub enum AppAction {
    OpenConnectDialog,
    OpenProfileEditor(Option<NamespaceId>),
    OrderConnections(Vec<NamespaceId>),
    Disconnect(NamespaceId),
    ImportLegacyProfiles,
    LoadQueues(NamespaceId),
    LoadTopics(NamespaceId),
    LoadSubscriptions {
        ns: NamespaceId,
        topic: String,
    },
    LoadRules {
        ns: NamespaceId,
        topic: String,
        subscription: String,
    },
    RefreshTree(NamespaceId),
    OpenEntity(ScopedEntity),
    /// Open or focus an entity directly on a specific sub-page (such as Dead-letter).
    OpenEntityPage {
        scoped: ScopedEntity,
        page: EntityPage,
    },
    ReopenReplayReport(ScopedEntity),
    RefreshEntity(ScopedEntity),
    /// Apply a modified description (e.g. status change) to the service.
    UpdateEntity {
        ns: NamespaceId,
        info: Box<EntityInfo>,
    },
    OpenEditDialog {
        ns: NamespaceId,
        info: Box<EntityInfo>,
    },
    OpenCreateDialog {
        ns: NamespaceId,
        kind: CreateKind,
    },
    RequestDelete(ScopedEntity),
    #[cfg(not(target_arch = "wasm32"))]
    EditTriageView {
        ns: NamespaceId,
        source: MessageSource,
        edit: TriageViewEdit,
    },
    #[cfg(not(target_arch = "wasm32"))]
    RetryPeek {
        ns: NamespaceId,
        source: MessageSource,
    },
    PeekMessages {
        ns: NamespaceId,
        source: MessageSource,
        from_seq: Option<i64>,
        count: u32,
    },
    PeekFromSequence {
        ns: NamespaceId,
        source: MessageSource,
        sequence: i64,
        count: u32,
    },
    ReceiveMessages {
        ns: NamespaceId,
        source: MessageSource,
        mode: ReceiveMode,
        count: u32,
    },
    ActOnLocks {
        ns: NamespaceId,
        source: MessageSource,
        action: LockAction,
        selected: Vec<HeldDelivery>,
    },
    OpenSendDialog {
        ns: NamespaceId,
        target: EntityPath,
        prefill: Option<Box<OutboundMessage>>,
    },
    /// Detach an entity from the dock into its own OS window.
    PopOutEntity(ScopedEntity),
    /// Return a popped-out entity to the dock.
    DockEntity(ScopedEntity),
    /// Ask for confirmation before draining a source.
    RequestPurge {
        ns: NamespaceId,
        source: MessageSource,
    },
    /// Move every dead-letter message back onto its parent entity.
    ResubmitAll {
        ns: NamespaceId,
        source: MessageSource,
        target: EntityPath,
    },
    ReplaySelected {
        ns: NamespaceId,
        source: MessageSource,
        preview: ReplayPreview,
    },
    OpenRoutedReplay {
        ns: NamespaceId,
        source: MessageSource,
        /// None means Move every available DLQ message.
        preview: Option<ReplayPreview>,
    },
    CancelReplay {
        ns: NamespaceId,
        source: MessageSource,
    },
    CancelOp(OpId),
    OpenDashboard,
    RefreshDashboard,
    #[cfg(not(target_arch = "wasm32"))]
    InvestigateDeadLetters,
    SetDashboardAutoRefresh(AutoRefresh),
    /// Cancel a scheduled message by sequence number.
    CancelScheduled {
        ns: NamespaceId,
        target: EntityPath,
        sequence_number: i64,
    },
    /// Retrieve deferred messages (by tracked sequence numbers) into a view.
    ReceiveDeferred {
        ns: NamespaceId,
        source: MessageSource,
        sequence_numbers: Vec<i64>,
    },
    RetrieveDeferredSequence {
        ns: NamespaceId,
        source: MessageSource,
        sequence: i64,
    },
    /// Carry a sequence from Messages to Sessions without accepting a lease.
    OpenSessionLookup {
        scoped: ScopedEntity,
        sequence: i64,
    },
    ExportNamespace(NamespaceId),
    ImportNamespace {
        ns: NamespaceId,
        overwrite: bool,
    },
    /// Accept and retain a session receiver.
    BrowseSession {
        ns: NamespaceId,
        source: MessageSource,
        session_id: Option<String>,
        count: u32,
    },
    ReceiveSession {
        ns: NamespaceId,
        source: MessageSource,
        lease_id: Uuid,
        count: u32,
        sequence_numbers: Vec<i64>,
    },
    RenewSession {
        ns: NamespaceId,
        source: MessageSource,
        lease_id: Uuid,
        lock_token: Option<String>,
    },
    ReadSessionState(SessionStateTarget),
    ChangeSessionState {
        target: SessionStateTarget,
        change: SessionStateChange,
    },
    SettleSessionMessage {
        ns: NamespaceId,
        source: MessageSource,
        lease_id: Uuid,
        lock_token: String,
        disposition: Disposition,
    },
    ReleaseSession {
        ns: NamespaceId,
        source: MessageSource,
    },
    /// Save the selected message's exact body bytes to a local file.
    SaveMessageBody(Box<SiftMessage>),
    /// Save the selected message as a reusable `.sift-message.json` template.
    SaveMessageTemplate(Box<SiftMessage>),
    #[cfg(not(target_arch = "wasm32"))]
    ArchiveMessages {
        ns: NamespaceId,
        source: MessageSource,
    },
    ExportMessageRows {
        format: sift_core::message_batch::ExportFormat,
        rows: Result<sift_core::message_batch::ExportRows, String>,
    },
}

/// A running long-operation, tracked for the operations strip.
#[derive(Debug, Clone)]
pub struct RunningOp {
    pub op: OpId,
    pub ns: NamespaceId,
    pub kind: OpKind,
    pub done: u64,
    pub target: String,
}

/// Dashboard auto-refresh cadence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AutoRefresh {
    #[default]
    Off,
    Secs30,
    Secs60,
    Min5,
}

impl AutoRefresh {
    pub const ALL: [Self; 4] = [Self::Off, Self::Secs30, Self::Secs60, Self::Min5];

    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Secs30 => "30s",
            Self::Secs60 => "60s",
            Self::Min5 => "5min",
        }
    }

    #[must_use]
    pub fn interval(self) -> Option<std::time::Duration> {
        let secs = match self {
            Self::Off => return None,
            Self::Secs30 => 30,
            Self::Secs60 => 60,
            Self::Min5 => 300,
        };
        Some(std::time::Duration::from_secs(secs))
    }
}

/// Sortable columns on the dashboard overview table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashboardSortColumn {
    #[default]
    Kind,
    Name,
    Active,
    DeadLetter,
    Scheduled,
    Total,
    SizeQuota,
}

impl DashboardSortColumn {
    /// Natural first-click sort direction (counts/size bubble hot items up).
    #[must_use]
    pub const fn default_direction(self) -> SortDirection {
        match self {
            Self::Kind | Self::Name => SortDirection::Ascending,
            Self::Active | Self::DeadLetter | Self::Scheduled | Self::Total | Self::SizeQuota => {
                SortDirection::Descending
            }
        }
    }
}

/// Environment filter chip on the dashboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DashboardEnvFilter {
    #[default]
    All,
    Prod,
    Staging,
    Dev,
}

impl DashboardEnvFilter {
    pub const ALL: [Self; 4] = [Self::All, Self::Prod, Self::Staging, Self::Dev];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Prod => "Prod",
            Self::Staging => "Staging",
            Self::Dev => "Dev",
        }
    }

    #[must_use]
    pub const fn matches(self, environment: Option<ProfileEnvironment>) -> bool {
        match self {
            Self::All => true,
            Self::Prod => matches!(environment, Some(ProfileEnvironment::Prod)),
            Self::Staging => matches!(environment, Some(ProfileEnvironment::Staging)),
            Self::Dev => matches!(environment, Some(ProfileEnvironment::Dev)),
        }
    }
}

/// Dashboard tab state (auto-refresh, sorting, and filtering).
#[derive(Debug, Default)]
pub struct DashboardState {
    pub(crate) count_samples: HashMap<NamespaceId, crate::dashboard_counts::NamespaceSamples>,
    pub auto_refresh: AutoRefresh,
    pub next_refresh: Option<std::time::Instant>,
    /// Namespaces whose subscriptions should be fanned out once their topic
    /// list arrives (set by a dashboard refresh).
    pub wants_subscriptions: HashSet<Uuid>,
    pub sort_column: DashboardSortColumn,
    pub sort_direction: SortDirection,
    pub filter_query: String,
    pub env_filter: DashboardEnvFilter,
    pub dlq_only: bool,
}

impl DashboardState {
    /// Toggle sort when clicking the active header, or switch to a column's
    /// natural initial direction when clicking a different column.
    pub fn toggle_sort(&mut self, column: DashboardSortColumn) {
        if self.sort_column == column {
            self.sort_direction = self.sort_direction.toggled();
        } else {
            self.sort_column = column;
            self.sort_direction = column.default_direction();
        }
    }

    #[must_use]
    pub fn has_active_filters(&self) -> bool {
        !self.filter_query.trim().is_empty()
            || self.env_filter != DashboardEnvFilter::All
            || self.dlq_only
    }

    pub fn clear_filters(&mut self) {
        self.filter_query.clear();
        self.env_filter = DashboardEnvFilter::All;
        self.dlq_only = false;
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;
    use sift_backend::{BackendError, SessionSnapshot};
    use sift_core::body::decode;
    use sift_core::message::MessageState;

    fn snapshot() -> SessionSnapshot {
        let until = time::OffsetDateTime::now_utc() + time::Duration::minutes(1);
        SessionSnapshot {
            lease_id: Uuid::new_v4(),
            session_id: "orders".into(),
            locked_until: until,
            state: SessionState::Missing,
            messages: vec![SiftMessage {
                sequence_number: 42,
                message_id: None,
                subject: None,
                content_type: None,
                correlation_id: None,
                session_id: Some("orders".into()),
                partition_key: None,
                reply_to_session_id: None,
                reply_to: None,
                to: None,
                enqueued_time: None,
                expires_at: None,
                scheduled_enqueue_time: None,
                enqueued_sequence_number: None,
                time_to_live: None,
                delivery_count: None,
                state: MessageState::Active,
                lock_token: Some("delivery".into()),
                locked_until: Some(until),
                dead_letter_reason: None,
                dead_letter_error_description: None,
                dead_letter_source: None,
                broker_ids: None,
                application_properties: Vec::new(),
                body: decode(b"payload".to_vec()),
            }],
        }
    }

    #[test]
    fn session_recovery_stays_on_the_original_endpoint() {
        let mut view = SessionsView::new(10);
        view.bind_state_endpoint(Some("sb://east/"));
        view.snapshot = Some(snapshot());
        view.session_id_input = "order-1042".into();
        view.deferred_sequence_input = "9007199254740993".into();
        view.release();
        view.bind_state_endpoint(Some("sb://east/"));
        assert_eq!(
            view.recovery.as_ref().unwrap().sequence,
            Some(9_007_199_254_740_993)
        );
        view.bind_state_endpoint(Some("sb://west/"));
        assert!(view.recovery.is_none());
        assert!(view.session_id_input.is_empty() && view.deferred_sequence_input.is_empty());
    }

    #[test]
    fn late_accept_after_view_close_releases_its_receiver() {
        let mut view = SessionsView::new(10);
        view.begin(RequestId(1), None);
        assert_eq!(view.release(), None);
        let late = snapshot();
        let lease_id = late.lease_id;
        assert_eq!(view.finish(RequestId(1), Ok(late)), Some(lease_id));
        assert!(view.snapshot.is_none());
        assert!(!view.loading);
    }

    #[test]
    fn stale_snapshot_does_not_release_current_receiver() {
        let mut view = SessionsView::new(10);
        let current = snapshot();
        view.snapshot = Some(current.clone());
        view.begin(RequestId(2), None);
        assert_eq!(view.finish(RequestId(1), Ok(current.clone())), None);
        assert_eq!(view.pending_request, Some(RequestId(2)));
        let old = snapshot();
        let old_id = old.lease_id;
        assert_eq!(view.finish(RequestId(1), Ok(old)), Some(old_id));
        assert_eq!(
            view.snapshot.as_ref().expect("current retained").lease_id,
            current.lease_id
        );
    }

    #[test]
    fn defer_tracks_sequence_and_removes_settled_delivery() {
        let mut view = SessionsView::new(10);
        let current = snapshot();
        let lease_id = current.lease_id;
        view.snapshot = Some(current);
        assert!(view.begin_settlement(
            RequestId(1),
            lease_id,
            "delivery",
            &Disposition::Defer,
            time::OffsetDateTime::now_utc()
        ));
        assert!(view.finish_settlement(
            RequestId(1),
            lease_id,
            "delivery",
            &Disposition::Defer,
            Ok(SessionSettlement::Submitted)
        ));
        assert_eq!(view.deferred, vec![42]);
        assert!(
            view.snapshot
                .as_ref()
                .expect("receiver retained")
                .messages
                .is_empty()
        );
        assert!(!view.finish_settlement(
            RequestId(1),
            lease_id,
            "delivery",
            &Disposition::Defer,
            Ok(SessionSettlement::Submitted)
        ));
        assert_eq!(view.deferred, vec![42]);
    }

    #[test]
    fn unconfirmed_settlement_clears_delivery_and_receiver_loss_ends_the_lease() {
        let mut view = SessionsView::new(10);
        let current = snapshot();
        let lease_id = current.lease_id;
        view.snapshot = Some(current);
        assert!(view.begin_settlement(
            RequestId(1),
            lease_id,
            "delivery",
            &Disposition::Complete,
            time::OffsetDateTime::now_utc()
        ));
        assert!(!view.finish_settlement(
            RequestId(1),
            lease_id,
            "delivery",
            &Disposition::Complete,
            Err(BackendError::new("temporary network failure"))
        ));
        assert!(
            view.snapshot.as_ref().expect("session retained").messages[0]
                .lock_token
                .is_none()
        );
        assert_eq!(
            view.settlement_receipt.as_ref().expect("receipt").effect,
            SessionEffect::Unknown
        );
        view.begin(RequestId(2), None);
        view.finish(
            RequestId(2),
            Err(BackendError::new("com.microsoft:session-lock-lost")),
        );
        assert!(view.snapshot.is_none());
        assert_eq!(view.recovery.as_ref().expect("recovery").sequence, Some(42));
        assert!(
            view.error
                .as_deref()
                .expect("visible failure")
                .contains("session-lock-lost")
        );
    }
}
