//! Per-entity opt-in count freshness polling, staleness/error indicators, and
//! short active/dead-letter count trends.
//!
//! Count polling is strictly read-only management traffic (`Command::GetEntity`)
//! and is kept separate from AMQP message receive/PeekLock state so refreshing
//! counts never disturbs loaded messages, active lock tokens, or row selection.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::Duration;

use egui::{
    Color32, Pos2, Rect, RichText, Sense, Shape, Stroke, TextFormat, Vec2, text::LayoutJob,
};
use sift_backend::{EntityInfo, EntityPath};

use crate::icons::{Icon, icon};
use crate::state::{AppAction, AutoRefresh, ScopedEntity};

/// Maximum number of recent management count snapshots kept per entity tab.
pub const MAX_TREND_SAMPLES: usize = 24;

/// Maximum inline error length before truncating (full detail stays in hover text).
const MAX_INLINE_ERROR_CHARS: usize = 96;

/// One management-API snapshot of an entity's active and dead-letter counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CountSample {
    pub active: i64,
    pub dead_letter: i64,
}

impl CountSample {
    /// Extract active and dead-letter counts from a queue or subscription.
    /// Topics and rules do not carry message-count queues, so they return `None`.
    #[must_use]
    pub fn from_entity_info(info: &EntityInfo) -> Option<Self> {
        match info {
            EntityInfo::Queue(queue) => Some(Self {
                active: queue.runtime.count_details.active,
                dead_letter: queue.runtime.count_details.dead_letter,
            }),
            EntityInfo::Subscription(subscription) => Some(Self {
                active: subscription.runtime.count_details.active,
                dead_letter: subscription.runtime.count_details.dead_letter,
            }),
            EntityInfo::Topic(_) | EntityInfo::Rule(_) => None,
        }
    }
}

/// Whether an entity path supports per-entity count freshness polling and trends.
#[must_use]
pub fn supports_count_freshness(path: &EntityPath) -> bool {
    matches!(path, EntityPath::Queue(_) | EntityPath::Subscription { .. })
}

/// Signed count change between two samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CountDelta {
    pub active: i64,
    pub dead_letter: i64,
}

/// Summary statistics for one count series (active or dead-letter).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeriesSummary {
    pub latest: i64,
    /// Change from the immediately preceding sample (`latest - previous`).
    pub last_delta: Option<i64>,
    /// Net change across the retained trend window (`latest - oldest`).
    pub window_delta: Option<i64>,
    pub min: i64,
    pub max: i64,
    pub samples: usize,
}

/// Bounded ring buffer of recent management count snapshots for one entity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountHistory {
    samples: VecDeque<CountSample>,
    capacity: usize,
}

impl Default for CountHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl CountHistory {
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(MAX_TREND_SAMPLES)
    }

    /// Create a history buffer with at least one slot.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            samples: VecDeque::with_capacity(capacity),
            capacity,
        }
    }

    pub fn push(&mut self, sample: CountSample) {
        if self.samples.len() >= self.capacity {
            let _ = self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    #[must_use]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[must_use]
    pub fn samples(&self) -> &VecDeque<CountSample> {
        &self.samples
    }

    #[must_use]
    pub fn latest(&self) -> Option<CountSample> {
        self.samples.back().copied()
    }

    /// Delta between the two most recent samples, or `None` with fewer than two samples.
    #[must_use]
    pub fn last_delta(&self) -> Option<CountDelta> {
        let len = self.samples.len();
        if len < 2 {
            return None;
        }
        let previous = self.samples[len - 2];
        let current = self.samples[len - 1];
        Some(CountDelta {
            active: current.active.saturating_sub(previous.active),
            dead_letter: current.dead_letter.saturating_sub(previous.dead_letter),
        })
    }

    /// Net delta from the oldest retained sample to the latest sample.
    #[must_use]
    pub fn window_delta(&self) -> Option<CountDelta> {
        if self.samples.len() < 2 {
            return None;
        }
        let oldest = *self.samples.front()?;
        let current = *self.samples.back()?;
        Some(CountDelta {
            active: current.active.saturating_sub(oldest.active),
            dead_letter: current.dead_letter.saturating_sub(oldest.dead_letter),
        })
    }

    #[must_use]
    pub fn active_summary(&self) -> Option<SeriesSummary> {
        self.summarize(|sample| sample.active)
    }

    #[must_use]
    pub fn dead_letter_summary(&self) -> Option<SeriesSummary> {
        self.summarize(|sample| sample.dead_letter)
    }

    #[must_use]
    pub fn active_values(&self) -> Vec<i64> {
        self.samples.iter().map(|sample| sample.active).collect()
    }

    #[must_use]
    pub fn dead_letter_values(&self) -> Vec<i64> {
        self.samples
            .iter()
            .map(|sample| sample.dead_letter)
            .collect()
    }

    fn summarize(&self, select: impl Fn(CountSample) -> i64) -> Option<SeriesSummary> {
        let first = *self.samples.front()?;
        let latest = select(*self.samples.back()?);
        let mut min = select(first);
        let mut max = min;
        for &sample in &self.samples {
            let value = select(sample);
            min = min.min(value);
            max = max.max(value);
        }
        let len = self.samples.len();
        let last_delta = (len >= 2).then(|| latest.saturating_sub(select(self.samples[len - 2])));
        let window_delta = (len >= 2).then(|| latest.saturating_sub(select(first)));
        Some(SeriesSummary {
            latest,
            last_delta,
            window_delta,
            min,
            max,
            samples: len,
        })
    }
}

/// Scheduling verdict produced each frame for an open, visible entity tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickOutcome {
    /// Auto-refresh is off; no background wakeup needed.
    Idle,
    /// The polling interval has elapsed and no refresh is in flight.
    RefreshNow,
    /// Wake again after this delay to update the age readout or trigger the next poll.
    Wait(Duration),
}

/// Per-entity count refresh cadence, freshness metadata, error state, and
/// bounded short count history. Uses egui's monotonic frame clock (seconds) so
/// scheduling works identically on native, wasm32, and deterministic UI tests.
#[derive(Debug, Clone, Default)]
pub struct EntityFreshness {
    pub auto_refresh: AutoRefresh,
    pub last_success_at: Option<f64>,
    pub next_refresh_at: Option<f64>,
    pub refreshing: bool,
    pub last_error: Option<String>,
    pub last_error_at: Option<f64>,
    pub history: CountHistory,
}

impl EntityFreshness {
    /// Update the opt-in auto-refresh cadence and arm (or clear) the next poll.
    pub fn set_auto_refresh(&mut self, cadence: AutoRefresh, now: f64) {
        self.auto_refresh = cadence;
        if self.refreshing {
            self.next_refresh_at = None;
        } else {
            self.arm_next_refresh(now);
        }
    }

    /// Turn off auto-refresh (e.g. when the operator closes the tab or detached window).
    pub fn disable_auto_refresh(&mut self) {
        self.auto_refresh = AutoRefresh::Off;
        self.next_refresh_at = None;
    }

    /// Mark a management refresh as in flight so overlapping polls are not dispatched.
    pub fn begin_refresh(&mut self) {
        self.refreshing = true;
        self.next_refresh_at = None;
    }

    /// Record a successful management refresh, clearing any prior stale error
    /// and appending the new count snapshot to the bounded trend history.
    pub fn record_success(&mut self, sample: Option<CountSample>, now: f64) {
        self.refreshing = false;
        self.last_success_at = Some(now);
        self.last_error = None;
        self.last_error_at = None;
        if let Some(sample) = sample {
            self.history.push(sample);
        }
        self.arm_next_refresh(now);
    }

    /// Record a management refresh failure without discarding `last_success_at`
    /// or previously collected count samples.
    pub fn record_error(&mut self, error: String, now: f64) {
        self.refreshing = false;
        self.last_error = Some(error);
        self.last_error_at = Some(now);
        self.arm_next_refresh(now);
    }

    /// Clear history and transient state when a namespace reconnects so samples
    /// from an earlier connection are never mixed with the new one.
    pub fn on_reconnect(&mut self) {
        self.refreshing = false;
        self.last_success_at = None;
        self.next_refresh_at = None;
        self.last_error = None;
        self.last_error_at = None;
        self.history.clear();
    }

    /// Seed the initial sample once when an entity snapshot is already loaded
    /// outside the normal `Event::Entity` path (for example in fixture views),
    /// never while a management refresh is already in flight.
    pub fn ensure_baseline(&mut self, sample: CountSample, now: f64) {
        if !self.refreshing && self.last_success_at.is_none() && self.history.is_empty() {
            self.last_success_at = Some(now);
            self.history.push(sample);
        }
    }

    /// Seconds elapsed since the last successful count read.
    #[must_use]
    pub fn age_secs(&self, now: f64) -> Option<f64> {
        self.last_success_at.map(|at| {
            let elapsed = now - at;
            if elapsed.is_finite() && elapsed > 0.0 {
                elapsed
            } else {
                0.0
            }
        })
    }

    /// Human-readable freshness text such as `"Updated just now"` or `"Updated 12s ago"`.
    #[must_use]
    pub fn age_label(&self, now: f64) -> Option<String> {
        self.age_secs(now).map(format_age)
    }

    /// Remaining time until the next scheduled auto-refresh, if armed.
    #[must_use]
    pub fn next_refresh_in(&self, now: f64) -> Option<Duration> {
        let next = self.next_refresh_at?;
        let remaining = next - now;
        if !remaining.is_finite() || remaining <= 0.0 {
            Some(Duration::ZERO)
        } else {
            Some(Duration::from_secs_f64(remaining))
        }
    }

    /// Next repaint delay needed while auto-refresh is enabled so the freshness
    /// age ticks smoothly and the next scheduled poll fires on time. Overdue
    /// (`Duration::ZERO`) poll deadlines are handled by the controller's `tick`
    /// rather than scheduling a `0ms` widget repaint busy-loop.
    #[must_use]
    pub fn repaint_delay(&self, now: f64) -> Option<Duration> {
        if self.auto_refresh == AutoRefresh::Off {
            return None;
        }
        let age_delay = self.age_secs(now).map(next_age_tick_delay);
        let poll_delay = if self.refreshing {
            None
        } else {
            self.next_refresh_in(now).filter(|delay| !delay.is_zero())
        };
        match (age_delay, poll_delay) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => Some(Duration::from_secs(1)),
        }
    }

    /// Evaluate whether a visible entity tab should poll now or wait.
    pub fn tick(&mut self, now: f64, in_flight: bool) -> TickOutcome {
        if self.auto_refresh == AutoRefresh::Off {
            return TickOutcome::Idle;
        }
        if in_flight || self.refreshing {
            return TickOutcome::Wait(
                self.age_secs(now)
                    .map_or(Duration::from_secs(1), next_age_tick_delay),
            );
        }
        let Some(next) = self.next_refresh_at else {
            self.arm_next_refresh(now);
            return self
                .repaint_delay(now)
                .map_or(TickOutcome::Idle, TickOutcome::Wait);
        };
        if now >= next {
            TickOutcome::RefreshNow
        } else {
            self.repaint_delay(now)
                .map_or(TickOutcome::Idle, TickOutcome::Wait)
        }
    }

    fn arm_next_refresh(&mut self, now: f64) {
        self.next_refresh_at = self
            .auto_refresh
            .interval()
            .map(|interval| now + interval.as_secs_f64());
    }
}

/// Format elapsed seconds since the last successful refresh.
#[must_use]
pub fn format_age(elapsed_secs: f64) -> String {
    let clamped = if elapsed_secs.is_finite() && elapsed_secs > 0.0 {
        elapsed_secs
    } else {
        0.0
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let secs = clamped.floor() as u64;
    if secs == 0 {
        "Updated just now".to_owned()
    } else if secs < 60 {
        format!("Updated {secs}s ago")
    } else if secs < 3_600 {
        format!("Updated {}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("Updated {}h ago", secs / 3_600)
    } else {
        format!("Updated {}d ago", secs / 86_400)
    }
}

/// Format a signed count delta (`+4`, `-2`, or `0`).
#[must_use]
pub fn format_delta(delta: i64) -> String {
    if delta > 0 {
        format!("+{delta}")
    } else {
        delta.to_string()
    }
}

/// Short countdown formatting for hover tooltips (`18s`, `2m 10s`).
#[must_use]
pub fn format_duration_short(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem}s")
        }
    }
}

fn next_age_tick_delay(elapsed_secs: f64) -> Duration {
    let clamped = if elapsed_secs.is_finite() && elapsed_secs > 0.0 {
        elapsed_secs
    } else {
        0.0
    };
    if clamped < 60.0 {
        let to_next_sec = (1.0 - clamped.fract()).clamp(0.05, 1.0);
        Duration::from_secs_f64(to_next_sec)
    } else if clamped < 3_600.0 {
        let rem = clamped % 60.0;
        let to_next_min = (60.0 - rem).clamp(0.25, 60.0);
        Duration::from_secs_f64(to_next_min)
    } else {
        Duration::from_secs(60)
    }
}

/// Convert a count series into screen-space polyline coordinates inside `rect`.
#[must_use]
pub fn sparkline_points(values: &[i64], rect: Rect) -> Vec<Pos2> {
    if values.is_empty() || !rect.is_positive() {
        return Vec::new();
    }
    let pad_x = 3.0_f32.min(rect.width() * 0.2);
    let pad_y = 3.0_f32.min(rect.height() * 0.2);
    let inner = rect.shrink2(Vec2::new(pad_x, pad_y));
    if values.len() == 1 {
        return vec![Pos2::new(inner.right(), inner.center().y)];
    }

    let mut min = values[0];
    let mut max = values[0];
    for &value in &values[1..] {
        min = min.min(value);
        max = max.max(value);
    }
    let span = max.abs_diff(min);
    #[allow(clippy::cast_precision_loss)] // Series length is bounded by MAX_TREND_SAMPLES.
    let step_denom = (values.len() - 1) as f32;

    values
        .iter()
        .enumerate()
        .map(|(index, &value)| {
            #[allow(clippy::cast_precision_loss)]
            let x_frac = index as f32 / step_denom;
            let x = egui::lerp(inner.left()..=inner.right(), x_frac);
            let y = if span == 0 {
                inner.center().y
            } else {
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let y_frac = (value.abs_diff(min) as f64 / span as f64) as f32;
                egui::lerp(inner.bottom()..=inner.top(), y_frac.clamp(0.0, 1.0))
            };
            Pos2::new(x, y)
        })
        .collect()
}

// ---- Theme-aware palette & widgets ------------------------------------------

#[derive(Clone, Copy)]
struct FreshnessPalette {
    active_stroke: Color32,
    active_fill: Color32,
    active_up_ink: Color32,
    active_down_ink: Color32,
    dlq_stroke: Color32,
    dlq_fill: Color32,
    dlq_up_ink: Color32,
    dlq_down_ink: Color32,
    neutral_stroke: Color32,
    neutral_fill: Color32,
    stale_ink: Color32,
    stale_fill: Color32,
    guide_stroke: Color32,
}

impl FreshnessPalette {
    fn from_visuals(visuals: &egui::Visuals) -> Self {
        if visuals.dark_mode {
            Self {
                active_stroke: Color32::from_rgb(92, 198, 218),
                active_fill: Color32::from_rgba_unmultiplied(92, 198, 218, 42),
                active_up_ink: Color32::from_rgb(130, 218, 234),
                active_down_ink: Color32::from_rgb(138, 214, 168),
                dlq_stroke: Color32::from_rgb(246, 178, 76),
                dlq_fill: Color32::from_rgba_unmultiplied(246, 178, 76, 46),
                dlq_up_ink: Color32::from_rgb(255, 152, 134),
                dlq_down_ink: Color32::from_rgb(138, 214, 168),
                neutral_stroke: Color32::from_rgb(138, 146, 156),
                neutral_fill: Color32::from_rgba_unmultiplied(138, 146, 156, 26),
                stale_ink: Color32::from_rgb(255, 199, 201),
                stale_fill: Color32::from_rgb(102, 39, 48),
                guide_stroke: Color32::from_rgba_unmultiplied(255, 255, 255, 22),
            }
        } else {
            Self {
                active_stroke: Color32::from_rgb(16, 118, 148),
                active_fill: Color32::from_rgba_unmultiplied(16, 118, 148, 34),
                active_up_ink: Color32::from_rgb(14, 102, 128),
                active_down_ink: Color32::from_rgb(24, 122, 72),
                dlq_stroke: Color32::from_rgb(186, 104, 12),
                dlq_fill: Color32::from_rgba_unmultiplied(186, 104, 12, 36),
                dlq_up_ink: Color32::from_rgb(176, 42, 38),
                dlq_down_ink: Color32::from_rgb(24, 122, 72),
                neutral_stroke: Color32::from_rgb(120, 128, 138),
                neutral_fill: Color32::from_rgba_unmultiplied(120, 128, 138, 22),
                stale_ink: Color32::from_rgb(122, 24, 37),
                stale_fill: Color32::from_rgb(255, 218, 221),
                guide_stroke: Color32::from_rgba_unmultiplied(0, 0, 0, 22),
            }
        }
    }
}

#[derive(Clone, Copy)]
enum TrendKind {
    Active,
    DeadLetter,
}

/// Overview freshness & short count trend panel shown directly beneath the
/// count chips for queues and subscriptions.
pub fn show_overview_panel(
    ui: &mut egui::Ui,
    scoped: &ScopedEntity,
    current: CountSample,
    freshness: &mut EntityFreshness,
    now: f64,
    actions: &mut Vec<AppAction>,
) {
    freshness.ensure_baseline(current, now);
    if let Some(delay) = freshness.repaint_delay(now) {
        ui.ctx().request_repaint_after(delay);
    }

    let palette = FreshnessPalette::from_visuals(ui.visuals());

    egui::Frame::group(ui.style())
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Auto-refresh:");
                cadence_selector(ui, "entity-auto-refresh", freshness, now, None);
                ui.separator();
                freshness_status(ui, freshness, now, palette, false);
                if freshness.auto_refresh != AutoRefresh::Off {
                    ui.separator();
                    ui.label(RichText::new("counts only · management API").weak().small());
                }
            });

            if let Some(error) = freshness.last_error.clone() {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    stale_badge(ui, palette).on_hover_text(&error);
                    let summary = truncate_inline(&error, MAX_INLINE_ERROR_CHARS);
                    ui.colored_label(ui.visuals().error_fg_color, summary)
                        .on_hover_text(&error);
                    if ui
                        .small_button("Retry")
                        .on_hover_text("Retry management count refresh")
                        .clicked()
                    {
                        actions.push(AppAction::RefreshEntity(scoped.clone()));
                    }
                });
            }

            ui.add_space(6.0);
            let active_values = freshness.history.active_values();
            let dlq_values = freshness.history.dead_letter_values();
            let active_summary = freshness.history.active_summary().unwrap_or(SeriesSummary {
                latest: current.active,
                last_delta: None,
                window_delta: None,
                min: current.active,
                max: current.active,
                samples: 1,
            });
            let dlq_summary = freshness
                .history
                .dead_letter_summary()
                .unwrap_or(SeriesSummary {
                    latest: current.dead_letter,
                    last_delta: None,
                    window_delta: None,
                    min: current.dead_letter,
                    max: current.dead_letter,
                    samples: 1,
                });

            ui.horizontal_wrapped(|ui| {
                overview_trend_card(
                    ui,
                    "Active trend",
                    TrendKind::Active,
                    active_summary,
                    &active_values,
                    palette,
                );
                overview_trend_card(
                    ui,
                    "Dead-letter trend",
                    TrendKind::DeadLetter,
                    dlq_summary,
                    &dlq_values,
                    palette,
                );
            });
        });
}

/// Compact freshness & trend controls for message/session pages without touching
/// `messages_view.rs`. Wrapped in its own row when rendered below the page bar.
pub fn show_compact_bar(
    ui: &mut egui::Ui,
    scoped: &ScopedEntity,
    current: CountSample,
    freshness: &mut EntityFreshness,
    now: f64,
    actions: &mut Vec<AppAction>,
) {
    ui.horizontal_wrapped(|ui| {
        show_compact_controls_inner(ui, scoped, current, freshness, now, false, actions);
    });
}

/// Conservative minimum remaining width on the entity page row required to show
/// [`show_compact_controls`] inline alongside the trailing `Pop out` / `Dock`
/// button without overlap or right-edge clipping.
#[must_use]
pub fn inline_min_width(current: CountSample, freshness: &EntityFreshness, popped: bool) -> f32 {
    let last_delta = freshness.history.last_delta();
    let dynamic_chars = current.active.to_string().len()
        + current.dead_letter.to_string().len()
        + last_delta.map_or(1, |delta| format_delta(delta.active).len())
        + last_delta.map_or(1, |delta| format_delta(delta.dead_letter).len());
    #[allow(clippy::cast_precision_loss)] // Sum of 4 formatted i64 lengths is <= 80.
    let dynamic_width = dynamic_chars as f32 * 8.0;
    let spinner_width = if freshness.refreshing { 30.0 } else { 0.0 };
    let trailing_button_reserve = if popped { 68.0 } else { 86.0 };
    // Fixed inline controls (4 separators + ComboBox 56 + Refresh counts +
    // max age text + Active/DLQ labels + two 40px sparklines) + safety margin.
    562.0 + dynamic_width + spinner_width + trailing_button_reserve + 20.0
}

/// Inline variant of [`show_compact_bar`] for the entity page bar when enough
/// horizontal space is available, keeping full vertical space for messages.
pub fn show_compact_controls(
    ui: &mut egui::Ui,
    scoped: &ScopedEntity,
    current: CountSample,
    freshness: &mut EntityFreshness,
    now: f64,
    actions: &mut Vec<AppAction>,
) {
    show_compact_controls_inner(ui, scoped, current, freshness, now, true, actions);
}

fn show_compact_controls_inner(
    ui: &mut egui::Ui,
    scoped: &ScopedEntity,
    current: CountSample,
    freshness: &mut EntityFreshness,
    now: f64,
    inline: bool,
    actions: &mut Vec<AppAction>,
) {
    freshness.ensure_baseline(current, now);
    if let Some(delay) = freshness.repaint_delay(now) {
        ui.ctx().request_repaint_after(delay);
    }

    let palette = FreshnessPalette::from_visuals(ui.visuals());
    let sparkline_width = if inline { 40.0 } else { 52.0 };

    if !inline {
        ui.label(RichText::new("Counts:").weak());
    }
    cadence_selector(
        ui,
        "entity-auto-refresh-compact",
        freshness,
        now,
        Some(56.0),
    );
    if ui
        .small_button(format!("{} Refresh counts", icon(Icon::RefreshCw)))
        .on_hover_text(
            "Refresh entity counts via management API without disturbing loaded messages or locks",
        )
        .clicked()
    {
        actions.push(AppAction::RefreshEntity(scoped.clone()));
    }
    ui.separator();
    freshness_status(ui, freshness, now, palette, true);
    ui.separator();

    let active_values = freshness.history.active_values();
    let mut active_summary = freshness.history.active_summary().unwrap_or(SeriesSummary {
        latest: current.active,
        last_delta: None,
        window_delta: None,
        min: current.active,
        max: current.active,
        samples: 1,
    });
    active_summary.latest = current.active;
    compact_series(
        ui,
        "Active",
        TrendKind::Active,
        active_summary,
        &active_values,
        sparkline_width,
        palette,
    );

    ui.separator();

    let dlq_values = freshness.history.dead_letter_values();
    let mut dlq_summary = freshness
        .history
        .dead_letter_summary()
        .unwrap_or(SeriesSummary {
            latest: current.dead_letter,
            last_delta: None,
            window_delta: None,
            min: current.dead_letter,
            max: current.dead_letter,
            samples: 1,
        });
    dlq_summary.latest = current.dead_letter;
    compact_series(
        ui,
        "DLQ",
        TrendKind::DeadLetter,
        dlq_summary,
        &dlq_values,
        sparkline_width,
        palette,
    );
}

fn cadence_selector(
    ui: &mut egui::Ui,
    salt: &str,
    freshness: &mut EntityFreshness,
    now: f64,
    width: Option<f32>,
) {
    let mut selected = freshness.auto_refresh;
    let mut combo = egui::ComboBox::from_id_salt(salt).selected_text(selected.label());
    if let Some(width) = width {
        combo = combo.width(width);
    }
    combo.show_ui(ui, |ui| {
        for option in AutoRefresh::ALL {
            ui.selectable_value(&mut selected, option, option.label());
        }
    });
    if selected != freshness.auto_refresh {
        freshness.set_auto_refresh(selected, now);
        if let Some(delay) = freshness.repaint_delay(now) {
            ui.ctx().request_repaint_after(delay);
        }
    }
}

fn freshness_status(
    ui: &mut egui::Ui,
    freshness: &EntityFreshness,
    now: f64,
    palette: FreshnessPalette,
    inline_stale: bool,
) {
    if freshness.refreshing {
        ui.spinner();
    }
    let tooltip = freshness_tooltip(freshness, now);
    if let Some(age) = freshness.age_label(now) {
        ui.label(RichText::new(age).weak()).on_hover_text(tooltip);
    } else if freshness.refreshing {
        ui.label(RichText::new("Refreshing counts…").weak());
    } else {
        ui.label(RichText::new("Not yet refreshed").weak());
    }
    if inline_stale && let Some(error) = &freshness.last_error {
        stale_badge(ui, palette).on_hover_text(format!(
            "Showing last-known counts.\nLast refresh error: {error}"
        ));
    }
}

fn freshness_tooltip(freshness: &EntityFreshness, now: f64) -> String {
    let mut text = String::from(
        "Polled via management API only; loaded messages, PeekLock tokens, and selection are untouched.",
    );
    if let Some(next_in) = freshness.next_refresh_in(now) {
        let _ = write!(text, "\nNext refresh in {}", format_duration_short(next_in));
    }
    if let Some(error) = &freshness.last_error {
        let _ = write!(text, "\nLast refresh failed: {error}");
    }
    text
}

fn stale_badge(ui: &mut egui::Ui, palette: FreshnessPalette) -> egui::Response {
    let mut job = LayoutJob::default();
    job.append(
        " Stale · Refresh failed ",
        0.0,
        TextFormat {
            color: palette.stale_ink,
            background: palette.stale_fill,
            ..TextFormat::default()
        },
    );
    ui.label(job)
}

fn overview_trend_card(
    ui: &mut egui::Ui,
    title: &str,
    kind: TrendKind,
    summary: SeriesSummary,
    values: &[i64],
    palette: FreshnessPalette,
) {
    let (stroke, fill) = series_colors(kind, summary, palette);
    let hover = series_tooltip(title, summary);

    egui::Frame::new()
        .fill(ui.visuals().faint_bg_color)
        .stroke(ui.visuals().widgets.noninteractive.bg_stroke)
        .corner_radius(ui.visuals().widgets.noninteractive.corner_radius)
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(title).weak().small());
                        delta_label(ui, kind, summary.last_delta, palette, true);
                    });
                    let caption = if summary.samples < 2 {
                        "1 sample · baseline".to_owned()
                    } else {
                        format!(
                            "{} samples · {}–{}",
                            summary.samples, summary.min, summary.max
                        )
                    };
                    ui.label(RichText::new(caption).weak().small());
                });
                ui.add_space(6.0);
                draw_sparkline(ui, values, Vec2::new(108.0, 26.0), stroke, fill, palette)
                    .on_hover_text(hover);
            });
        });
}

fn compact_series(
    ui: &mut egui::Ui,
    label: &str,
    kind: TrendKind,
    summary: SeriesSummary,
    values: &[i64],
    sparkline_width: f32,
    palette: FreshnessPalette,
) {
    let (stroke, fill) = series_colors(kind, summary, palette);
    let hover = series_tooltip(label, summary);

    ui.label(RichText::new(label).weak());
    let mut value_text = RichText::new(summary.latest.to_string())
        .monospace()
        .strong();
    if matches!(kind, TrendKind::DeadLetter) && summary.latest > 0 {
        value_text = value_text.color(ui.visuals().warn_fg_color);
    }
    ui.label(value_text).on_hover_text(&hover);
    draw_sparkline(
        ui,
        values,
        Vec2::new(sparkline_width, 15.0),
        stroke,
        fill,
        palette,
    )
    .on_hover_text(&hover);
    delta_label(ui, kind, summary.last_delta, palette, false).on_hover_text(hover);
}

fn delta_label(
    ui: &mut egui::Ui,
    kind: TrendKind,
    delta: Option<i64>,
    palette: FreshnessPalette,
    small: bool,
) -> egui::Response {
    let text = if let Some(value) = delta {
        let mut rich = RichText::new(format_delta(value)).monospace();
        if small {
            rich = rich.small();
        }
        match (kind, value.cmp(&0)) {
            (TrendKind::Active, std::cmp::Ordering::Greater) => rich.color(palette.active_up_ink),
            (TrendKind::Active, std::cmp::Ordering::Less) => rich.color(palette.active_down_ink),
            (TrendKind::DeadLetter, std::cmp::Ordering::Greater) => {
                rich.color(palette.dlq_up_ink).strong()
            }
            (TrendKind::DeadLetter, std::cmp::Ordering::Less) => rich.color(palette.dlq_down_ink),
            (_, std::cmp::Ordering::Equal) => rich.weak(),
        }
    } else {
        let rich = RichText::new("—").monospace().weak();
        if small { rich.small() } else { rich }
    };
    ui.label(text)
}

fn series_colors(
    kind: TrendKind,
    summary: SeriesSummary,
    palette: FreshnessPalette,
) -> (Color32, Color32) {
    match kind {
        TrendKind::Active => (palette.active_stroke, palette.active_fill),
        TrendKind::DeadLetter => {
            if summary.max > 0 {
                (palette.dlq_stroke, palette.dlq_fill)
            } else {
                (palette.neutral_stroke, palette.neutral_fill)
            }
        }
    }
}

fn series_tooltip(label: &str, summary: SeriesSummary) -> String {
    match (summary.last_delta, summary.window_delta) {
        (Some(last), Some(window)) => format!(
            "{label}: {}\nLast refresh: {}\nWindow ({} samples): {} (min {}, max {})",
            summary.latest,
            format_delta(last),
            summary.samples,
            format_delta(window),
            summary.min,
            summary.max
        ),
        _ => format!(
            "{label}: {}\n1 sample recorded — refresh again to plot a trend.",
            summary.latest
        ),
    }
}

fn draw_sparkline(
    ui: &mut egui::Ui,
    values: &[i64],
    size: Vec2,
    stroke: Color32,
    fill: Color32,
    palette: FreshnessPalette,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    if !ui.is_rect_visible(rect) {
        return response;
    }

    let painter = ui.painter();
    let corner = ui.visuals().widgets.noninteractive.corner_radius;
    painter.rect(
        rect,
        corner,
        ui.visuals().extreme_bg_color,
        ui.visuals().widgets.noninteractive.bg_stroke,
        egui::StrokeKind::Inside,
    );

    let baseline_y = rect.center().y;
    painter.hline(
        (rect.left() + 2.0)..=(rect.right() - 2.0),
        baseline_y,
        Stroke::new(1.0, palette.guide_stroke),
    );

    let points = sparkline_points(values, rect);
    if points.len() >= 2 {
        // Build vertical trapezoid strips as a triangle mesh so concave
        // sparkline profiles shade cleanly without convex-polygon artifacts.
        let mut mesh = egui::epaint::Mesh::default();
        let bottom = rect.bottom() - 1.5;
        for segment in points.windows(2) {
            let p0 = segment[0];
            let p1 = segment[1];
            #[allow(clippy::cast_possible_truncation)] // At most MAX_TREND_SAMPLES * 4 vertices.
            let base = mesh.vertices.len() as u32;
            mesh.colored_vertex(p0, fill);
            mesh.colored_vertex(p1, fill);
            mesh.colored_vertex(Pos2::new(p1.x, bottom), fill);
            mesh.colored_vertex(Pos2::new(p0.x, bottom), fill);
            mesh.add_triangle(base, base + 1, base + 2);
            mesh.add_triangle(base, base + 2, base + 3);
        }
        painter.add(Shape::mesh(mesh));
        painter.add(Shape::line(points.clone(), Stroke::new(1.6, stroke)));
    }
    if let Some(&last) = points.last() {
        painter.circle_filled(last, 2.3, stroke);
    }

    response
}

fn truncate_inline(text: &str, max_chars: usize) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut chars = first_line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(active: i64, dead_letter: i64) -> CountSample {
        CountSample {
            active,
            dead_letter,
        }
    }

    #[test]
    fn ring_buffer_enforces_capacity_and_evicts_oldest() {
        let mut history = CountHistory::with_capacity(4);
        for i in 1..=6 {
            history.push(sample(i * 10, i));
        }
        assert_eq!(history.len(), 4);
        assert_eq!(history.capacity(), 4);
        assert_eq!(history.active_values(), vec![30, 40, 50, 60]);
        assert_eq!(history.dead_letter_values(), vec![3, 4, 5, 6]);
        assert_eq!(history.latest(), Some(sample(60, 6)));

        let mut default_history = CountHistory::default();
        assert_eq!(default_history.capacity(), MAX_TREND_SAMPLES);
        for i in 0..40 {
            default_history.push(sample(i, i % 3));
        }
        assert_eq!(default_history.len(), MAX_TREND_SAMPLES);
        assert_eq!(default_history.active_values()[0], 40 - 24);
        assert_eq!(default_history.latest(), Some(sample(39, 39 % 3)));
    }

    #[test]
    fn delta_and_trend_summaries_cover_empty_single_and_multi_samples() {
        let mut history = CountHistory::new();
        assert_eq!(history.last_delta(), None);
        assert_eq!(history.window_delta(), None);
        assert_eq!(history.active_summary(), None);

        history.push(sample(10, 2));
        assert_eq!(history.last_delta(), None);
        assert_eq!(history.window_delta(), None);
        let single = history.active_summary().expect("single summary");
        assert_eq!(single.latest, 10);
        assert_eq!(single.last_delta, None);
        assert_eq!(single.window_delta, None);
        assert_eq!((single.min, single.max, single.samples), (10, 10, 1));

        history.push(sample(15, 2));
        history.push(sample(12, 5));
        assert_eq!(
            history.last_delta(),
            Some(CountDelta {
                active: -3,
                dead_letter: 3,
            })
        );
        assert_eq!(
            history.window_delta(),
            Some(CountDelta {
                active: 2,
                dead_letter: 3,
            })
        );
        let active = history.active_summary().expect("active summary");
        assert_eq!(
            active,
            SeriesSummary {
                latest: 12,
                last_delta: Some(-3),
                window_delta: Some(2),
                min: 10,
                max: 15,
                samples: 3,
            }
        );
        let dlq = history.dead_letter_summary().expect("dlq summary");
        assert_eq!(
            dlq,
            SeriesSummary {
                latest: 5,
                last_delta: Some(3),
                window_delta: Some(3),
                min: 2,
                max: 5,
                samples: 3,
            }
        );
    }

    #[test]
    fn freshness_age_and_delta_formatting_handles_boundaries_and_invalid_floats() {
        assert_eq!(format_age(-5.0), "Updated just now");
        assert_eq!(format_age(f64::NAN), "Updated just now");
        assert_eq!(format_age(f64::INFINITY), "Updated just now");
        assert_eq!(format_age(0.0), "Updated just now");
        assert_eq!(format_age(0.9), "Updated just now");
        assert_eq!(format_age(1.0), "Updated 1s ago");
        assert_eq!(format_age(12.8), "Updated 12s ago");
        assert_eq!(format_age(59.9), "Updated 59s ago");
        assert_eq!(format_age(60.0), "Updated 1m ago");
        assert_eq!(format_age(3_599.0), "Updated 59m ago");
        assert_eq!(format_age(3_600.0), "Updated 1h ago");
        assert_eq!(format_age(90_000.0), "Updated 1d ago");

        assert_eq!(format_delta(5), "+5");
        assert_eq!(format_delta(-3), "-3");
        assert_eq!(format_delta(0), "0");
    }

    #[test]
    fn cadence_scheduling_respects_off_in_flight_and_intervals() {
        let mut freshness = EntityFreshness::default();
        assert_eq!(freshness.auto_refresh, AutoRefresh::Off);
        assert_eq!(freshness.tick(10.0, false), TickOutcome::Idle);
        assert_eq!(freshness.repaint_delay(10.0), None);

        freshness.record_success(Some(sample(10, 1)), 10.0);
        freshness.set_auto_refresh(AutoRefresh::Secs30, 10.0);
        assert_eq!(freshness.next_refresh_at, Some(40.0));

        // Before the cadence elapses, tick schedules a smooth 1s age update.
        match freshness.tick(22.2, false) {
            TickOutcome::Wait(delay) => {
                assert!(delay <= Duration::from_secs(1));
                assert!(delay >= Duration::from_millis(50));
            }
            other => panic!("expected Wait before interval, got {other:?}"),
        }

        // At 40.0s, refresh triggers unless a request is already in flight.
        assert!(matches!(freshness.tick(40.0, true), TickOutcome::Wait(_)));
        assert_eq!(freshness.tick(40.0, false), TickOutcome::RefreshNow);

        // Starting a refresh clears next_refresh_at until completion.
        freshness.begin_refresh();
        assert!(freshness.refreshing);
        assert!(matches!(freshness.tick(45.0, false), TickOutcome::Wait(_)));

        // Switching to 60s and 5min re-arms the respective intervals.
        freshness.record_success(Some(sample(14, 1)), 45.0);
        assert_eq!(freshness.next_refresh_at, Some(75.0));
        freshness.set_auto_refresh(AutoRefresh::Secs60, 45.0);
        assert_eq!(freshness.next_refresh_at, Some(105.0));
        freshness.set_auto_refresh(AutoRefresh::Min5, 45.0);
        assert_eq!(freshness.next_refresh_at, Some(345.0));
        freshness.disable_auto_refresh();
        assert_eq!(freshness.auto_refresh, AutoRefresh::Off);
        assert_eq!(freshness.next_refresh_at, None);
        assert_eq!(freshness.tick(500.0, false), TickOutcome::Idle);
    }

    #[test]
    fn error_preserves_last_known_counts_history_and_reschedules_retry() {
        let mut freshness = EntityFreshness::default();
        freshness.record_success(Some(sample(12, 2)), 10.0);
        freshness.record_success(Some(sample(16, 3)), 40.0);
        freshness.set_auto_refresh(AutoRefresh::Secs30, 40.0);
        freshness.begin_refresh();

        freshness.record_error("503 Service Unavailable".into(), 70.0);

        assert!(!freshness.refreshing);
        assert_eq!(
            freshness.last_error.as_deref(),
            Some("503 Service Unavailable")
        );
        // Last-known counts, trend history, and last-success timestamp remain intact.
        assert_eq!(freshness.last_success_at, Some(40.0));
        assert_eq!(
            freshness.age_label(70.0).as_deref(),
            Some("Updated 30s ago")
        );
        assert_eq!(freshness.history.latest(), Some(sample(16, 3)));
        assert_eq!(history_pairs(&freshness.history), vec![(12, 2), (16, 3)]);
        // Auto-refresh schedules a retry on the next cadence tick.
        assert_eq!(freshness.next_refresh_at, Some(100.0));

        // A later success clears the stale error and appends the new snapshot.
        freshness.record_success(Some(sample(18, 2)), 100.0);
        assert!(freshness.last_error.is_none());
        assert_eq!(freshness.last_success_at, Some(100.0));
        assert_eq!(
            history_pairs(&freshness.history),
            vec![(12, 2), (16, 3), (18, 2)]
        );
    }

    #[test]
    fn sparkline_points_fit_within_rect_for_single_flat_and_varying_series() {
        let rect = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(100.0, 24.0));
        assert_eq!(sparkline_points(&[], rect), Vec::new());

        let single = sparkline_points(&[7], rect);
        assert_eq!(single.len(), 1);
        assert!(rect.contains(single[0]));

        let flat = sparkline_points(&[5, 5, 5], rect);
        assert_eq!(flat.len(), 3);
        assert!((flat[0].y - flat[2].y).abs() < f32::EPSILON);

        let rising = sparkline_points(&[10, 15, 20], rect);
        assert_eq!(rising.len(), 3);
        assert!(rising[0].x < rising[1].x && rising[1].x < rising[2].x);
        assert!(rising[0].y > rising[1].y && rising[1].y > rising[2].y);
        for point in rising {
            assert!(rect.contains(point));
        }
    }

    #[test]
    fn overdue_poll_never_schedules_zero_repaint_delay_and_baseline_skips_in_flight() {
        let mut freshness = EntityFreshness::default();
        freshness.begin_refresh();
        freshness.ensure_baseline(sample(99, 9), 10.0);
        assert!(freshness.history.is_empty());
        assert_eq!(freshness.last_success_at, None);

        freshness.record_success(Some(sample(10, 1)), 10.0);
        freshness.set_auto_refresh(AutoRefresh::Secs30, 10.0);
        // Even if the poll deadline is already overdue without a controller tick,
        // repaint_delay never returns Duration::ZERO.
        let delay = freshness
            .repaint_delay(95.0)
            .expect("enabled freshness delay");
        assert!(delay > Duration::ZERO);
        assert_eq!(
            truncate_inline("\n  \n  503 timeout\nstack", 20),
            "503 timeout"
        );
    }

    fn history_pairs(history: &CountHistory) -> Vec<(i64, i64)> {
        history
            .samples()
            .iter()
            .map(|entry| (entry.active, entry.dead_letter))
            .collect()
    }
}
