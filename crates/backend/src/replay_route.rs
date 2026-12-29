//! Shared contract for explicit dead-letter recovery.

use std::sync::{Arc, Mutex, MutexGuard};

use sift_core::message::{OutboundMessage, PropertyValue, is_dead_letter_property};

use crate::bridge::{
    EntityPath, NamespaceId, ReplayEntry, ReplayOutcome, ReplaySelection, RequestId,
};

/// The exact authenticated connection visible when the operator confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteConnection {
    pub ns: NamespaceId,
    pub generation: RequestId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayTarget {
    pub connection: RouteConnection,
    pub entity: EntityPath,
}

impl ReplayTarget {
    #[must_use]
    pub fn valid_entity(entity: &EntityPath) -> bool {
        let (EntityPath::Queue(path) | EntityPath::Topic(path)) = entity else {
            return false;
        };
        // A plain entity path only: never a URI, escaped path, subqueue, or
        // dot segment (which management and AMQP might interpret differently).
        !path.to_ascii_lowercase().contains("/subscriptions/")
            && path.split('/').all(|segment| {
                !matches!(segment, "" | "." | "..")
                    && segment.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')
                    })
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayMode {
    Copy,
    Move,
}

#[derive(Debug, Clone)]
pub enum ReplayScope {
    Selected(Vec<ReplaySelection>),
    /// Bulk recovery drains by settling originals; it is only available for Move.
    All,
    /// Drain up to this many distinct available deliveries.
    BoundedDrain(u32),
    /// Use the ordinary dead-letter source's default destination.
    BoundedResubmit(u32),
}

#[derive(Debug, Clone)]
pub struct ReplayPlan {
    pub source_connection: RouteConnection,
    pub target: ReplayTarget,
    pub scope: ReplayScope,
    pub mode: ReplayMode,
    pub patch: ReplayPatch,
}

/// Shared with the owning invocation so a deadline can stop future replay
/// phases without losing receipts that the backend has already established.
#[derive(Debug, Default, Clone)]
pub struct ReplayProgress(Arc<Mutex<ReplayJournal>>);

#[derive(Debug, Default)]
struct ReplayJournal {
    entries: Vec<ReplayEntry>,
    current: Option<ReplayEntry>,
    stopped: bool,
}

impl ReplayProgress {
    fn lock(&self) -> MutexGuard<'_, ReplayJournal> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn stop_and_snapshot(&self, selected: &[ReplaySelection]) -> Vec<ReplayEntry> {
        let mut journal = self.lock();
        journal.stopped = true;
        let mut entries = journal.snapshot();
        fill_unattempted(
            &mut entries,
            selected,
            "Replay stopped before this delivery.",
        );
        entries
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn enter_phase(&self, selection: &ReplaySelection, outcome: ReplayOutcome) -> bool {
        let mut journal = self.lock();
        if journal.stopped {
            return false;
        }
        journal.current = Some(ReplayEntry {
            selection: selection.clone(),
            outcome,
        });
        true
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn record(&self, selection: &ReplaySelection, outcome: ReplayOutcome) {
        let mut journal = self.lock();
        journal.current = None;
        journal.entries.push(ReplayEntry {
            selection: selection.clone(),
            outcome,
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn snapshot(&self) -> Vec<ReplayEntry> {
        self.lock().snapshot()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn is_stopped(&self) -> bool {
        self.lock().stopped
    }
}

impl ReplayJournal {
    fn snapshot(&self) -> Vec<ReplayEntry> {
        let mut entries = self.entries.clone();
        entries.extend(self.current.clone());
        entries
    }
}

pub(crate) fn fill_unattempted(
    entries: &mut Vec<ReplayEntry>,
    selected: &[ReplaySelection],
    reason: &str,
) {
    entries.extend(
        selected
            .iter()
            .skip(entries.len())
            .map(|selection| ReplayEntry {
                selection: selection.clone(),
                outcome: ReplayOutcome::Failed {
                    reason: reason.to_owned(),
                },
            }),
    );
}

/// Explicit replacements on the outgoing message. Absent fields and unlisted
/// application properties keep their original wire representation.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReplayPatch {
    #[serde(skip)]
    pub bodies: Vec<crate::correction::ReviewedBody>,
    pub subject: Option<String>,
    pub content_type: Option<String>,
    pub correlation_id: Option<String>,
    pub ttl_ms: Option<u32>,
    pub application_properties: Vec<(String, PropertyValue)>,
}

impl ReplayPatch {
    pub fn validate(&self) -> Result<(), String> {
        if self
            .content_type
            .as_ref()
            .is_some_and(|text| !text.is_ascii())
        {
            return Err("Content type must be ASCII.".into());
        }
        if self.ttl_ms == Some(0) {
            return Err("Time to live must be a positive number of milliseconds.".into());
        }
        for (key, _) in &self.application_properties {
            if key.trim().is_empty() || is_dead_letter_property(key) {
                return Err(format!("Cannot override custom property {key:?}."));
            }
        }
        OutboundMessage {
            application_properties: self.application_properties.clone(),
            ..OutboundMessage::default()
        }
        .validate_properties_for_send()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_target_excludes_subqueues_escaped_paths_and_subscriptions() {
        for path in [
            "",
            "retry ",
            "https://elsewhere/retry",
            "retry/$DeadLetterQueue",
            "logs/Subscriptions/one",
            "retry%2Ffake",
            "retry/../other",
            "retry//other",
        ] {
            assert!(
                !ReplayTarget::valid_entity(&EntityPath::Queue(path.into())),
                "{path}"
            );
        }
        assert!(!ReplayTarget::valid_entity(&EntityPath::Subscription {
            topic: "retry".into(),
            name: "one".into(),
        }));
        assert!(ReplayTarget::valid_entity(&EntityPath::Queue(
            "orders/repair".into()
        )));
        assert!(ReplayTarget::valid_entity(&EntityPath::Topic(
            "orders.fixed".into()
        )));
    }
}
