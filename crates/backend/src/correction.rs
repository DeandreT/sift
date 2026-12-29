//! Ephemeral, exact-lock body replacements. Never part of a bulk patch file.
use std::fmt;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sift_core::message::{PropertyValue, SiftMessage, is_dead_letter_property};

use crate::{ReplayPatch, ReplayScope, ReplaySelection};

pub const BODY_LIMIT: usize = 64 * 1024;
const STALE: &str = "The selected deliveries changed. Review the original locks and bodies again.";

#[derive(Clone, PartialEq, Eq)]
pub struct ReviewedBody {
    selection: ReplaySelection,
    original: Vec<u8>,
    replacement: Option<String>,
}

impl fmt::Debug for ReviewedBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReviewedBody")
            .field("sequence", &self.selection.sequence_number)
            .finish_non_exhaustive()
    }
}

pub fn correlation_id(row: &SiftMessage) -> Option<PropertyValue> {
    row.broker_ids
        .as_ref()
        .and_then(|ids| ids.correlation.clone())
        .or_else(|| row.correlation_id.clone().map(PropertyValue::String))
}

pub fn require_data(row: &SiftMessage) -> Result<(), &'static str> {
    if row.body.format == sift_core::body::BodyFormat::AmqpValue
        || row
            .broker_ids
            .as_ref()
            .is_some_and(|ids| ids.data_sections == 0)
    {
        return Err("Correction requires one AMQP Data section; this message has none.");
    }
    if row
        .broker_ids
        .as_ref()
        .is_some_and(|ids| ids.data_sections > 1)
    {
        return Err("Multipart AMQP Data bodies cannot be replayed. Uncheck this message.");
    }
    Ok(())
}

pub fn editable(row: &SiftMessage) -> Option<&str> {
    if row.body.gzipped || require_data(row).is_err() || row.body.bytes.len() > BODY_LIMIT {
        return None;
    }
    std::str::from_utf8(&row.body.bytes).ok()
}

fn representation(bytes: &[u8]) -> Value {
    if let Ok(text) = std::str::from_utf8(bytes) {
        json!({"utf8": text, "bytes": bytes.len()})
    } else {
        json!({"base64": STANDARD.encode(bytes), "bytes": bytes.len()})
    }
}

impl ReplayPatch {
    /// Include *every* selected delivery, even one without a replacement.
    pub fn review_body(
        &mut self,
        selection: &ReplaySelection,
        row: &SiftMessage,
        replacement: Option<&str>,
    ) -> Result<Value, &'static str> {
        if row.sequence_number != selection.sequence_number
            || row.lock_token.as_ref() != Some(&selection.lock_token)
            || self.bodies.iter().any(|body| body.selection == *selection)
        {
            return Err(STALE);
        }
        require_data(row)?;
        if self.bodies.len() >= 16 || row.body.bytes.len() > BODY_LIMIT {
            return Err("Review up to 16 deliveries of at most 64 KiB each for body correction.");
        }
        if replacement.is_some_and(|text| text.len() > BODY_LIMIT || editable(row).is_none()) {
            return Err("Edit only original UTF-8 text, up to 64 KiB. Encoded bytes are kept.");
        }
        let bytes = &row.body.bytes;
        let after = replacement.map_or(bytes.as_slice(), str::as_bytes);
        let mut properties = row.application_properties.clone();
        properties.retain(|(key, _)| {
            !is_dead_letter_property(key)
                && !self.application_properties.iter().any(|(k, _)| k == key)
        });
        properties.extend(self.application_properties.iter().cloned());
        self.bodies.push(ReviewedBody {
            selection: selection.clone(),
            original: bytes.clone(),
            replacement: replacement.map(str::to_owned),
        });
        let ttl = row.time_to_live.map(|ttl| ttl.as_millis());
        let message = row
            .broker_ids
            .as_ref()
            .and_then(|ids| ids.message.clone())
            .or_else(|| row.message_id.clone().map(PropertyValue::String));
        let original = correlation_id(row);
        let outgoing = self.correlation_id.clone().map(PropertyValue::String);
        Ok(json!({
            "sequence_number": selection.sequence_number.to_string(),
            "body_changed": after != bytes.as_slice(),
            "before": {
                "body": representation(bytes), "message_id": message,
                "subject": row.subject, "content_type": row.content_type,
                "correlation_id": original, "ttl_ms": ttl,
                "application_properties": row.application_properties,
            },
            "after": {
                "body": representation(after), "message_id": {"type":"string", "generated":"new UUID on send"},
                "subject": self.subject.as_ref().or(row.subject.as_ref()),
                "content_type": self.content_type.as_ref().or(row.content_type.as_ref()),
                "correlation_id": outgoing.as_ref().or(original.as_ref()),
                "ttl_ms": self.ttl_ms.map(u128::from).or(ttl),
                "application_properties": properties,
            },
            "preserved": {
                "session_id": row.session_id, "partition_key": row.partition_key,
                "to": row.to, "reply_to": row.reply_to, "reply_to_session_id": row.reply_to_session_id,
            },
        }))
    }

    pub fn validate_scope(&self, scope: &ReplayScope) -> Result<(), &'static str> {
        if !self.bodies.is_empty()
            && !matches!(scope, ReplayScope::Selected(rows) if self.bodies.iter().map(|b| &b.selection).eq(rows))
        {
            return Err(STALE);
        }
        Ok(())
    }

    pub fn replacement(
        &self,
        selection: &ReplaySelection,
        original: &[u8],
    ) -> Result<Option<&str>, &'static str> {
        if self.bodies.is_empty() {
            return Ok(None);
        }
        self.bodies
            .iter()
            .find(|body| body.selection == *selection && body.original == original)
            .map(|body| body.replacement.as_deref())
            .ok_or(STALE)
    }
}
