use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sift_backend::{
    EntityInfo, EntityPath, InspectedBody, InspectedMessage, MessageSource, MessageSubQueue,
};
use sift_core::body::BodyFormat;
use sift_core::message::{PropertyValue, SiftMessage};
use sift_mgmt::EntityRuntimeInfo;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

pub fn address(path: &EntityPath) -> Value {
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

pub(crate) fn timestamp(value: Option<OffsetDateTime>) -> Option<String> {
    value.and_then(|value| value.format(&Rfc3339).ok())
}

fn observed(value: i64, absent: bool) -> Option<String> {
    (!absent).then(|| value.to_string())
}

fn runtime(info: &EntityRuntimeInfo) -> Value {
    let counts = &info.count_details;
    let missing = info.missing;
    json!({
        "message_count": observed(info.message_count, missing.message_count),
        "size_bytes": observed(info.size_in_bytes, missing.size_in_bytes),
        "counts": {
            "active": observed(counts.active, missing.active),
            "dead_letter": observed(counts.dead_letter, missing.dead_letter),
            "scheduled": observed(counts.scheduled, missing.scheduled),
            "transfer": observed(counts.transfer, missing.transfer),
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
            record["description"] = json!(info.properties);
            record["max_size_bytes"] = quota_bytes(info.properties.max_size_in_megabytes);
        }
        EntityInfo::Topic(info) => {
            let missing = info.missing;
            record["runtime"] = json!({
                "subscription_count": observed(info.subscription_count, missing.subscription_count),
                "scheduled_message_count": observed(info.scheduled_message_count, missing.scheduled_message_count),
                "size_bytes": observed(info.size_in_bytes, missing.size_in_bytes),
                "created_at": timestamp(info.created_at),
                "updated_at": timestamp(info.updated_at),
                "accessed_at": timestamp(info.accessed_at),
            });
            record["description"] = json!(info.properties);
            record["max_size_bytes"] = quota_bytes(info.properties.max_size_in_megabytes);
        }
        EntityInfo::Subscription(info) => {
            record["runtime"] = runtime(&info.runtime);
            record["requires_session"] = json!(info.properties.requires_session);
            record["description"] = json!(info.properties);
            record["max_size_bytes"] = Value::Null;
        }
        EntityInfo::Rule(info) => {
            record["created_at"] = json!(timestamp(info.created_at));
            record["filter"] = json!(info.properties.filter);
            record["action"] = json!(info.properties.action);
        }
    }
    record
}

fn quota_bytes(megabytes: i64) -> Value {
    json!(
        megabytes
            .checked_mul(1024 * 1024)
            .filter(|bytes| *bytes > 0)
            .map(|bytes| bytes.to_string())
    )
}

pub(super) fn property(value: &PropertyValue) -> Value {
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

fn message(row: &InspectedMessage, include_payload: bool) -> Value {
    let (format, size, gzip_header, payload) = match &row.body {
        InspectedBody::Empty => ("empty", 0, false, Some(b"".as_slice())),
        InspectedBody::Data {
            size_bytes,
            gzip_header,
            payload,
        } => ("data", *size_bytes, *gzip_header, payload.as_deref()),
        InspectedBody::Value => ("amqp_value", 0, false, None),
        InspectedBody::Sequence => ("amqp_sequence", 0, false, None),
    };
    let mut record = metadata(&row.metadata, size, format);
    record["typed_message_id"] = json!(row.typed_message_id.as_ref().map(property));
    record["typed_correlation_id"] = json!(row.typed_correlation_id.as_ref().map(property));
    if include_payload {
        record["payload"] = encoded_payload(payload, gzip_header);
    }
    record
}

fn metadata(message: &SiftMessage, size: usize, format: &str) -> Value {
    json!({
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
        "body_size_bytes": size,
        "body_format": format,
    })
}

fn encoded_payload(payload: Option<&[u8]>, gzip_header: bool) -> Value {
    payload.map_or(Value::Null, |payload| {
        json!({
            "encoding": "base64",
            "data": STANDARD.encode(payload),
            "gzipped": gzip_header,
        })
    })
}

pub fn held(
    rows: &[SiftMessage],
    source: &MessageSource,
    limit: u32,
    include_payload: bool,
) -> Result<Vec<Value>, crate::output::Failure> {
    if rows.len() > limit as usize {
        return Err(crate::output::Failure::new(
            crate::output::ErrorKind::Failed,
            "The source exceeded the requested lock limit.",
        ));
    }
    received(rows, source, include_payload)
}

pub fn received(
    rows: &[SiftMessage],
    source: &MessageSource,
    include_payload: bool,
) -> Result<Vec<Value>, crate::output::Failure> {
    if include_payload
        && rows.iter().fold(0_usize, |size, row| {
            size.saturating_add(row.body.bytes.len())
        }) > MAX_BODY_BYTES
    {
        return Err(crate::output::Failure::new(
            crate::output::ErrorKind::Failed,
            "The page exceeds the payload budget; use a smaller limit.",
        ));
    }
    Ok(rows
        .iter()
        .map(|row| {
            let body = &row.body;
            let format = match body.format {
                BodyFormat::Json => "json",
                BodyFormat::Xml => "xml",
                BodyFormat::Text => "text",
                BodyFormat::Binary => "binary",
                BodyFormat::Empty => "empty",
                BodyFormat::AmqpValue => "amqp_value",
            };
            let mut record = metadata(row, body.bytes.len(), format);
            record["entity"] = address(&source.entity);
            record["source"] = json!(if source.is_dead_letter() {
                "dead-letter"
            } else {
                "main"
            });
            if include_payload {
                // Value/sequence sections have only a display rendering on a held delivery.
                let payload =
                    (body.format != BodyFormat::AmqpValue).then_some(body.bytes.as_slice());
                record["payload"] = encoded_payload(payload, body.gzipped);
            }
            record
        })
        .collect())
}

pub fn messages(
    rows: &[InspectedMessage],
    source: &MessageSource,
    include_payload: bool,
) -> Vec<Value> {
    rows.iter()
        .map(|row| message_record(row, source, include_payload))
        .collect()
}

pub fn message_record(
    row: &InspectedMessage,
    source: &MessageSource,
    include_payload: bool,
) -> Value {
    let entity = address(&source.entity);
    let sub_queue = match source.sub_queue {
        MessageSubQueue::Main => "main",
        MessageSubQueue::DeadLetter => "dead-letter",
        MessageSubQueue::TransferDeadLetter => "transfer-dead-letter",
    };
    let mut record = message(row, include_payload);
    record["entity"] = entity;
    record["source"] = json!(sub_queue);
    record
}
