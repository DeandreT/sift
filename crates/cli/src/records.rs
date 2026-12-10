use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sift_backend::{EntityInfo, EntityPath, MessageSource, MessageSubQueue};
use sift_core::body::BodyFormat;
use sift_core::message::{PropertyValue, SiftMessage};
use sift_mgmt::EntityRuntimeInfo;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::output::{ErrorKind, Failure};

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

fn address(path: &EntityPath) -> Value {
    match path {
        EntityPath::Queue(name) => json!({"kind": "queue", "queue": name}),
        EntityPath::Topic(name) => json!({"kind": "topic", "topic": name}),
        EntityPath::Subscription { topic, name } => {
            json!({"kind": "subscription", "topic": topic, "subscription": name})
        }
        EntityPath::Rule {
            topic,
            subscription,
            name,
        } => {
            json!({"kind": "rule", "topic": topic, "subscription": subscription, "rule": name})
        }
    }
}

fn timestamp(value: Option<OffsetDateTime>) -> Option<String> {
    value.and_then(|value| value.format(&Rfc3339).ok())
}

fn runtime(info: &EntityRuntimeInfo) -> Value {
    let counts = &info.count_details;
    json!({
        "message_count": info.message_count.to_string(),
        "size_bytes": info.size_in_bytes.to_string(),
        "counts": {
            "active": counts.active.to_string(),
            "dead_letter": counts.dead_letter.to_string(),
            "scheduled": counts.scheduled.to_string(),
            "transfer": counts.transfer.to_string(),
            "transfer_dead_letter": counts.transfer_dead_letter.map(|count| count.to_string()),
        },
        "created_at": timestamp(info.created_at),
        "updated_at": timestamp(info.updated_at),
        "accessed_at": timestamp(info.accessed_at),
    })
}

pub fn entity(info: &EntityInfo) -> Value {
    let mut record = address(&info.path());
    if let Some(status) = info.status() {
        record["status"] = json!(status.as_str());
    }
    match info {
        EntityInfo::Queue(info) => {
            record["runtime"] = runtime(&info.runtime);
            record["requires_session"] = json!(info.properties.requires_session);
        }
        EntityInfo::Topic(info) => {
            record["runtime"] = json!({
                "subscription_count": info.subscription_count.to_string(),
                "scheduled_message_count": info.scheduled_message_count.to_string(),
                "size_bytes": info.size_in_bytes.to_string(),
                "created_at": timestamp(info.created_at),
                "updated_at": timestamp(info.updated_at),
                "accessed_at": timestamp(info.accessed_at),
            });
        }
        EntityInfo::Subscription(info) => {
            record["runtime"] = runtime(&info.runtime);
            record["requires_session"] = json!(info.properties.requires_session);
        }
        EntityInfo::Rule(info) => {
            record["created_at"] = json!(timestamp(info.created_at));
        }
    }
    record
}

fn property(value: &PropertyValue) -> Value {
    // Reuse the shared AMQP type tags, representing full-width values in a
    // form that cannot be rounded even by consumers with IEEE 754 numbers.
    match value {
        PropertyValue::Long(value) => json!({"type": "long", "value": value.to_string()}),
        PropertyValue::Ulong(value) => json!({"type": "ulong", "value": value.to_string()}),
        PropertyValue::Double(bits) => json!({"type": "double", "value": bits.to_string()}),
        PropertyValue::Timestamp(value) => json!({"type": "timestamp", "value": value.to_string()}),
        _ => json!(value),
    }
}

const fn body_format(format: BodyFormat) -> &'static str {
    match format {
        BodyFormat::Json => "json",
        BodyFormat::Xml => "xml",
        BodyFormat::Text => "text",
        BodyFormat::Binary => "binary",
        BodyFormat::Empty => "empty",
        BodyFormat::AmqpValue => "amqp_value",
    }
}

fn message(message: &SiftMessage, include_payload: bool) -> Value {
    let mut record = json!({
        "sequence_number": message.sequence_number.to_string(),
        "enqueued_sequence_number": message.enqueued_sequence_number.map(|seq| seq.to_string()),
        "message_id": message.message_id,
        "subject": message.subject,
        "content_type": message.content_type,
        "correlation_id": message.correlation_id,
        "session_id": message.session_id,
        "partition_key": message.partition_key,
        "reply_to_session_id": message.reply_to_session_id,
        "reply_to": message.reply_to,
        "to": message.to,
        "enqueued_at": timestamp(message.enqueued_time),
        "expires_at": timestamp(message.expires_at),
        "scheduled_enqueue_at": timestamp(message.scheduled_enqueue_time),
        "time_to_live": message.time_to_live.map(|ttl| json!({
            "seconds": ttl.as_secs().to_string(), "nanoseconds": ttl.subsec_nanos(),
        })),
        "delivery_count": message.delivery_count,
        "state": message.state.label(),
        "dead_letter_reason": message.dead_letter_reason,
        "dead_letter_error_description": message.dead_letter_error_description,
        "dead_letter_source": message.dead_letter_source,
        "application_properties": message.application_properties.iter()
            .map(|(name, value)| json!({"name": name, "value": property(value)}))
            .collect::<Vec<_>>(),
        "body_size_bytes": message.body.bytes.len(),
        "body_format": body_format(message.body.format),
    });
    if include_payload {
        record["payload"] = if message.body.format == BodyFormat::AmqpValue {
            // The common message view only keeps a debug rendering for value
            // and sequence sections, never their original AMQP encoding.
            Value::Null
        } else {
            json!({
                "encoding": "base64",
                "data": STANDARD.encode(&message.body.bytes),
                "gzipped": message.body.gzipped,
            })
        };
    }
    record
}

pub fn messages(
    rows: &[SiftMessage],
    source: &MessageSource,
    limit: u32,
    include_payload: bool,
) -> Result<Vec<Value>, Failure> {
    if rows.len() > limit as usize {
        return Err(Failure::new(
            ErrorKind::Failed,
            "The broker returned more messages than requested.",
        ));
    }
    let body_bytes = rows
        .iter()
        .fold(0_usize, |sum, row| sum.saturating_add(row.body.bytes.len()));
    if include_payload && body_bytes > MAX_BODY_BYTES {
        return Err(Failure::new(
            ErrorKind::Failed,
            "The page exceeds the payload budget; use a smaller limit.",
        ));
    }

    let entity = address(&source.entity);
    let sub_queue = match source.sub_queue {
        MessageSubQueue::Main => "main",
        MessageSubQueue::DeadLetter => "dead-letter",
        MessageSubQueue::TransferDeadLetter => "transfer-dead-letter",
    };
    Ok(rows
        .iter()
        .map(|row| {
            let mut record = message(row, include_payload);
            record["entity"] = entity.clone();
            record["source"] = json!(sub_queue);
            record
        })
        .collect())
}
