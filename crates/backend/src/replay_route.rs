//! Shared contract for explicit dead-letter recovery.

use sift_core::message::{OutboundMessage, PropertyValue, is_dead_letter_property};

use crate::bridge::{EntityPath, NamespaceId, ReplaySelection, RequestId};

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
}

#[derive(Debug, Clone)]
pub struct ReplayPlan {
    pub source_connection: RouteConnection,
    pub target: ReplayTarget,
    pub scope: ReplayScope,
    pub mode: ReplayMode,
    pub patch: ReplayPatch,
}

/// Explicit replacements on the outgoing message. Absent fields and unlisted
/// application properties keep their original wire representation.
#[derive(Debug, Clone, Default)]
pub struct ReplayPatch {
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
