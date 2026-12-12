//! Shared filtering, sorting and display values for loaded message rows.

use std::borrow::Cow;
use std::cmp::Ordering;

use crate::config::{MessageColumn as Field, MessageSort, MessageTableSettings, SortDirection};
use crate::message::{MessageState, PropertyValue, SiftMessage};

/// Maximum decoded body text scanned per message during loaded-message search.
pub const MAX_BODY_SEARCH_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum PropPredicate {
    /// `prop:` — message has at least one custom application property.
    Any,
    /// `prop:key` — case-insensitive substring match on any property key.
    KeyContains(String),
    /// `prop:=val` — case-insensitive substring match on any property value.
    ValueContains(String),
    /// `prop:key=` — exact case-insensitive property key exists.
    KeyEquals(String),
    /// `prop:key=val` — exact case-insensitive property key whose value contains `val`.
    KeyValue { key: String, value: String },
}

impl PropPredicate {
    fn matches(&self, properties: &[(String, PropertyValue)]) -> bool {
        match self {
            Self::Any => !properties.is_empty(),
            Self::KeyContains(key) => properties
                .iter()
                .any(|(k, _)| contains_case_insensitive(k, key)),
            Self::ValueContains(value) => properties
                .iter()
                .any(|(_, v)| contains_case_insensitive(&v.text(), value)),
            Self::KeyEquals(key) => properties.iter().any(|(k, _)| eq_case_insensitive(k, key)),
            Self::KeyValue { key, value } => properties.iter().any(|(k, v)| {
                eq_case_insensitive(k, key) && contains_case_insensitive(&v.text(), value)
            }),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedQuery {
    text_terms: Vec<String>,
    prop_predicates: Vec<PropPredicate>,
    body_terms: Vec<String>,
}

impl LoadedQuery {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::default();
        }
        let tokens = tokenize_query(trimmed);
        let mut parsed = Self::default();
        let mut has_directives = false;
        let mut plain_tokens = Vec::new();

        for token in tokens {
            if let Some(rest) = strip_ascii_prefix_ignore_case(&token, "prop:") {
                has_directives = true;
                parsed.prop_predicates.push(parse_prop_predicate(rest));
            } else if let Some(rest) = strip_ascii_prefix_ignore_case(&token, "body:") {
                has_directives = true;
                let needle = unquote(rest).to_lowercase();
                if !needle.is_empty() {
                    parsed.body_terms.push(needle);
                }
            } else {
                plain_tokens.push(token);
            }
        }

        if has_directives {
            for token in plain_tokens {
                let needle = unquote(&token).to_lowercase();
                if !needle.is_empty() {
                    parsed.text_terms.push(needle);
                }
            }
        } else {
            // Preserve exact single-phrase matching when no directives are used
            // (e.g. "lock expired", "Warehouse — simulated timeout").
            parsed.text_terms.push(trimmed.to_lowercase());
        }
        parsed
    }

    /// Whether the bounded loaded-page inspection needs body bytes.
    #[must_use]
    pub fn needs_body(&self, search_body: bool) -> bool {
        !self.body_terms.is_empty() || (search_body && !self.text_terms.is_empty())
    }

    fn is_empty(&self) -> bool {
        self.text_terms.is_empty() && self.prop_predicates.is_empty() && self.body_terms.is_empty()
    }

    fn matches(
        &self,
        message: &SiftMessage,
        fields: &[Field],
        scope: Option<Field>,
        search_body: bool,
        now: time::OffsetDateTime,
        size: usize,
    ) -> bool {
        if self.is_empty() {
            return true;
        }
        if !self
            .prop_predicates
            .iter()
            .all(|pred| pred.matches(&message.application_properties))
        {
            return false;
        }
        if !self
            .body_terms
            .iter()
            .all(|needle| body_matches(message, needle))
        {
            return false;
        }
        if self.text_terms.is_empty() {
            return true;
        }

        let scope_available = scope.is_none_or(|field| fields.contains(&field));
        let target_fields: &[Field] = if let Some(field) = &scope {
            if scope_available {
                std::slice::from_ref(field)
            } else {
                &[]
            }
        } else {
            fields
        };

        self.text_terms.iter().all(|needle| {
            let column_hit = target_fields
                .iter()
                .any(|field| column_matches(*field, message, needle, now, size));
            column_hit || (search_body && body_matches(message, needle))
        })
    }
}

fn tokenize_query(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in input.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            c if c.is_whitespace() && !in_quotes => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn strip_ascii_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

fn unquote(text: &str) -> &str {
    text.strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(text)
}

fn parse_prop_predicate(rest: &str) -> PropPredicate {
    if let Some((raw_key, raw_val)) = rest.split_once('=') {
        let key = unquote(raw_key).trim().to_lowercase();
        let value = unquote(raw_val).to_lowercase();
        match (key.is_empty(), value.is_empty()) {
            (true, true) => PropPredicate::Any,
            (true, false) => PropPredicate::ValueContains(value),
            (false, true) => PropPredicate::KeyEquals(key),
            (false, false) => PropPredicate::KeyValue { key, value },
        }
    } else {
        let key = unquote(rest).trim().to_lowercase();
        if key.is_empty() {
            PropPredicate::Any
        } else {
            PropPredicate::KeyContains(key)
        }
    }
}

fn body_matches(message: &SiftMessage, needle_lower: &str) -> bool {
    let Some(text) = message.body.text.as_deref() else {
        return false;
    };
    let bounded_display = crate::body::bounded_text(text, MAX_BODY_SEARCH_BYTES);
    if contains_case_insensitive(bounded_display, needle_lower) {
        return true;
    }
    // Small uncompressed JSON is pretty-printed in `body.text`; also check the
    // compact source slice when it differs so compact JSON snippets match too.
    if let Some(raw) = message.body.raw_text()
        && !std::ptr::eq(raw, text)
    {
        let bounded_raw = crate::body::bounded_text(raw, MAX_BODY_SEARCH_BYTES);
        return contains_case_insensitive(bounded_raw, needle_lower);
    }
    false
}

fn eq_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    if haystack.is_ascii() && needle_lower.is_ascii() {
        haystack.eq_ignore_ascii_case(needle_lower)
    } else {
        haystack.to_lowercase() == needle_lower
    }
}

fn contains_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        let first = n[0];
        let first_upper = first.to_ascii_uppercase();
        let tail = &n[1..];
        let max_start = h.len() - n.len();
        for i in 0..=max_start {
            let b = h[i];
            if (b == first || b == first_upper)
                && h[i + 1..i + 1 + tail.len()]
                    .iter()
                    .zip(tail)
                    .all(|(hb, nb)| hb.to_ascii_lowercase() == *nb)
            {
                return true;
            }
        }
        return false;
    }
    haystack.to_lowercase().contains(needle_lower)
}

fn cmp_case_insensitive(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        for (ab, bb) in a.bytes().zip(b.bytes()) {
            let ord = ab.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
        }
        return a.len().cmp(&b.len()).then_with(|| a.cmp(b));
    }
    let mut ac = a.chars().flat_map(char::to_lowercase);
    let mut bc = b.chars().flat_map(char::to_lowercase);
    loop {
        match (ac.next(), bc.next()) {
            (Some(x), Some(y)) => {
                let ord = x.cmp(&y);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), None) => return Ordering::Greater,
            (None, Some(_)) => return Ordering::Less,
            (None, None) => return a.cmp(b),
        }
    }
}

#[must_use]
pub fn available_fields(has_reason: bool) -> Vec<Field> {
    Field::ALL
        .into_iter()
        .filter(|field| *field != Field::DeadLetterReason || has_reason)
        .collect()
}

#[must_use]
pub fn column_value(field: Field, message: &SiftMessage, size: usize) -> Cow<'_, str> {
    match field {
        Field::Sequence => message.sequence_number.to_string().into(),
        Field::State if message.lock_token.is_some() => "Locked".into(),
        Field::State => message.state.label().into(),
        Field::MessageId => message.message_id.as_deref().unwrap_or("—").into(),
        Field::Subject => message.subject.as_deref().unwrap_or("—").into(),
        Field::Enqueued => message
            .enqueued_time
            .map_or(Cow::Borrowed("—"), |t| format_time(t).into()),
        Field::Size => format_size(size).into(),
        Field::Deliveries => message
            .delivery_count
            .map_or(Cow::Borrowed("—"), |count| count.to_string().into()),
        Field::DeadLetterReason => message.dead_letter_reason.as_deref().unwrap_or("—").into(),
        Field::SessionId => message.session_id.as_deref().unwrap_or("—").into(),
        Field::CorrelationId => message.correlation_id.as_deref().unwrap_or("—").into(),
        Field::ContentType => message.content_type.as_deref().unwrap_or("—").into(),
        Field::ExpiresAt => message
            .expires_at
            .map_or(Cow::Borrowed("—"), |t| format_time(t).into()),
        Field::ScheduledEnqueueTime => message
            .scheduled_enqueue_time
            .map_or(Cow::Borrowed("—"), |t| format_time(t).into()),
    }
}

fn column_matches(
    field: Field,
    message: &SiftMessage,
    needle: &str,
    now: time::OffsetDateTime,
    size: usize,
) -> bool {
    // "Locked" also finds expired deliveries so the timer does not pull
    // a selected row out of an operator's existing lock search.
    contains_case_insensitive(&column_value(field, message, size), needle)
        || (field == Field::State && "lock expired".contains(needle) && lock_expired(message, now))
}

fn compare_rows(
    rows: &[SiftMessage],
    a_idx: usize,
    b_idx: usize,
    sort: MessageSort,
    now: time::OffsetDateTime,
    body_size: impl Fn(usize) -> usize,
) -> Ordering {
    let a = &rows[a_idx];
    let b = &rows[b_idx];
    let dir = sort.direction;
    let primary = match sort.column {
        Field::Sequence => apply_direction(a.sequence_number.cmp(&b.sequence_number), dir),
        Field::State => apply_direction(state_rank(a, now).cmp(&state_rank(b, now)), dir),
        Field::MessageId => cmp_opt_str(a.message_id.as_deref(), b.message_id.as_deref(), dir),
        Field::Subject => cmp_opt_str(a.subject.as_deref(), b.subject.as_deref(), dir),
        Field::Enqueued => cmp_opt(a.enqueued_time, b.enqueued_time, dir, Ord::cmp),
        Field::Size => apply_direction(body_size(a_idx).cmp(&body_size(b_idx)), dir),
        Field::Deliveries => cmp_opt(a.delivery_count, b.delivery_count, dir, Ord::cmp),
        Field::DeadLetterReason => cmp_opt_str(
            a.dead_letter_reason.as_deref(),
            b.dead_letter_reason.as_deref(),
            dir,
        ),
        Field::SessionId => cmp_opt_str(a.session_id.as_deref(), b.session_id.as_deref(), dir),
        Field::CorrelationId => cmp_opt_str(
            a.correlation_id.as_deref(),
            b.correlation_id.as_deref(),
            dir,
        ),
        Field::ContentType => {
            cmp_opt_str(a.content_type.as_deref(), b.content_type.as_deref(), dir)
        }
        Field::ExpiresAt => cmp_opt(a.expires_at, b.expires_at, dir, Ord::cmp),
        Field::ScheduledEnqueueTime => cmp_opt(
            a.scheduled_enqueue_time,
            b.scheduled_enqueue_time,
            dir,
            Ord::cmp,
        ),
    };
    primary
        .then_with(|| a.sequence_number.cmp(&b.sequence_number))
        .then_with(|| a_idx.cmp(&b_idx))
}

fn state_rank(message: &SiftMessage, now: time::OffsetDateTime) -> u8 {
    if message.lock_token.is_some() {
        return u8::from(!lock_expired(message, now));
    }
    match message.state {
        MessageState::Active => 2,
        MessageState::Deferred => 3,
        MessageState::Scheduled => 4,
    }
}

fn apply_direction(ord: Ordering, direction: SortDirection) -> Ordering {
    match direction {
        SortDirection::Ascending => ord,
        SortDirection::Descending => ord.reverse(),
    }
}

fn cmp_opt<T>(
    a: Option<T>,
    b: Option<T>,
    direction: SortDirection,
    cmp: impl FnOnce(&T, &T) -> Ordering,
) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => apply_direction(cmp(&a, &b), direction),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn cmp_opt_str(a: Option<&str>, b: Option<&str>, direction: SortDirection) -> Ordering {
    cmp_opt(
        a.filter(|s| !s.is_empty()),
        b.filter(|s| !s.is_empty()),
        direction,
        |x, y| cmp_case_insensitive(x, y),
    )
}

#[must_use]
pub fn format_time(t: time::OffsetDateTime) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second()
    )
}

#[allow(clippy::cast_precision_loss)] // display only; message sizes never approach 2^52 bytes
#[must_use]
pub fn format_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn lock_expired(message: &SiftMessage, now: time::OffsetDateTime) -> bool {
    message.lock_token.is_some() && message.locked_until.is_some_and(|until| until <= now)
}

/// Indices of the matching already-loaded rows, with stable table ordering.
/// The size accessor allows a headless metadata-only read to use wire sizes
/// without loading bodies.
#[must_use]
pub fn visible_indices(
    rows: &[SiftMessage],
    fields: &[Field],
    settings: &MessageTableSettings,
    query: &LoadedQuery,
    now: time::OffsetDateTime,
    body_size: impl Fn(usize) -> usize,
) -> Vec<usize> {
    let mut visible: Vec<usize> = if query.is_empty() {
        (0..rows.len()).collect()
    } else {
        rows.iter()
            .enumerate()
            .filter_map(|(index, message)| {
                query
                    .matches(
                        message,
                        fields,
                        settings.scope,
                        settings.search_body,
                        now,
                        body_size(index),
                    )
                    .then_some(index)
            })
            .collect()
    };
    if let Some(sort) = settings.sort {
        visible.sort_by(|&a, &b| compare_rows(rows, a, b, sort, now, &body_size));
    }
    visible
}
