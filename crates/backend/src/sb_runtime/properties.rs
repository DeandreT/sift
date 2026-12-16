use fe2o3_amqp_types::{
    messaging::{ApplicationProperties, MessageAnnotations, annotations::AnnotationKey},
    primitives::{SimpleValue, Timestamp, Value},
};
use sift_core::message::PropertyValue;
use time::OffsetDateTime;

#[cfg(test)]
mod tests;

pub(super) fn incoming(props: Option<&ApplicationProperties>) -> Vec<(String, PropertyValue)> {
    props
        .into_iter()
        .flat_map(|props| props.0.iter())
        .map(|(key, value)| (key.clone(), from_amqp(value)))
        .collect()
}

fn from_amqp(value: &SimpleValue) -> PropertyValue {
    match value {
        SimpleValue::String(v) => PropertyValue::String(v.clone()),
        SimpleValue::Bool(v) => PropertyValue::Bool(*v),
        SimpleValue::Byte(v) => PropertyValue::Byte(*v),
        SimpleValue::Short(v) => PropertyValue::Short(*v),
        SimpleValue::Int(v) => PropertyValue::Int(*v),
        SimpleValue::Long(v) => PropertyValue::Long(*v),
        SimpleValue::Ubyte(v) => PropertyValue::Ubyte(*v),
        SimpleValue::Ushort(v) => PropertyValue::Ushort(*v),
        SimpleValue::Uint(v) => PropertyValue::Uint(*v),
        SimpleValue::Ulong(v) => PropertyValue::Ulong(*v),
        SimpleValue::Float(v) => PropertyValue::Float(v.to_bits()),
        SimpleValue::Double(v) => PropertyValue::Double(v.to_bits()),
        SimpleValue::Decimal32(v) => PropertyValue::Decimal32(v.clone().into_inner()),
        SimpleValue::Decimal64(v) => PropertyValue::Decimal64(v.clone().into_inner()),
        SimpleValue::Decimal128(v) => PropertyValue::Decimal128(v.clone().into_inner()),
        SimpleValue::Char(v) => PropertyValue::Char(*v),
        SimpleValue::Timestamp(v) => PropertyValue::Timestamp(v.milliseconds()),
        SimpleValue::Uuid(v) => PropertyValue::Uuid(uuid::Uuid::from_bytes(*v.as_inner())),
        SimpleValue::Binary(v) => PropertyValue::Binary(v.to_vec()),
        SimpleValue::Symbol(v) => PropertyValue::Symbol(v.0.clone()),
        SimpleValue::Null => PropertyValue::Null,
        SimpleValue::Described(_) => {
            // The transport has already decoded this value; keep its AMQP
            // encoding when available, never a sendable substitute.
            let bytes = serde_amqp::to_vec(value).unwrap_or_else(|error| {
                tracing::debug!(%error, "Could not encode a described AMQP application property");
                Vec::new()
            });
            PropertyValue::Described(bytes)
        }
    }
}

pub(super) fn to_amqp(value: &PropertyValue) -> Option<SimpleValue> {
    Some(match value {
        PropertyValue::String(v) => SimpleValue::String(v.clone()),
        PropertyValue::Bool(v) => SimpleValue::Bool(*v),
        PropertyValue::Byte(v) => SimpleValue::Byte(*v),
        PropertyValue::Short(v) => SimpleValue::Short(*v),
        PropertyValue::Int(v) => SimpleValue::Int(*v),
        PropertyValue::Long(v) => SimpleValue::Long(*v),
        PropertyValue::Ubyte(v) => SimpleValue::Ubyte(*v),
        PropertyValue::Ushort(v) => SimpleValue::Ushort(*v),
        PropertyValue::Uint(v) => SimpleValue::Uint(*v),
        PropertyValue::Ulong(v) => SimpleValue::Ulong(*v),
        PropertyValue::Float(v) => SimpleValue::Float(f32::from_bits(*v).into()),
        PropertyValue::Double(v) => SimpleValue::Double(f64::from_bits(*v).into()),
        PropertyValue::Decimal32(v) => SimpleValue::Decimal32((*v).into()),
        PropertyValue::Decimal64(v) => SimpleValue::Decimal64((*v).into()),
        PropertyValue::Decimal128(v) => SimpleValue::Decimal128((*v).into()),
        PropertyValue::Char(v) => SimpleValue::Char(*v),
        PropertyValue::Timestamp(v) => SimpleValue::Timestamp(Timestamp::from_milliseconds(*v)),
        PropertyValue::Uuid(v) => SimpleValue::Uuid((*v.as_bytes()).into()),
        PropertyValue::Binary(v) => SimpleValue::Binary(v.clone().into()),
        PropertyValue::Symbol(v) => SimpleValue::Symbol(v.clone().into()),
        PropertyValue::Null => SimpleValue::Null,
        PropertyValue::Described(_) => return None,
    })
}

fn annotation<'a>(annotations: Option<&'a MessageAnnotations>, name: &str) -> Option<&'a Value> {
    annotations?.get(&name as &dyn AnnotationKey)
}

pub(super) fn partition_key(annotations: Option<&MessageAnnotations>) -> Option<String> {
    match annotation(annotations, "x-opt-partition-key")? {
        Value::String(value) => Some(value.clone()),
        _ => None,
    }
}

pub(super) fn enqueued_sequence_number(annotations: Option<&MessageAnnotations>) -> Option<i64> {
    match annotation(annotations, "x-opt-enqueue-sequence-number")? {
        Value::Long(value) => Some(*value),
        _ => None,
    }
}

pub(super) fn scheduled_enqueue_time(
    annotations: Option<&MessageAnnotations>,
) -> Option<OffsetDateTime> {
    broker_time(annotations, "x-opt-scheduled-enqueue-time")
}

pub(super) fn broker_time(
    annotations: Option<&MessageAnnotations>,
    name: &str,
) -> Option<OffsetDateTime> {
    let Value::Timestamp(value) = annotation(annotations, name)? else {
        return None;
    };
    checked_time(value)
}

fn checked_time(value: &Timestamp) -> Option<OffsetDateTime> {
    const UNSET_BROKER_TIME: OffsetDateTime = time::macros::datetime!(0001-01-01 00:00:00 UTC);
    let nanos = i128::from(value.milliseconds()) * 1_000_000;
    let time = OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()?;
    (time > UNSET_BROKER_TIME).then_some(time)
}

pub(super) fn expiry(
    absolute: Option<&Timestamp>,
    enqueued: Option<OffsetDateTime>,
    ttl: Option<std::time::Duration>,
) -> Option<OffsetDateTime> {
    if let Some(value) = absolute {
        return checked_time(value);
    }
    let start = enqueued?;
    let max = time::macros::datetime!(9999-12-31 23:59:59 UTC);
    let duration = ttl.and_then(|value| time::Duration::try_from(value).ok());
    let expiry = duration.and_then(|d| start.checked_add(d)).unwrap_or(max);
    Some(expiry.min(max))
}

pub(super) fn dead_letter_source(annotations: Option<&MessageAnnotations>) -> Option<String> {
    let Value::String(value) = annotation(annotations, "x-opt-deadletter-source")? else {
        return None;
    };
    Some(value.clone())
}

pub(super) fn text(props: Option<&ApplicationProperties>, name: &str) -> Option<String> {
    match props?.get(name)? {
        SimpleValue::String(value) => Some(value.clone()),
        _ => None,
    }
}
