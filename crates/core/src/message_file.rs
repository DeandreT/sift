//! Portable message templates used by the desktop import/export workflow.
//!
//! The wire format is deliberately independent of AMQP implementation types.
//! Binary payloads are base64 encoded so the resulting JSON remains portable.

use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::message::{OutboundMessage, PropertyValue, SiftMessage};

const FORMAT: &str = "sift-message";
const WHOLE_SECOND_VERSION: u32 = 1;
const FRACTIONAL_TTL_VERSION: u32 = 2;
const TYPED_PROPERTIES_VERSION: u32 = 3;

/// A versioned, reusable message definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageFile {
    format: String,
    version: u32,
    body: MessageFileBody,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    correlation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    partition_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply_to_session_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    scheduled_enqueue_time: Option<time::OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reply_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ttl_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ttl: Option<Duration>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    application_properties: Vec<MessageFileProperty>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) captured: Option<crate::message_batch::CaptureContext>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MessageFileBody {
    encoding: BodyEncoding,
    data: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum BodyEncoding {
    Utf8,
    Base64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MessageFileProperty {
    name: String,
    value: FilePropertyValue,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum FilePropertyValue {
    String(String),
    Typed(PropertyValue),
}

#[derive(Debug, Error)]
pub enum MessageFileError {
    #[error("invalid message template JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported message template format '{0}'")]
    Format(String),
    #[error("unsupported message template version {0}")]
    Version(u32),
    #[error("message template contains invalid base64 body data")]
    InvalidBase64,
    #[error("message template has incompatible TTL fields for version {0}")]
    InvalidTtl(u32),
    #[error("typed properties or extended message fields require message template version 3")]
    TypedFieldsRequireVersionThree,
    #[error("the AMQP value/sequence body is an inspection preview and cannot be resent")]
    BodyIsPreview,
}

impl MessageFile {
    /// Build a template from a composed outbound message.
    #[must_use]
    pub fn from_outbound(message: &OutboundMessage) -> Self {
        let body = match &message.raw_bytes {
            Some(bytes) => MessageFileBody {
                encoding: BodyEncoding::Base64,
                data: base64::engine::general_purpose::STANDARD.encode(bytes),
            },
            None => MessageFileBody {
                encoding: BodyEncoding::Utf8,
                data: message.body.clone(),
            },
        };
        Self::with_body(message, body)
    }

    /// Build a template from an inspected message while preserving its exact
    /// data-section bytes whenever they are available.
    #[must_use]
    pub fn from_message(message: &SiftMessage) -> Self {
        let outbound = OutboundMessage {
            message_id: message.message_id.clone(),
            ..message.outbound_fields(String::new(), None)
        };
        let body = if message.body.gzipped {
            binary_body(&message.body.bytes)
        } else if message.body.bytes.is_empty() {
            MessageFileBody {
                encoding: BodyEncoding::Utf8,
                data: message.body.text.clone().unwrap_or_default(),
            }
        } else if let Ok(text) = std::str::from_utf8(&message.body.bytes) {
            MessageFileBody {
                encoding: BodyEncoding::Utf8,
                data: text.to_owned(),
            }
        } else {
            binary_body(&message.body.bytes)
        };
        Self::with_body(&outbound, body)
    }

    fn with_body(message: &OutboundMessage, body: MessageFileBody) -> Self {
        let uses_typed_fields = message.partition_key.is_some()
            || message.reply_to_session_id.is_some()
            || message.scheduled_enqueue_time.is_some()
            || message
                .application_properties
                .iter()
                .any(|(_, value)| !matches!(value, PropertyValue::String(_)));
        let (version, ttl_seconds, ttl) = match message.time_to_live {
            ttl if uses_typed_fields => (TYPED_PROPERTIES_VERSION, None, ttl),
            // Older Sift versions would silently ignore an extension field in
            // v1. Use v2 only when a whole-second field cannot represent TTL.
            Some(ttl) if ttl.subsec_nanos() != 0 => (FRACTIONAL_TTL_VERSION, None, Some(ttl)),
            ttl => (WHOLE_SECOND_VERSION, ttl.map(|ttl| ttl.as_secs()), None),
        };
        Self {
            format: FORMAT.to_owned(),
            version,
            body,
            message_id: message.message_id.clone(),
            subject: message.subject.clone(),
            content_type: message.content_type.clone(),
            correlation_id: message.correlation_id.clone(),
            session_id: message.session_id.clone(),
            partition_key: message.partition_key.clone(),
            reply_to_session_id: message.reply_to_session_id.clone(),
            scheduled_enqueue_time: message.scheduled_enqueue_time,
            to: message.to.clone(),
            reply_to: message.reply_to.clone(),
            ttl_seconds,
            ttl,
            application_properties: message
                .application_properties
                .iter()
                .map(|(name, value)| MessageFileProperty {
                    name: name.clone(),
                    value: match value {
                        PropertyValue::String(value) => FilePropertyValue::String(value.clone()),
                        value => FilePropertyValue::Typed(value.clone()),
                    },
                })
                .collect(),
            captured: None,
        }
    }

    pub(crate) fn csv_body_and_properties(
        &self,
    ) -> Result<(&str, &str, String), serde_json::Error> {
        let encoding = match self.body.encoding {
            BodyEncoding::Utf8 => "utf8",
            BodyEncoding::Base64 => "base64",
        };
        Ok((
            encoding,
            &self.body.data,
            serde_json::to_string(&self.application_properties)?,
        ))
    }

    /// Serialize the template as stable, human-readable JSON.
    pub fn to_json(&self) -> Result<String, MessageFileError> {
        let mut json = serde_json::to_string_pretty(self)?;
        json.push('\n');
        Ok(json)
    }

    /// Parse and validate a template.
    pub fn from_json(json: &str) -> Result<Self, MessageFileError> {
        serde_json::from_str::<Self>(json)?.validate()
    }

    /// The same template contract with field paths for batch preflight.
    pub(crate) fn from_json_with_fields(json: &str) -> Result<Self, String> {
        match Self::from_json(json) {
            Ok(file) => Ok(file),
            Err(MessageFileError::Json(error)) => {
                // Keep the same parser and fast path for valid records. A typed
                // deserialization failure can be retraced to its field.
                let mut deserializer = serde_json::Deserializer::from_str(json);
                match serde_path_to_error::deserialize::<_, Self>(&mut deserializer) {
                    Ok(_) => Err(error.to_string()),
                    Err(error) => Err(describe_field_error(json, &error)),
                }
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn validate(self) -> Result<Self, MessageFileError> {
        let file = self;
        if file.format != FORMAT {
            return Err(MessageFileError::Format(file.format));
        }
        match file.version {
            WHOLE_SECOND_VERSION if file.ttl.is_none() => {}
            FRACTIONAL_TTL_VERSION if file.ttl.is_some() && file.ttl_seconds.is_none() => {}
            TYPED_PROPERTIES_VERSION if file.ttl_seconds.is_none() => {}
            WHOLE_SECOND_VERSION | FRACTIONAL_TTL_VERSION | TYPED_PROPERTIES_VERSION => {
                return Err(MessageFileError::InvalidTtl(file.version));
            }
            version => return Err(MessageFileError::Version(version)),
        }
        if file.version < TYPED_PROPERTIES_VERSION
            && (file.partition_key.is_some()
                || file.reply_to_session_id.is_some()
                || file.scheduled_enqueue_time.is_some()
                || file
                    .application_properties
                    .iter()
                    .any(|property| matches!(property.value, FilePropertyValue::Typed(_))))
        {
            return Err(MessageFileError::TypedFieldsRequireVersionThree);
        }
        if file.body.encoding == BodyEncoding::Base64
            && base64::engine::general_purpose::STANDARD
                .decode(&file.body.data)
                .is_err()
        {
            return Err(MessageFileError::InvalidBase64);
        }
        Ok(file)
    }

    /// Convert the portable representation into a message ready to edit or
    /// send.
    pub fn to_outbound(&self) -> Result<OutboundMessage, MessageFileError> {
        if self
            .captured
            .as_ref()
            .is_some_and(|capture| capture.body_is_preview)
        {
            return Err(MessageFileError::BodyIsPreview);
        }
        let (body, raw_bytes) = match self.body.encoding {
            BodyEncoding::Utf8 => (self.body.data.clone(), None),
            BodyEncoding::Base64 => (
                String::new(),
                Some(
                    base64::engine::general_purpose::STANDARD
                        .decode(&self.body.data)
                        .map_err(|_| MessageFileError::InvalidBase64)?,
                ),
            ),
        };
        Ok(OutboundMessage {
            body,
            raw_bytes,
            message_id: self.message_id.clone(),
            subject: self.subject.clone(),
            content_type: self.content_type.clone(),
            correlation_id: self.correlation_id.clone(),
            session_id: self.session_id.clone(),
            partition_key: self.partition_key.clone(),
            reply_to_session_id: self.reply_to_session_id.clone(),
            scheduled_enqueue_time: self.scheduled_enqueue_time,
            to: self.to.clone(),
            reply_to: self.reply_to.clone(),
            time_to_live: self
                .ttl
                .or_else(|| self.ttl_seconds.map(Duration::from_secs)),
            application_properties: self
                .application_properties
                .iter()
                .map(|property| {
                    let value = match &property.value {
                        FilePropertyValue::String(value) => PropertyValue::String(value.clone()),
                        FilePropertyValue::Typed(value) => value.clone(),
                    };
                    (property.name.clone(), value)
                })
                .collect(),
        })
    }
}

fn describe_field_error(
    json: &str,
    error: &serde_path_to_error::Error<serde_json::Error>,
) -> String {
    use serde_json::Value;
    use serde_path_to_error::Segment;

    if let [
        Segment::Map { key },
        Segment::Seq { index },
        Segment::Map { key: field },
    ] = error.path().iter().collect::<Vec<_>>().as_slice()
        && key == "application_properties"
        && field == "value"
        && let Ok(record) = serde_json::from_str::<Value>(json)
        && let Some(property) = record.get(key).and_then(|items| items.get(*index))
        && let Some(value) = property.get(field)
        && let Err(typed_error) = serde_json::from_value::<PropertyValue>(value.clone())
    {
        // The untagged legacy-string/typed-value wrapper erases the underlying
        // serde error. Recover it only for the failing property.
        let name = property
            .get("name")
            .and_then(Value::as_str)
            .map_or_else(|| format!("#{}", index + 1), |name| format!("{name:?}"));
        let detail = typed_error.to_string();
        if let Some(tag) = value.get("type").and_then(Value::as_str)
            && let Some(first) = tag.get(..1)
            && detail.starts_with("invalid type: string ")
        {
            let expected = format!("{}{}", first.to_ascii_uppercase(), &tag[1..]);
            return format!("Custom property {name}: Expected {expected}, found String. {detail}");
        }
        return format!("Custom property {name}: {detail}");
    }

    let path = error.path().to_string();
    let detail = error.inner();
    if path == "." {
        detail.to_string()
    } else {
        format!("{path}: {detail}")
    }
}

fn binary_body(bytes: &[u8]) -> MessageFileBody {
    MessageFileBody {
        encoding: BodyEncoding::Base64,
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body::decode;
    use crate::message::MessageState;

    #[test]
    fn text_message_round_trips_all_editable_fields() {
        let message = OutboundMessage {
            body: "{\"order\":42}".to_owned(),
            message_id: Some("order-42".to_owned()),
            subject: Some("created".to_owned()),
            content_type: Some("application/json".to_owned()),
            correlation_id: Some("trace-7".to_owned()),
            session_id: Some("customer-9".to_owned()),
            to: Some("orders".to_owned()),
            reply_to: Some("order-replies".to_owned()),
            time_to_live: Some(Duration::from_secs(90)),
            application_properties: vec![("tenant".to_owned(), "northstar".into())],
            ..OutboundMessage::default()
        };

        let json = MessageFile::from_outbound(&message).to_json().unwrap();
        assert!(json.contains("\"format\": \"sift-message\""));
        assert!(json.contains("\"encoding\": \"utf8\""));

        let restored = MessageFile::from_json(&json)
            .unwrap()
            .to_outbound()
            .unwrap();
        assert_eq!(restored.payload(), message.payload());
        assert_eq!(restored.message_id, message.message_id);
        assert_eq!(restored.subject, message.subject);
        assert_eq!(restored.content_type, message.content_type);
        assert_eq!(restored.correlation_id, message.correlation_id);
        assert_eq!(restored.session_id, message.session_id);
        assert_eq!(restored.to, message.to);
        assert_eq!(restored.reply_to, message.reply_to);
        assert_eq!(restored.time_to_live, message.time_to_live);
        assert_eq!(
            restored.application_properties,
            message.application_properties
        );
    }

    #[test]
    fn binary_message_uses_base64_and_round_trips() {
        let bytes = vec![0, 1, 2, 0xff, 0xfe];
        let message = OutboundMessage {
            raw_bytes: Some(bytes.clone()),
            ..OutboundMessage::default()
        };

        let json = MessageFile::from_outbound(&message).to_json().unwrap();
        assert!(json.contains("\"encoding\": \"base64\""));
        assert!(!json.contains("[\n    0,"));

        let restored = MessageFile::from_json(&json)
            .unwrap()
            .to_outbound()
            .unwrap();
        assert_eq!(restored.payload(), bytes);
    }

    #[test]
    fn inspected_message_keeps_original_json_bytes_and_id() {
        let original = br#"{"order":42}"#.to_vec();
        let message = SiftMessage {
            sequence_number: 12,
            message_id: Some("original-id".to_owned()),
            state: MessageState::Active,
            application_properties: Vec::new(),
            body: decode(original.clone()),
            subject: None,
            content_type: Some("application/json".to_owned()),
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
            time_to_live: Some(Duration::from_millis(500)),
            delivery_count: None,
            lock_token: None,
            locked_until: None,
            dead_letter_reason: None,
            dead_letter_error_description: None,
            dead_letter_source: None,
            broker_ids: None,
        };

        let restored =
            MessageFile::from_json(&MessageFile::from_message(&message).to_json().unwrap())
                .unwrap()
                .to_outbound()
                .unwrap();
        assert_eq!(restored.payload(), original);
        assert_eq!(restored.message_id.as_deref(), Some("original-id"));
        assert_eq!(restored.time_to_live, message.time_to_live);
    }

    #[test]
    fn whole_second_templates_remain_readable_and_fractional_ttl_round_trips() {
        let old = r#"{"format":"sift-message","version":1,"body":{"encoding":"utf8","data":"old"},"ttl_seconds":90}"#;
        let message = MessageFile::from_json(old).unwrap().to_outbound().unwrap();
        assert_eq!(message.time_to_live, Some(Duration::from_secs(90)));
        let json = MessageFile::from_outbound(&message).to_json().unwrap();
        assert!(json.contains(r#""version": 1"#));
        assert!(json.contains(r#""ttl_seconds": 90"#));

        for millis in [500, 1500] {
            let message = OutboundMessage {
                time_to_live: Some(Duration::from_millis(millis)),
                ..OutboundMessage::default()
            };
            let json = MessageFile::from_outbound(&message).to_json().unwrap();
            assert!(json.contains(r#""version": 2"#));
            assert!(!json.contains(r#""ttl_seconds""#));
            let restored = MessageFile::from_json(&json)
                .unwrap()
                .to_outbound()
                .unwrap();
            assert_eq!(restored.time_to_live, message.time_to_live);
        }
    }

    #[test]
    fn rejects_unknown_versions_and_invalid_base64() {
        let wrong_version =
            r#"{"format":"sift-message","version":4,"body":{"encoding":"utf8","data":""}}"#;
        assert!(matches!(
            MessageFile::from_json(wrong_version),
            Err(MessageFileError::Version(4))
        ));

        let invalid =
            r#"{"format":"sift-message","version":1,"body":{"encoding":"base64","data":"%%%"}}"#;
        assert!(matches!(
            MessageFile::from_json(invalid),
            Err(MessageFileError::InvalidBase64)
        ));
    }

    #[test]
    fn version_two_rejects_ambiguous_ttl_fields() {
        let ambiguous = r#"{"format":"sift-message","version":2,"body":{"encoding":"utf8","data":""},"ttl_seconds":1,"ttl":{"secs":1,"nanos":500000000}}"#;
        assert!(matches!(
            MessageFile::from_json(ambiguous),
            Err(MessageFileError::InvalidTtl(2))
        ));
    }

    #[test]
    fn legacy_templates_keep_text_that_looks_like_typed_values() {
        for (version, ttl) in [
            (1, r#""ttl_seconds":15"#),
            (2, r#""ttl":{"secs":0,"nanos":400000000}"#),
        ] {
            let json = format!(
                r#"{{"format":"sift-message","version":{version},"body":{{"encoding":"utf8","data":"legacy"}},{ttl},"application_properties":[{{"name":"flag","value":"true"}},{{"name":"count","value":"3"}}]}}"#
            );
            let outbound = MessageFile::from_json(&json)
                .unwrap()
                .to_outbound()
                .unwrap();
            assert_eq!(
                outbound.application_properties,
                [("flag".into(), "true".into()), ("count".into(), "3".into())]
            );
            let saved = MessageFile::from_outbound(&outbound);
            assert_eq!(saved.version, version);
        }
    }

    #[test]
    fn typed_template_round_trips_raw_values_and_rejects_old_version_and_unknown_type() {
        let outbound = OutboundMessage {
            raw_bytes: Some(vec![0, 0xff]),
            partition_key: Some(" east ".into()),
            reply_to_session_id: Some(String::new()),
            scheduled_enqueue_time: Some(time::macros::datetime!(2027-01-15 14:30:25.123 +02:00)),
            time_to_live: Some(Duration::from_millis(450)),
            application_properties: vec![
                ("flag".into(), PropertyValue::Bool(true)),
                ("count".into(), PropertyValue::Int(3)),
                ("raw".into(), PropertyValue::Binary(vec![0x80, 0xff])),
                (
                    "described".into(),
                    PropertyValue::Described(vec![0, 0x53, 1, 0x40]),
                ),
            ],
            ..OutboundMessage::default()
        };
        let template = MessageFile::from_outbound(&outbound);
        assert_eq!(template.version, 3);
        let json = template.to_json().unwrap();
        let restored = MessageFile::from_json(&json)
            .unwrap()
            .to_outbound()
            .unwrap();
        assert_eq!(restored.payload(), outbound.payload());
        assert_eq!(
            restored.application_properties,
            outbound.application_properties
        );
        assert_eq!(restored.partition_key, outbound.partition_key);
        assert_eq!(restored.reply_to_session_id, outbound.reply_to_session_id);
        assert_eq!(restored.time_to_live, outbound.time_to_live);
        assert_eq!(
            restored.scheduled_enqueue_time.unwrap().to_string(),
            outbound.scheduled_enqueue_time.unwrap().to_string()
        );
        assert!(
            MessageFile::from_json(&json.replace(r#""version": 3"#, r#""version": 2"#)).is_err()
        );
        assert!(
            MessageFile::from_json(&json.replace(r#""type": "bool""#, r#""type": "future""#))
                .is_err()
        );
    }
}
