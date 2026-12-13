use std::collections::BTreeMap;

use serde_json::{Value, json};
use sift_core::{
    body::MAX_INLINE_TEXT_BYTES,
    body_compare::{BodyDiff, Source},
    message::OutboundMessage,
};

use crate::records;

use super::input::Input;

const MAX_CUSTOM_PROPERTIES: usize = 256;

pub(super) fn diff(before: Input, after: Input) -> Value {
    let (before, before_metadata) = before.into_parts();
    let (after, after_metadata) = after.into_parts();
    let pinned = Source::new(&before, content_type(before_metadata.as_ref()));
    let selected = Source::new(&after, content_type(after_metadata.as_ref()));
    let diff = BodyDiff::compare(
        pinned.as_ref().map_err(|reason| *reason),
        selected.as_ref().map_err(|reason| *reason),
    );
    let payload = match diff {
        Ok(diff) => {
            let status = if diff.preview_offset.is_some() {
                "partial"
            } else if diff.lines.is_empty() {
                "identical"
            } else {
                "changed"
            };
            let lines: Vec<_> = diff
                .lines
                .into_iter()
                .map(|line| json!({"change": line.change.label(), "text": line.text}))
                .collect();
            json!({
                "status": status,
                "first_difference_byte": diff.preview_offset.map(|offset| offset + 1),
                "lines": lines,
            })
        }
        Err(reason) => json!({"status": "unavailable", "reason": reason}),
    };
    let properties = match (before_metadata, after_metadata) {
        (Some(before), Some(after)) => metadata_diff(&before, &after),
        _ => {
            json!({"status": "unavailable", "reason": "Both inputs must provide message metadata."})
        }
    };
    json!({"payload": payload, "properties": properties})
}

fn content_type(message: Option<&OutboundMessage>) -> Option<&str> {
    message.and_then(|message| message.content_type.as_deref())
}

type Metadata<'a> = BTreeMap<(&'static str, &'a str), Value>;

fn metadata_diff(before: &OutboundMessage, after: &OutboundMessage) -> Value {
    let (Some(before), Some(after)) = (metadata(before), metadata(after)) else {
        return json!({"status": "unavailable", "reason": "Metadata exceeds the comparison limit or has duplicate property names."});
    };
    let mut changes = Vec::new();
    for (&(scope, name), old) in &before {
        let new = after.get(&(scope, name));
        if new != Some(old) {
            changes.push(json!({"scope": scope, "name": name, "before": old, "after": new}));
        }
    }
    for (&(scope, name), new) in &after {
        if !before.contains_key(&(scope, name)) {
            changes.push(json!({"scope": scope, "name": name, "before": null, "after": new}));
        }
    }
    let status = if changes.is_empty() {
        "identical"
    } else {
        "changed"
    };
    json!({"status": status, "changes": changes})
}

fn metadata(message: &OutboundMessage) -> Option<Metadata<'_>> {
    if message.application_properties.len() > MAX_CUSTOM_PROPERTIES {
        return None;
    }
    let fields = [
        ("message_id", message.message_id.as_deref()),
        ("subject", message.subject.as_deref()),
        ("content_type", message.content_type.as_deref()),
        ("correlation_id", message.correlation_id.as_deref()),
        ("session_id", message.session_id.as_deref()),
        ("partition_key", message.partition_key.as_deref()),
        (
            "reply_to_session_id",
            message.reply_to_session_id.as_deref(),
        ),
        ("to", message.to.as_deref()),
        ("reply_to", message.reply_to.as_deref()),
    ];
    let mut used = fields
        .iter()
        .filter_map(|(_, value)| *value)
        .map(str::len)
        .sum::<usize>();
    if used > MAX_INLINE_TEXT_BYTES {
        return None;
    }
    let mut result: Metadata<'_> = fields
        .into_iter()
        .filter_map(|(name, value)| Some((("system", name), json!(value?))))
        .collect();
    if let Some(time) = message.scheduled_enqueue_time {
        result.insert(
            ("system", "scheduled_enqueue_time"),
            json!(time.to_offset(time::UtcOffset::UTC).to_string()),
        );
    }
    if let Some(ttl) = message.time_to_live {
        result.insert(
            ("system", "time_to_live"),
            json!({
                "seconds": ttl.as_secs().to_string(),
                "nanoseconds": ttl.subsec_nanos(),
            }),
        );
    }
    for (name, value) in &message.application_properties {
        if used + name.len() + value.stored_len() > MAX_INLINE_TEXT_BYTES {
            return None;
        }
        let typed = records::property(value);
        used += name.len() + typed.to_string().len();
        if used > MAX_INLINE_TEXT_BYTES {
            return None;
        }
        if result.insert(("application", name), typed).is_some() {
            return None;
        }
    }
    Some(result)
}
