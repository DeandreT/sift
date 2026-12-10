//! Controls, cached filtering/sorting, and the virtualized grid for
//! already-loaded messages.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::hash::{Hash as _, Hasher as _};

use egui_extras::{Column, TableBuilder};
use sift_core::config::{MessageColumn as Field, MessageSort, MessageTableSettings, SortDirection};
use sift_core::message::{MessageState, SiftMessage};

use crate::icons::{Icon, icon};
use crate::state::{LockCountdown, MessagesView, replay_lock};
use crate::ui::messages_view::{format_size, format_time};

const HEADER_HEIGHT: f32 = 22.0;
const ROW_HEIGHT: f32 = 18.0;
const SELECT_COLUMN_WIDTH: f32 = 66.0;
/// Maximum decoded body text scanned per message during loaded-message search.
pub(crate) const MAX_BODY_SEARCH_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RowCacheKey {
    rows_revision: u64,
    rows_ptr: usize,
    rows_len: usize,
    first_seq: Option<i64>,
    last_seq: Option<i64>,
    has_reason: bool,
    lock_state_hash: u64,
    query: String,
    scope: Option<Field>,
    sort: Option<MessageSort>,
    search_body: bool,
}

/// Cached filtered and sorted row indices for a [`MessagesView`].
///
/// Recomputes only when rows, filter parameters, lock-expiry state, or the
/// active sort specification change — idle frames do zero re-sorting or
/// re-filtering.
#[derive(Debug, Default)]
pub struct MessageTableCache {
    key: Option<RowCacheKey>,
    visible: Vec<usize>,
    recompute_count: u64,
}

impl MessageTableCache {
    #[cfg(test)]
    #[must_use]
    pub(crate) fn recompute_count(&self) -> u64 {
        self.recompute_count
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn visible_rows(&self) -> &[usize] {
        &self.visible
    }
}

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
    fn matches(&self, properties: &[(String, sift_core::message::PropertyValue)]) -> bool {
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
struct ParsedQuery {
    text_terms: Vec<String>,
    prop_predicates: Vec<PropPredicate>,
    body_terms: Vec<String>,
}

impl ParsedQuery {
    fn parse(raw: &str) -> Self {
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
                .any(|field| field.matches(message, needle, now));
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
    let bounded_display = sift_core::body::bounded_text(text, MAX_BODY_SEARCH_BYTES);
    if contains_case_insensitive(bounded_display, needle_lower) {
        return true;
    }
    // Small uncompressed JSON is pretty-printed in `body.text`; also check the
    // compact source slice when it differs so compact JSON snippets match too.
    if let Some(raw) = message.body.raw_text()
        && !std::ptr::eq(raw, text)
    {
        let bounded_raw = sift_core::body::bounded_text(raw, MAX_BODY_SEARCH_BYTES);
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

fn available_fields(has_reason: bool) -> Vec<Field> {
    Field::ALL
        .into_iter()
        .filter(|field| *field != Field::DeadLetterReason || has_reason)
        .collect()
}

trait ColumnDisplay {
    fn title(self) -> &'static str;
    fn preferred_width(self) -> f32;
    fn grows(self) -> bool;
    fn value(self, message: &SiftMessage) -> Cow<'_, str>;
    fn matches(self, message: &SiftMessage, needle: &str, now: time::OffsetDateTime) -> bool;
    fn cell(self, ui: &mut egui::Ui, message: &SiftMessage, now: time::OffsetDateTime);
}

impl ColumnDisplay for Field {
    fn title(self) -> &'static str {
        self.label()
    }

    fn preferred_width(self) -> f32 {
        match self {
            Self::Sequence | Self::Size => 56.0,
            Self::State => 112.0,
            Self::MessageId | Self::CorrelationId => 120.0,
            Self::Subject | Self::DeadLetterReason => 100.0,
            Self::SessionId => 110.0,
            Self::ContentType => 115.0,
            Self::Enqueued | Self::ExpiresAt | Self::ScheduledEnqueueTime => 130.0,
            Self::Deliveries => 46.0,
        }
    }

    fn grows(self) -> bool {
        matches!(
            self,
            Self::MessageId
                | Self::Subject
                | Self::DeadLetterReason
                | Self::SessionId
                | Self::CorrelationId
                | Self::ContentType
        )
    }

    fn value(self, message: &SiftMessage) -> Cow<'_, str> {
        match self {
            Self::Sequence => message.sequence_number.to_string().into(),
            Self::State if message.lock_token.is_some() => "Locked".into(),
            Self::State => message.state.label().into(),
            Self::MessageId => message.message_id.as_deref().unwrap_or("—").into(),
            Self::Subject => message.subject.as_deref().unwrap_or("—").into(),
            Self::Enqueued => message
                .enqueued_time
                .map_or(Cow::Borrowed("—"), |t| format_time(t).into()),
            Self::Size => format_size(message.body.size()).into(),
            Self::Deliveries => message
                .delivery_count
                .map_or(Cow::Borrowed("—"), |count| count.to_string().into()),
            Self::DeadLetterReason => message.dead_letter_reason.as_deref().unwrap_or("—").into(),
            Self::SessionId => message.session_id.as_deref().unwrap_or("—").into(),
            Self::CorrelationId => message.correlation_id.as_deref().unwrap_or("—").into(),
            Self::ContentType => message.content_type.as_deref().unwrap_or("—").into(),
            Self::ExpiresAt => message
                .expires_at
                .map_or(Cow::Borrowed("—"), |t| format_time(t).into()),
            Self::ScheduledEnqueueTime => message
                .scheduled_enqueue_time
                .map_or(Cow::Borrowed("—"), |t| format_time(t).into()),
        }
    }

    fn matches(self, message: &SiftMessage, needle: &str, now: time::OffsetDateTime) -> bool {
        // "Locked" also finds expired deliveries so the timer does not pull
        // a selected row out of an operator's existing lock search.
        contains_case_insensitive(&self.value(message), needle)
            || (self == Self::State
                && "lock expired".contains(needle)
                && LockCountdown::for_message(message, now) == Some(LockCountdown::Expired))
    }

    fn cell(self, ui: &mut egui::Ui, message: &SiftMessage, now: time::OffsetDateTime) {
        let value = self.value(message);
        let text = match self {
            Self::DeadLetterReason => {
                // The full reason remains in the inspector.
                let preview = sift_core::body::bounded_text(&value, 512);
                egui::RichText::new(preview.replace(['\n', '\r'], " "))
            }
            Self::Subject => egui::RichText::new(value.as_ref()),
            Self::State if message.lock_token.is_some() => {
                match LockCountdown::for_message(message, now) {
                    Some(LockCountdown::Remaining(seconds)) => {
                        egui::RichText::new(format!("Locked · {seconds}s"))
                            .color(ui.visuals().warn_fg_color)
                    }
                    Some(LockCountdown::Expired) => {
                        egui::RichText::new("Lock expired").color(ui.visuals().error_fg_color)
                    }
                    None => egui::RichText::new(value.as_ref()).color(ui.visuals().warn_fg_color),
                }
            }
            Self::State => egui::RichText::new(value.as_ref()).weak(),
            _ => egui::RichText::new(value.as_ref()).monospace(),
        };
        let response = ui.add(egui::Label::new(text).truncate().selectable(false));
        if matches!(
            self,
            Self::MessageId
                | Self::Subject
                | Self::SessionId
                | Self::CorrelationId
                | Self::ContentType
        ) {
            response.on_hover_text(value);
        }
    }
}

fn cycle_sort(sort: &mut Option<MessageSort>, column: Field) {
    let default_dir = column.default_sort_direction();
    *sort = match *sort {
        Some(active) if active.column == column && active.direction == default_dir => {
            Some(MessageSort {
                column,
                direction: default_dir.toggled(),
            })
        }
        Some(active) if active.column == column => None,
        _ => Some(MessageSort {
            column,
            direction: default_dir,
        }),
    };
}

fn compare_rows(
    rows: &[SiftMessage],
    a_idx: usize,
    b_idx: usize,
    sort: MessageSort,
    now: time::OffsetDateTime,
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
        Field::Size => apply_direction(a.body.size().cmp(&b.body.size()), dir),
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
        return match LockCountdown::for_message(message, now) {
            Some(LockCountdown::Expired) => 0,
            Some(LockCountdown::Remaining(_)) | None => 1,
        };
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

fn scan_row_flags(
    rows: &[SiftMessage],
    track_locks: bool,
    now: time::OffsetDateTime,
) -> (bool, u64) {
    let mut has_reason = false;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut saw_lock = false;

    for (idx, row) in rows.iter().enumerate() {
        if row.dead_letter_reason.is_some() {
            has_reason = true;
            if !track_locks {
                break;
            }
        }
        if track_locks && row.lock_token.is_some() {
            saw_lock = true;
            idx.hash(&mut hasher);
            let expired = LockCountdown::for_message(row, now) == Some(LockCountdown::Expired);
            expired.hash(&mut hasher);
        }
    }
    let lock_hash = if saw_lock { hasher.finish() } else { 0 };
    (has_reason, lock_hash)
}

fn ensure_visible_rows(view: &mut MessagesView, now: time::OffsetDateTime) -> (bool, Vec<Field>) {
    let track_locks = !view.table.query.trim().is_empty()
        || matches!(
            view.table.sort,
            Some(MessageSort {
                column: Field::State,
                ..
            })
        );
    let (has_reason, lock_state_hash) = scan_row_flags(&view.rows, track_locks, now);
    let fields = available_fields(has_reason);

    let key = RowCacheKey {
        rows_revision: view.rows_revision,
        rows_ptr: view.rows.as_ptr() as usize,
        rows_len: view.rows.len(),
        first_seq: view.rows.first().map(|row| row.sequence_number),
        last_seq: view.rows.last().map(|row| row.sequence_number),
        has_reason,
        lock_state_hash,
        query: view.table.query.clone(),
        scope: view.table.scope,
        sort: view.table.sort,
        search_body: view.table.search_body,
    };

    if view.row_cache.key.as_ref() != Some(&key) {
        let parsed = ParsedQuery::parse(&view.table.query);
        let mut visible: Vec<usize> = if parsed.is_empty() {
            (0..view.rows.len()).collect()
        } else {
            view.rows
                .iter()
                .enumerate()
                .filter_map(|(index, message)| {
                    parsed
                        .matches(
                            message,
                            &fields,
                            view.table.scope,
                            view.table.search_body,
                            now,
                        )
                        .then_some(index)
                })
                .collect()
        };
        if let Some(sort) = view.table.sort {
            visible.sort_by(|&a, &b| compare_rows(&view.rows, a, b, sort, now));
        }
        view.row_cache.visible = visible;
        view.row_cache.key = Some(key);
        view.row_cache.recompute_count = view.row_cache.recompute_count.saturating_add(1);
    }

    (has_reason, fields)
}

trait TableControls {
    fn show(&mut self, ui: &mut egui::Ui, fields: &[Field]);
}

impl TableControls for MessageTableSettings {
    fn show(&mut self, ui: &mut egui::Ui, fields: &[Field]) {
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("columns-menu")
                .selected_text("Columns")
                .width(64.0)
                .height(380.0)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .show_ui(ui, |ui| {
                    column_checkboxes(ui, self, fields, false);
                    ui.separator();
                    ui.label(egui::RichText::new("Additional columns").weak().small());
                    column_checkboxes(ui, self, fields, true);
                    ui.separator();
                    if ui.button("Default columns").clicked() {
                        self.reset_columns();
                        ui.close();
                    }
                    if ui.button("Show all columns").clicked() {
                        self.show_all_columns(fields);
                        ui.close();
                    }
                })
                .response
                .on_hover_text("Hide or restore columns");
            let scope_label = match self.scope {
                Some(field) if !fields.contains(&field) => {
                    format!("{} (unavailable)", field.title())
                }
                Some(field) => field.title().to_owned(),
                None => "All columns".to_owned(),
            };
            egui::ComboBox::from_id_salt("search-column")
                .selected_text(scope_label)
                .height(320.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.scope, None, "All columns");
                    for field in fields.iter().copied() {
                        ui.selectable_value(&mut self.scope, Some(field), field.title());
                    }
                })
                .response
                .on_hover_text("Choose which loaded column to search");
            ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .desired_width(225.0)
                    .hint_text("Search messages"),
            )
            .on_hover_text(
                "Filter loaded messages (supports prop:key=val, prop:key, body:text); does not query the broker",
            );
            let body_toggle = ui
                .selectable_label(self.search_body, "+ Body")
                .on_hover_text("Also search decoded message body text (up to 64 KiB per message)");
            if body_toggle.clicked() {
                self.search_body = !self.search_body;
            }
            if ui
                .add_enabled(!self.query.is_empty(), egui::Button::new("Clear search"))
                .clicked()
            {
                self.query.clear();
            }
        });
    }
}

fn column_checkboxes(
    ui: &mut egui::Ui,
    settings: &mut MessageTableSettings,
    fields: &[Field],
    opt_in: bool,
) {
    for &field in fields {
        if field.is_opt_in() != opt_in {
            continue;
        }
        let visible_count = fields
            .iter()
            .filter(|f| settings.is_column_visible(**f))
            .count();
        let mut visible =
            (visible_count == 0 && !field.is_opt_in()) || settings.is_column_visible(field);
        if ui
            .add_enabled(
                !visible || visible_count != 1,
                egui::Checkbox::new(&mut visible, field.title()),
            )
            .changed()
        {
            if visible_count == 0 {
                settings.hidden.retain(|f| !fields.contains(f));
            }
            settings.set_column_visible(field, visible);
        }
    }
}

pub(super) fn export_visible_rows(view: &mut MessagesView, now: time::OffsetDateTime) -> &[usize] {
    ensure_visible_rows(view, now);
    &view.row_cache.visible
}

pub(super) fn show(
    ui: &mut egui::Ui,
    view: &mut MessagesView,
    height: f32,
    now: time::OffsetDateTime,
) {
    let has_reason_preview = view
        .rows
        .iter()
        .any(|message| message.dead_letter_reason.is_some());
    let control_fields = available_fields(has_reason_preview);
    let top = ui.cursor().top();
    // Keep the embedded browser demo's compact toolbar; these controls are for desktop.
    if cfg!(not(target_arch = "wasm32")) {
        view.table.show(ui, &control_fields);
    } else if !view.table.query.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.weak("Filtering loaded messages");
            if ui.small_button("Clear search").clicked() {
                view.table.query.clear();
                view.table.scope = None;
            }
        });
    }
    let (_, fields) = ensure_visible_rows(view, now);
    view.selected = view
        .selected
        .filter(|index| view.row_cache.visible.contains(index));
    let filtered = (!view.table.query.trim().is_empty()).then_some(view.row_cache.visible.len());
    show_summary(ui, view, filtered, now);
    let mut columns: Vec<_> = fields
        .iter()
        .copied()
        .filter(|field| view.table.is_column_visible(*field))
        .collect();
    // A saved view can hide every currently available column if its only
    // visible column is DLQ reason. Show a usable grid without changing the view.
    if columns.is_empty() {
        columns.extend(fields.iter().copied().filter(|field| !field.is_opt_in()));
    }
    if columns.is_empty() {
        columns.extend_from_slice(&fields);
    }
    let height = (height - (ui.cursor().top() - top)).max(0.0);
    let checkboxes = view.rows.iter().any(|row| row.lock_token.is_some());
    grid(ui, view, height, &columns, now, checkboxes);
    if !view.loading && view.row_cache.visible.is_empty() {
        ui.label(
            egui::RichText::new(if view.rows.is_empty() {
                "No messages loaded — use Peek."
            } else {
                "No matches — clear search to show all loaded messages."
            })
            .weak(),
        );
    }
}

fn show_summary(
    ui: &mut egui::Ui,
    view: &MessagesView,
    filtered: Option<usize>,
    now: time::OffsetDateTime,
) {
    ui.horizontal_wrapped(|ui| {
        let loaded = view.rows.len();
        let counts = filtered.map_or_else(
            || format!("{loaded} loaded messages"),
            |count| format!("Showing {count} of {loaded} loaded messages"),
        );
        ui.label(egui::RichText::new(counts).strong());
        ui.separator();
        if let Some(message) = view.selected_message() {
            ui.label(format!(
                "Selected: #{} · {}",
                message.sequence_number,
                message.state.label()
            ));
            match LockCountdown::for_message(message, now) {
                Some(LockCountdown::Remaining(seconds)) => {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        format!("Lock: {seconds}s remaining"),
                    );
                }
                Some(LockCountdown::Expired) => {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        "Lock expired · Receive again to settle",
                    );
                }
                None if message.lock_token.is_some() => {
                    ui.colored_label(ui.visuals().warn_fg_color, "Locked · Expiry unavailable");
                }
                None => {}
            }
        } else {
            ui.weak("No message selected");
        }
    });
}

#[allow(clippy::too_many_lines)] // header sorting + virtualized row rendering share layout math
fn grid(
    ui: &mut egui::Ui,
    view: &mut MessagesView,
    height: f32,
    columns: &[Field],
    now: time::OffsetDateTime,
    checkboxes: bool,
) {
    let focus = ui.interact(
        egui::Rect::from_min_size(
            ui.cursor().min,
            egui::vec2(ui.available_width(), HEADER_HEIGHT),
        ),
        ui.make_persistent_id("message-grid-focus"),
        egui::Sense::focusable_noninteractive(),
    );
    focus.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, "Message rows"));
    let active_theme = super::theme::current(ui.ctx());
    let palette = active_theme.palette();
    let scroll_to = navigate(ui, &focus, &view.row_cache.visible, &mut view.selected);
    let start_width = ui.available_width();
    let spacing = ui.spacing().item_spacing.x;
    let gutter = ui.spacing().scroll.allocated_width();
    let selection_width = (EXPORT_COLUMN_WIDTH + spacing)
        + if checkboxes {
            SELECT_COLUMN_WIDTH + spacing
        } else {
            0.0
        };
    let preferred_total = selection_width
        + columns
            .iter()
            .map(|field| field.preferred_width() + spacing)
            .sum::<f32>();
    // There are at most 13 columns; these counts are safely representable as points.
    #[allow(clippy::cast_precision_loss)]
    let extra = (start_width - preferred_total - gutter - 8.0).max(0.0)
        / columns.iter().filter(|field| field.grows()).count().max(1) as f32;
    let mut clicked_sort = None;
    let result = egui::ScrollArea::horizontal()
        .id_salt("message-grid-horizontal")
        .auto_shrink([false, true])
        .scroll_source(egui::scroll_area::ScrollSource {
            drag: egui::scroll_area::DragScroll::Never,
            ..Default::default()
        })
        .show(ui, |ui| {
            let mut table = TableBuilder::new(ui)
                .id_salt((columns, checkboxes))
                .striped(true)
                .resizable(true)
                .sense(egui::Sense::CLICK)
                .min_scrolled_height(0.0)
                .max_scroll_height((height - HEADER_HEIGHT - gutter).max(ROW_HEIGHT))
                .column(Column::exact(EXPORT_COLUMN_WIDTH).clip(true));
            if checkboxes {
                table = table.column(Column::exact(SELECT_COLUMN_WIDTH).clip(true));
            }
            for field in columns {
                let width = field.preferred_width() + if field.grows() { extra } else { 0.0 };
                // Clip after resizing rather than letting the content force widths.
                // A remainder in the last position is never resizable in TableBuilder.
                table = table.column(Column::initial(width).at_least(28.0).clip(true));
            }
            if let Some(position) = scroll_to {
                table = table.scroll_to_row(position, None).animate_scrolling(false);
            }
            let current_sort = view.table.sort;
            table
                .header(HEADER_HEIGHT, |mut row| {
                    row.col(|ui| {
                        ui.strong("Export")
                            .on_hover_text("Choose rows for file export");
                    });
                    if checkboxes {
                        row.col(|ui| {
                            ui.strong("For action").on_hover_text(
                                "Check held locks for settlement or replay. Click the row to inspect it.",
                            );
                        });
                    }
                    for &field in columns {
                        row.col(|ui| {
                            if sort_header_button(ui, field, current_sort) {
                                clicked_sort = Some(field);
                            }
                        });
                    }
                })
                .body(|mut body| {
                    let painter = body.ui_mut().painter().clone();
                    let visible_len = view.row_cache.visible.len();
                    body.rows(ROW_HEIGHT, visible_len, |mut row| {
                        let index = view.row_cache.visible[row.index()];
                        let selected = view.selected == Some(index);
                        row.set_selected(selected);
                        let mut checkbox_clicked = false;
                        let mut selected_cells = egui::Rect::NOTHING;
                        row.col(|ui| {
                            if selected {
                                selected_cells = selected_cells.union(ui.max_rect());
                            }
                            checkbox_clicked = export_checkbox(ui, view, index);
                        });
                        if checkboxes {
                            row.col(|ui| {
                                if selected {
                                    selected_cells = selected_cells.union(ui.max_rect());
                                }
                                checkbox_clicked |= lock_checkbox(ui, view, index, now);
                            });
                        }
                        for field in columns {
                            row.col(|ui| {
                                if selected {
                                    selected_cells = selected_cells.union(ui.max_rect());
                                    let visuals = ui.visuals_mut();
                                    visuals.weak_text_color =
                                        Some(super::theme::rgb(palette.selection_muted));
                                    // The visible state label still identifies a lock or its expiry.
                                    visuals.warn_fg_color = super::theme::rgb(palette.selection_fg);
                                    visuals.error_fg_color = visuals.warn_fg_color;
                                }
                                field.cell(ui, &view.rows[index], now);
                            });
                        }
                        let response = row.response();
                        if selected {
                            painter.rect_stroke(
                                selected_cells,
                                0.0,
                                egui::Stroke::new(1.5, super::theme::rgb(palette.selection_border)),
                                egui::StrokeKind::Inside,
                            );
                        }
                        // The cell checkbox owns its click. Keep the inspected
                        // message separate from either bulk selection.
                        if checkbox_clicked {
                            focus.request_focus();
                        } else if response.clicked() {
                            view.selected = (view.selected != Some(index)).then_some(index);
                            focus.request_focus();
                        }
                    });
                });
            // Leave a few points after the rightmost divider so it can be dragged.
            ui.set_min_width(ui.min_rect().width() + 6.0);
        });
    if let Some(field) = clicked_sort {
        cycle_sort(&mut view.table.sort, field);
        ui.ctx().request_repaint();
    }
    if focus.has_focus() {
        ui.painter().rect_stroke(
            result.inner_rect,
            1.0,
            egui::Stroke::new(1.5, super::theme::rgb(palette.focus_ring)),
            egui::StrokeKind::Inside,
        );
    }
}

const EXPORT_COLUMN_WIDTH: f32 = 51.0;

fn export_checkbox(ui: &mut egui::Ui, view: &mut MessagesView, index: usize) -> bool {
    let sequence = view.rows[index].sequence_number;
    let mut checked = view.export_selection.contains(&sequence);
    let label = format!("Select message #{sequence} for export");
    let response = ui.checkbox(&mut checked, "");
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, checked, &label)
    });
    let changed = response.on_hover_text(label).changed();
    if changed {
        if checked {
            view.export_selection.insert(sequence);
        } else {
            view.export_selection.remove(&sequence);
        }
    }
    changed
}

fn sort_header_button(ui: &mut egui::Ui, field: Field, current: Option<MessageSort>) -> bool {
    let title = field.title();
    let active_dir = current.filter(|s| s.column == field).map(|s| s.direction);
    let display = match active_dir {
        Some(SortDirection::Ascending) => format!("{title} {}", icon(Icon::ArrowUp)),
        Some(SortDirection::Descending) => format!("{title} {}", icon(Icon::ArrowDown)),
        None => title.to_owned(),
    };
    let accessible = match active_dir {
        Some(SortDirection::Ascending) => format!("{title} ↑"),
        Some(SortDirection::Descending) => format!("{title} ↓"),
        None => title.to_owned(),
    };
    let default_dir = field.default_sort_direction();
    let hover = match active_dir {
        Some(dir) if dir == default_dir => match dir.toggled() {
            SortDirection::Ascending => {
                format!("Sorted by {title} descending — click to sort ascending")
            }
            SortDirection::Descending => {
                format!("Sorted by {title} ascending — click to sort descending")
            }
        },
        Some(SortDirection::Ascending) => {
            format!("Sorted by {title} ascending — click to clear sort")
        }
        Some(SortDirection::Descending) => {
            format!("Sorted by {title} descending — click to clear sort")
        }
        None => match default_dir {
            SortDirection::Ascending => format!("Sort by {title} ascending"),
            SortDirection::Descending => format!("Sort by {title} descending"),
        },
    };
    let bg_slot = ui.painter().add(egui::Shape::Noop);
    let response = ui
        .add(
            egui::Label::new(egui::RichText::new(display).strong())
                .truncate()
                .selectable(false)
                .sense(egui::Sense::click()),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(hover);
    if response.hovered() {
        ui.painter().set(
            bg_slot,
            egui::Shape::rect_filled(
                response.rect.expand2(egui::vec2(2.0, 1.0)),
                2.0,
                ui.visuals().widgets.hovered.weak_bg_fill,
            ),
        );
    }
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &accessible));
    response.clicked()
}

fn lock_checkbox(
    ui: &mut egui::Ui,
    view: &mut MessagesView,
    index: usize,
    now: time::OffsetDateTime,
) -> bool {
    let message = &view.rows[index];
    let lock = message.lock_token.as_deref();
    let mut checked = lock.is_some_and(|lock| view.checked_locks.contains(lock));
    let label = format!("Select message #{}", message.sequence_number);
    let busy = view.loading || view.replay_pending || view.lock_operation_pending();
    let response = ui.add_enabled(
        !busy && (checked || replay_lock(message, now).is_some()),
        egui::Checkbox::without_text(&mut checked),
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::Checkbox,
            response.enabled(),
            checked,
            &label,
        )
    });
    let clicked = response.clicked();
    response
        .on_hover_text(label)
        .on_disabled_hover_text(if busy {
            "Wait for the current operation to finish."
        } else if lock.is_some() {
            "Lock expired. Use Receive with lock to obtain a new lock."
        } else {
            "This row has no lock. Use Receive with lock to check it for actions."
        });
    if clicked && let Some(lock) = lock {
        if checked {
            view.checked_locks.insert(lock.to_owned());
        } else {
            view.checked_locks.remove(lock);
        }
        ui.ctx().request_repaint();
    }
    clicked
}

fn navigate(
    ui: &egui::Ui,
    focus: &egui::Response,
    visible: &[usize],
    selected: &mut Option<usize>,
) -> Option<usize> {
    if !focus.has_focus() || !ui.memory(|memory| memory.is_above_modal_layer(ui.layer_id())) {
        return None;
    }
    ui.memory_mut(|memory| {
        memory.set_focus_lock_filter(
            focus.id,
            egui::EventFilter {
                vertical_arrows: true,
                ..Default::default()
            },
        );
    });
    let mut position = selected.and_then(|index| visible.iter().position(|&item| item == index));
    let mut moved = false;
    ui.input_mut(|input| {
        let last = visible.len().saturating_sub(1);
        input.events.retain(|event| {
            if let egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = event
                && *modifiers == egui::Modifiers::NONE
            {
                match key {
                    egui::Key::ArrowUp => {
                        position = Some(position.map_or(last, |p| p.saturating_sub(1)));
                    }
                    egui::Key::ArrowDown => {
                        position = Some(position.map_or(0, |p| (p + 1).min(last)));
                    }
                    _ => return true,
                }
                moved = true;
                return false;
            }
            true
        });
    });
    if !moved {
        return None;
    }
    // The first key immediately after a click can arrive before egui installs
    // the focus filter; don't let its default directional focus navigation run.
    ui.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
    *selected = position.and_then(|p| visible.get(p).copied());
    position.filter(|_| selected.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(seq: i64) -> SiftMessage {
        SiftMessage {
            sequence_number: seq,
            message_id: Some(format!("msg-{seq:04}")),
            subject: Some(format!("subject-{seq}")),
            content_type: Some("application/json".into()),
            correlation_id: None,
            session_id: None,
            partition_key: None,
            reply_to_session_id: None,
            reply_to: None,
            to: None,
            enqueued_time: Some(time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(seq)),
            expires_at: None,
            scheduled_enqueue_time: None,
            enqueued_sequence_number: None,
            time_to_live: None,
            delivery_count: Some(1),
            state: MessageState::Active,
            lock_token: None,
            locked_until: None,
            dead_letter_reason: None,
            dead_letter_error_description: None,
            dead_letter_source: None,
            application_properties: Vec::new(),
            body: sift_core::body::decode(format!(r#"{{"seq":{seq}}}"#).into_bytes()),
        }
    }

    #[test]
    fn sorting_orders_numeric_timestamp_and_text_columns_with_missing_last() {
        let base = time::OffsetDateTime::UNIX_EPOCH + time::Duration::hours(10);
        let mut a = message(30);
        a.delivery_count = Some(5);
        a.body = sift_core::body::decode(b"small".to_vec());
        a.session_id = Some("beta".into());
        a.scheduled_enqueue_time = Some(base + time::Duration::minutes(20));

        let mut b = message(10);
        b.delivery_count = Some(12);
        b.body = sift_core::body::decode(vec![b'x'; 2048]);
        b.session_id = None;
        b.scheduled_enqueue_time = None;

        let mut c = message(20);
        c.delivery_count = Some(5); // ties with `a` -> tie-break by sequence_number (20 < 30)
        c.body = sift_core::body::decode(vec![b'y'; 512]);
        c.session_id = Some("Alpha".into());
        c.scheduled_enqueue_time = Some(base + time::Duration::minutes(5));

        let mut view = MessagesView::new(100);
        view.replace_rows(vec![a, b, c]);
        let now = time::OffsetDateTime::now_utc();

        // Deliveries desc: 12 (seq 10), then tie 5 -> seq 20 before seq 30.
        view.table.sort = Some(MessageSort {
            column: Field::Deliveries,
            direction: SortDirection::Descending,
        });
        ensure_visible_rows(&mut view, now);
        let seqs = |v: &MessagesView| -> Vec<i64> {
            v.row_cache
                .visible_rows()
                .iter()
                .map(|&i| v.rows[i].sequence_number)
                .collect()
        };
        assert_eq!(seqs(&view), vec![10, 20, 30]);

        // Size desc: 2048 (seq 10), 512 (seq 20), 5 (seq 30).
        view.table.sort = Some(MessageSort {
            column: Field::Size,
            direction: SortDirection::Descending,
        });
        ensure_visible_rows(&mut view, now);
        assert_eq!(seqs(&view), vec![10, 20, 30]);

        // SessionId asc & desc: missing `None` (seq 10) stays last in both directions.
        view.table.sort = Some(MessageSort {
            column: Field::SessionId,
            direction: SortDirection::Ascending,
        });
        ensure_visible_rows(&mut view, now);
        assert_eq!(seqs(&view), vec![20, 30, 10]);

        view.table.sort = Some(MessageSort {
            column: Field::SessionId,
            direction: SortDirection::Descending,
        });
        ensure_visible_rows(&mut view, now);
        assert_eq!(seqs(&view), vec![30, 20, 10]);

        // ScheduledEnqueueTime asc: +5m (seq 20), +20m (seq 30), None (seq 10).
        view.table.sort = Some(MessageSort {
            column: Field::ScheduledEnqueueTime,
            direction: SortDirection::Ascending,
        });
        ensure_visible_rows(&mut view, now);
        assert_eq!(seqs(&view), vec![20, 30, 10]);
    }

    #[test]
    fn prop_and_body_filters_match_case_insensitively_and_compose() {
        let mut m1 = message(1);
        m1.application_properties = vec![
            ("Tenant".into(), "Acme-Prod".into()),
            ("RetryCount".into(), "3".into()),
            ("Failure".into(), "Gateway timed out".into()),
        ];
        m1.body = sift_core::body::decode(br#"{"orderId":"ORD-9001","status":"FAILED"}"#.to_vec());

        let mut m2 = message(2);
        m2.application_properties = vec![("Tenant".into(), "Globex".into())];
        m2.body = sift_core::body::decode(br#"{"orderId":"ORD-9002","status":"ok"}"#.to_vec());

        let mut m3 = message(3);
        m3.body = sift_core::body::decode(b"plain text timeout marker".to_vec());

        let mut view = MessagesView::new(100);
        view.replace_rows(vec![m1, m2, m3]);
        let now = time::OffsetDateTime::now_utc();
        let matched = |v: &mut MessagesView| -> Vec<i64> {
            ensure_visible_rows(v, now);
            v.row_cache
                .visible_rows()
                .iter()
                .map(|&i| v.rows[i].sequence_number)
                .collect()
        };

        // prop:key=val (case-insensitive key exact, value substring)
        view.table.query = "prop:tenant=acme".into();
        assert_eq!(matched(&mut view), vec![1]);

        // prop:key (case-insensitive key substring)
        view.table.query = "prop:retry".into();
        assert_eq!(matched(&mut view), vec![1]);

        // Quoted value with space
        view.table.query = r#"prop:failure="timed out""#.into();
        assert_eq!(matched(&mut view), vec![1]);

        // body: substring (matches compact JSON too!)
        view.table.query = r#"body:"orderId":"ORD-9002""#.into();
        assert_eq!(matched(&mut view), vec![2]);

        // Composed prop: + body:
        view.table.query = "prop:tenant=acme body:failed".into();
        assert_eq!(matched(&mut view), vec![1]);

        // Plain-text + Body toggle
        view.table.query = "timeout marker".into();
        view.table.search_body = false;
        assert_eq!(matched(&mut view), Vec::<i64>::new());

        view.table.search_body = true;
        assert_eq!(matched(&mut view), vec![3]);
    }

    #[test]
    fn large_batch_cache_avoids_per_frame_recomputation_across_2500_rows() {
        let count = 2_500_i64;
        let rows: Vec<SiftMessage> = (0..count)
            .map(|i| {
                let mut m = message(i);
                m.delivery_count = Some(u32::try_from((i * 7) % 19).expect("small modulo"));
                m.session_id = Some(format!("session-{:03}", i % 50));
                m.application_properties = vec![
                    (
                        "tenant".into(),
                        if i % 5 == 0 {
                            "acme".into()
                        } else {
                            "contoso".into()
                        },
                    ),
                    ("tier".into(), "gold".into()),
                ];
                let payload = if i % 10 == 0 {
                    format!(r#"{{"order":"ORD-{i}","error":"checkout_timeout"}}"#)
                } else {
                    format!(r#"{{"order":"ORD-{i}","status":"ok"}}"#)
                };
                m.body = sift_core::body::decode(payload.into_bytes());
                m
            })
            .collect();

        let mut view = MessagesView::new(100);
        view.replace_rows(rows);
        view.table.sort = Some(MessageSort {
            column: Field::Deliveries,
            direction: SortDirection::Descending,
        });
        view.table.query = "prop:tenant=acme body:checkout_timeout".into();

        let ctx = egui::Context::default();
        crate::icons::install(&ctx);
        let now = time::OffsetDateTime::now_utc();

        // First frame computes filter + sort once.
        let render_frame = |view: &mut MessagesView| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1100.0, 600.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run_ui(input, |ui| {
                show(ui, view, 500.0, now);
            });
        };

        render_frame(&mut view);
        assert_eq!(view.row_cache.recompute_count(), 1);
        assert_eq!(view.row_cache.visible_rows().len(), 250);
        // Verify sorted order (highest delivery count first).
        let deliveries: Vec<u32> = view
            .row_cache
            .visible_rows()
            .iter()
            .map(|&idx| view.rows[idx].delivery_count.unwrap_or(0))
            .collect();
        assert!(deliveries.windows(2).all(|w| w[0] >= w[1]));

        // 30 idle frames (including changing selection) must not recompute sort or filter.
        for frame in 0..30 {
            if frame == 10 {
                view.selected = view.row_cache.visible_rows().first().copied();
            }
            render_frame(&mut view);
        }
        assert_eq!(
            view.row_cache.recompute_count(),
            1,
            "idle and selection frames must reuse cached sorted/filtered indices"
        );

        // Changing sort triggers exactly one recomputation.
        view.table.sort = Some(MessageSort {
            column: Field::Sequence,
            direction: SortDirection::Descending,
        });
        render_frame(&mut view);
        assert_eq!(view.row_cache.recompute_count(), 2);
        assert_eq!(
            view.rows[view.row_cache.visible_rows()[0]].sequence_number,
            2490
        );
        for _ in 0..10 {
            render_frame(&mut view);
        }
        assert_eq!(view.row_cache.recompute_count(), 2);

        // Changing query triggers exactly one recomputation.
        view.table.query = "prop:tenant=acme".into();
        render_frame(&mut view);
        assert_eq!(view.row_cache.recompute_count(), 3);
        assert_eq!(view.row_cache.visible_rows().len(), 500);
    }

    #[test]
    fn bounded_body_search_scans_prefix_without_stalling_on_large_payload() {
        let mut msg = message(1);
        let mut huge = String::with_capacity(MAX_BODY_SEARCH_BYTES + 1024);
        huge.push_str("prefix-marker ");
        huge.push_str(&"a".repeat(MAX_BODY_SEARCH_BYTES));
        huge.push_str(" tail-past-bound");
        msg.body = sift_core::body::decode(huge.into_bytes());

        assert!(body_matches(&msg, "prefix-marker"));
        assert!(!body_matches(&msg, "tail-past-bound"));
    }

    #[test]
    fn hovering_sortable_header_paints_highlight_behind_text() {
        let ctx = egui::Context::default();
        crate::icons::install(&ctx);
        let run = |pointer: Option<egui::Pos2>| {
            let mut events = Vec::new();
            if let Some(pos) = pointer {
                events.push(egui::Event::PointerMoved(pos));
            }
            let mut rect = egui::Rect::NOTHING;
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(400.0, 120.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let response = ui.scope(|ui| {
                        let _ = sort_header_button(ui, Field::Sequence, None);
                    });
                    rect = response.response.rect;
                },
            );
            (output, rect)
        };

        let (_, rect) = run(None);
        let (hovered_output, _) = run(Some(rect.center()));
        let hover_fill = ctx.global_style().visuals.widgets.hovered.weak_bg_fill;

        let mut flat = Vec::new();
        for clipped in &hovered_output.shapes {
            match &clipped.shape {
                egui::Shape::Vec(nested) => flat.extend(nested.iter()),
                other => flat.push(other),
            }
        }
        let bg_pos = flat
            .iter()
            .position(|shape| matches!(shape, egui::Shape::Rect(r) if r.fill == hover_fill))
            .expect("hover background rect must be painted");
        let text_pos = flat
            .iter()
            .position(|shape| matches!(shape, egui::Shape::Text(t) if t.galley.text() == "Seq"))
            .expect("header label text must be painted");
        assert!(
            bg_pos < text_pos,
            "hover fill (index {bg_pos}) must paint behind header text (index {text_pos})"
        );
    }

    #[test]
    fn selected_message_paints_an_outline_even_without_grid_focus() {
        use super::super::theme::{ThemeCache, rgb};
        use sift_core::config::ThemePreference;
        let ctx = egui::Context::default();
        let (theme, _) = ThemeCache::default().sync(
            &ctx,
            ThemePreference::Light,
            "sift-dark",
            "high-contrast-light",
            &[],
            None,
        );
        let mut view = MessagesView::new(20);
        view.replace_rows(vec![message(1), message(2)]);
        view.selected = Some(1);
        let now = time::OffsetDateTime::UNIX_EPOCH;
        let columns = [Field::Sequence, Field::Subject];
        ensure_visible_rows(&mut view, now);
        let render = |view: &mut MessagesView| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(420.0, 160.0),
                    )),
                    ..egui::RawInput::default()
                },
                |ui| grid(ui, view, 120.0, &columns, now, false),
            )
        };
        let _ = render(&mut view);
        let output = render(&mut view);
        let outlined: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|clipped| {
                if let egui::Shape::Rect(rect) = &clipped.shape
                    && rect.stroke.color == rgb(theme.palette().selection_border)
                {
                    Some(rect.rect)
                } else {
                    None
                }
            })
            .collect();
        assert!(
            outlined
                .iter()
                .any(|rect| { (rect.height() - ROW_HEIGHT).abs() < 1.0 && rect.width() > 200.0 }),
            "expected a row-wide outline, painted {outlined:?}"
        );
    }

    #[test]
    fn cache_invalidates_when_lock_expires_for_state_sort_and_lock_search() {
        let deadline = time::OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(100);
        let mut first = message(1);
        first.lock_token = Some("lock-1".into());
        first.locked_until = Some(deadline + time::Duration::seconds(60));

        let mut second = message(2);
        second.lock_token = Some("lock-2".into());
        second.locked_until = Some(deadline);

        let mut view = MessagesView::new(100);
        view.replace_rows(vec![first, second]);
        view.table.sort = Some(MessageSort {
            column: Field::State,
            direction: SortDirection::Ascending,
        });

        // Before deadline: both locks are active, cache hits across advancing timestamps.
        ensure_visible_rows(&mut view, deadline - time::Duration::seconds(10));
        assert_eq!(view.row_cache.recompute_count(), 1);
        assert_eq!(view.row_cache.visible_rows(), &[0, 1]);
        ensure_visible_rows(&mut view, deadline - time::Duration::seconds(1));
        assert_eq!(view.row_cache.recompute_count(), 1);

        // At deadline: second lock expires (rank 0) and moves ahead of first (rank 1).
        ensure_visible_rows(&mut view, deadline);
        assert_eq!(view.row_cache.recompute_count(), 2);
        assert_eq!(view.row_cache.visible_rows(), &[1, 0]);

        // "lock expired" query also invalidates cleanly across the deadline.
        view.table.sort = None;
        view.table.query = "lock expired".into();
        ensure_visible_rows(&mut view, deadline - time::Duration::seconds(5));
        assert_eq!(view.row_cache.visible_rows(), &[] as &[usize]);
        ensure_visible_rows(&mut view, deadline);
        assert_eq!(view.row_cache.visible_rows(), &[1]);
    }
}
