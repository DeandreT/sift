//! The message view-model shared between the backend (which builds it from
//! AMQP messages) and the UI (which renders it). Plain data, no AMQP types.

use std::time::Duration;

use time::OffsetDateTime;

use crate::body::DecodedBody;

mod property;
pub use property::{PropertyKind, PropertyValue};

/// Message state as reported by peek (`Active`, `Deferred`, `Scheduled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MessageState {
    #[default]
    Active,
    Deferred,
    Scheduled,
}

impl MessageState {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Deferred => "deferred",
            Self::Scheduled => "scheduled",
        }
    }
}

/// Original AMQP identifiers and layout, independent of display projections.
#[derive(Debug, Clone, Default)]
pub struct BrokerIds {
    pub message: Option<PropertyValue>,
    pub correlation: Option<PropertyValue>,
    /// Zero for absent or non-Data bodies. Flattened bytes alone cannot identify multipart Data.
    pub data_sections: usize,
}

/// A peeked or received message, decoded for display.
#[derive(Debug, Clone)]
pub struct SiftMessage {
    pub sequence_number: i64,
    pub message_id: Option<String>,
    pub subject: Option<String>,
    pub content_type: Option<String>,
    pub correlation_id: Option<String>,
    pub session_id: Option<String>,
    pub partition_key: Option<String>,
    pub reply_to_session_id: Option<String>,
    pub reply_to: Option<String>,
    pub to: Option<String>,
    pub enqueued_time: Option<OffsetDateTime>,
    pub expires_at: Option<OffsetDateTime>,
    pub scheduled_enqueue_time: Option<OffsetDateTime>,
    pub enqueued_sequence_number: Option<i64>,
    pub time_to_live: Option<Duration>,
    pub delivery_count: Option<u32>,
    pub state: MessageState,
    /// Present only for messages received in peek-lock mode; keys the
    /// backend's lock registry for settle operations.
    pub lock_token: Option<String>,
    pub locked_until: Option<OffsetDateTime>,
    pub dead_letter_reason: Option<String>,
    pub dead_letter_error_description: Option<String>,
    pub dead_letter_source: Option<String>,
    pub broker_ids: Option<Box<BrokerIds>>,
    pub application_properties: Vec<(String, PropertyValue)>,
    pub body: DecodedBody,
}

impl SiftMessage {
    /// Prefill an outbound message from this one (resend/resubmit): keeps the
    /// body and user-settable properties, drops broker-assigned properties —
    /// including dead-letter metadata, so a resubmitted message is a clean
    /// copy rather than one that still reads as dead-lettered.
    #[must_use]
    pub fn to_outbound(&self) -> OutboundMessage {
        // Display text may be pretty-printed or decompressed. Resends use
        // the original payload, while uncompressed UTF-8 remains editable.
        let original_text = (!self.body.gzipped && self.body.text.is_some())
            .then(|| std::str::from_utf8(&self.body.bytes).ok())
            .flatten();
        let body = original_text
            .filter(|_| !self.body.bytes.is_empty())
            .map_or_else(|| self.body.text.clone().unwrap_or_default(), str::to_owned);
        let raw_bytes = (!self.body.bytes.is_empty()
            && (self.body.gzipped || self.body.text.is_none() || original_text.is_none()))
        .then(|| self.body.bytes.clone());
        self.outbound_fields(body, raw_bytes)
    }

    pub(crate) fn outbound_fields(
        &self,
        body: String,
        raw_bytes: Option<Vec<u8>>,
    ) -> OutboundMessage {
        OutboundMessage {
            body,
            raw_bytes,
            message_id: None, // a resent message gets a fresh id
            subject: self.subject.clone(),
            content_type: self.content_type.clone(),
            correlation_id: self.correlation_id.clone(),
            session_id: self.session_id.clone(),
            partition_key: self.partition_key.clone(),
            reply_to_session_id: self.reply_to_session_id.clone(),
            to: self.to.clone(),
            reply_to: self.reply_to.clone(),
            scheduled_enqueue_time: self.scheduled_enqueue_time,
            time_to_live: self.time_to_live,
            application_properties: self
                .application_properties
                .iter()
                .filter(|(k, _)| !is_dead_letter_property(k))
                .cloned()
                .collect(),
        }
    }
}

/// Dead-letter metadata the broker stores as application properties; these
/// must not be carried onto a resubmitted message.
#[must_use]
pub fn is_dead_letter_property(key: &str) -> bool {
    matches!(
        key,
        "DeadLetterReason" | "DeadLetterErrorDescription" | "DeadLetterSource"
    )
}

/// A message to send, composed in the UI.
#[derive(Debug, Clone, Default)]
pub struct OutboundMessage {
    /// Text body; used unless `raw_bytes` is set.
    pub body: String,
    /// Original bytes for resending non-text bodies verbatim.
    pub raw_bytes: Option<Vec<u8>>,
    pub message_id: Option<String>,
    pub subject: Option<String>,
    pub content_type: Option<String>,
    pub correlation_id: Option<String>,
    pub session_id: Option<String>,
    pub partition_key: Option<String>,
    pub reply_to_session_id: Option<String>,
    pub to: Option<String>,
    pub reply_to: Option<String>,
    pub scheduled_enqueue_time: Option<OffsetDateTime>,
    pub time_to_live: Option<Duration>,
    pub application_properties: Vec<(String, PropertyValue)>,
}

impl OutboundMessage {
    /// The bytes that will actually be sent.
    #[must_use]
    pub fn payload(&self) -> Vec<u8> {
        self.raw_bytes
            .clone()
            .unwrap_or_else(|| self.body.clone().into_bytes())
    }

    /// Reject values that cannot be sent without changing their meaning.
    pub fn validate_properties_for_send(&self) -> Result<(), String> {
        for (name, value) in [
            ("Partition key", &self.partition_key),
            ("Reply-to session id", &self.reply_to_session_id),
        ] {
            if value.as_ref().is_some_and(|text| text.len() > 128) {
                return Err(format!("{name} must be at most 128 bytes."));
            }
        }
        if let (Some(partition), Some(session)) = (&self.partition_key, &self.session_id)
            && partition != session
        {
            return Err("Partition key must match the session id when both are set.".into());
        }
        if self.scheduled_enqueue_time.is_some_and(|time| {
            time.checked_to_offset(time::UtcOffset::UTC)
                .is_none_or(|utc| {
                    utc <= time::macros::datetime!(0001-01-01 00:00:00 UTC)
                        || utc.year() > 9999
                        || !utc.nanosecond().is_multiple_of(1_000_000)
                })
        }) {
            return Err(
                "Scheduled enqueue time must be a valid UTC date with millisecond precision."
                    .into(),
            );
        }
        let mut names = std::collections::HashSet::new();
        for (key, value) in &self.application_properties {
            if !names.insert(key) {
                return Err(format!("Duplicate custom property {key:?}."));
            }
            match value {
                PropertyValue::Described(_) => {
                    return Err(format!(
                        "Custom property {key:?} is a described AMQP value and cannot be composed. Remove it or use lossless replay."
                    ));
                }
                PropertyValue::Symbol(text) if !text.is_ascii() => {
                    return Err(format!("Custom property {key:?} must be an ASCII symbol."));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body::decode;

    #[test]
    fn to_outbound_strips_system_properties_and_keeps_body() {
        let msg = SiftMessage {
            sequence_number: 42,
            message_id: Some("original-id".into()),
            subject: Some("subject".into()),
            content_type: Some("application/json".into()),
            correlation_id: None,
            session_id: None,
            partition_key: None,
            reply_to_session_id: None,
            reply_to: None,
            to: None,
            enqueued_time: None,
            expires_at: None,
            scheduled_enqueue_time: None,
            enqueued_sequence_number: None,
            time_to_live: None,
            delivery_count: Some(3),
            state: MessageState::Active,
            lock_token: Some("token".into()),
            locked_until: None,
            dead_letter_reason: Some("TTLExpired".into()),
            dead_letter_error_description: None,
            dead_letter_source: None,
            broker_ids: None,
            application_properties: vec![("k".into(), "v".into())],
            body: decode(br#"{"a":1}"#.to_vec()),
        };
        let out = msg.to_outbound();
        assert!(out.message_id.is_none());
        assert_eq!(out.subject.as_deref(), Some("subject"));
        assert_eq!(out.application_properties.len(), 1);
        assert!(out.raw_bytes.is_none());
        assert_eq!(out.payload(), br#"{"a":1}"#);
    }

    #[test]
    fn binary_bodies_resend_raw_bytes() {
        let bytes = vec![0x00, 0xff, 0x01, 0x02, 0x03, 0x04];
        let msg = SiftMessage {
            sequence_number: 1,
            message_id: None,
            subject: None,
            content_type: None,
            correlation_id: None,
            session_id: None,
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
            lock_token: None,
            locked_until: None,
            dead_letter_reason: None,
            dead_letter_error_description: None,
            dead_letter_source: None,
            broker_ids: None,
            application_properties: Vec::new(),
            body: decode(bytes.clone()),
        };
        let out = msg.to_outbound();
        assert_eq!(out.raw_bytes.as_deref(), Some(bytes.as_slice()));
        assert_eq!(out.payload(), bytes);
    }

    fn message(bytes: Vec<u8>) -> SiftMessage {
        SiftMessage {
            sequence_number: 1,
            message_id: None,
            subject: None,
            content_type: None,
            correlation_id: None,
            session_id: None,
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
            lock_token: None,
            locked_until: None,
            dead_letter_reason: None,
            dead_letter_error_description: None,
            dead_letter_source: None,
            broker_ids: None,
            application_properties: Vec::new(),
            body: decode(bytes),
        }
    }

    #[test]
    fn text_resends_keep_bom_whitespace_and_line_endings() {
        for bytes in [
            b"\xef\xbb\xbf{ \"a\" : 1 }\r\n".to_vec(),
            b"plain text\r\n  unchanged\t".to_vec(),
        ] {
            let outgoing = message(bytes.clone()).to_outbound();
            assert_eq!(outgoing.payload(), bytes);
            assert!(
                outgoing.raw_bytes.is_none(),
                "uncompressed text remains editable"
            );
        }
    }

    #[test]
    fn gzip_resends_keep_compression_and_exact_original_bytes() {
        use std::io::Write as _;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder
            .write_all(br#"{"data":"original gzip payload"}"#)
            .expect("gzip input");
        let bytes = encoder.finish().expect("gzip finished");
        let incoming = message(bytes.clone());
        assert!(incoming.body.gzipped);
        let outgoing = incoming.to_outbound();
        assert_eq!(outgoing.raw_bytes.as_deref(), Some(bytes.as_slice()));
        assert_eq!(outgoing.payload(), bytes);
    }
}
