//! The dashboard: a sortable, filterable overview of every entity's message
//! counts and quota usage, with auto-refresh and click-to-open. Data comes
//! from the already-loaded tree model; a refresh fans out list requests.

use std::{cmp::Ordering, collections::BTreeSet, fmt::Write as _};

use egui_extras::{Column, TableBuilder};
use sift_backend::{EntityPath, NamespaceId};
use sift_core::config::{ProfileEnvironment, SortDirection};
use sift_mgmt::model::DashboardCounts;

use crate::dashboard_counts::{Sample, SampleStatus};
use crate::icons::{Icon, icon};
use crate::state::{
    AppAction, AutoRefresh, Connection, DashboardEnvFilter, DashboardSortColumn, DashboardState,
    EntityPage, ScopedEntity,
};
use crate::ui::environment_badge;

#[derive(Debug, Clone)]
struct Row {
    ns: NamespaceId,
    connection_name: String,
    environment: Option<ProfileEnvironment>,
    kind: &'static str,
    path: EntityPath,
    display: String,
    counts: DashboardCounts,
    size_bytes: Option<u64>,
    quota_bytes: Option<u64>,
    stale: bool,
    observed_at: Option<time::OffsetDateTime>,
}

impl Row {
    #[allow(clippy::cast_precision_loss)]
    fn quota_ratio(&self) -> Option<f64> {
        let size = self.size_bytes?;
        let quota = self.quota_bytes.filter(|&bytes| bytes > 0)?;
        Some(size as f64 / quota as f64)
    }

    fn size_quota_text(&self) -> String {
        format_size_quota(self.size_bytes, self.quota_bytes)
    }

    fn size_quota_hover(&self) -> String {
        match (self.size_bytes, self.quota_bytes) {
            (Some(size), Some(quota)) if quota > 0 => {
                #[allow(clippy::cast_precision_loss)]
                let pct = (size as f64 / quota as f64) * 100.0;
                format!(
                    "{} of {} ({pct:.1}% of max size)",
                    format_bytes(size),
                    format_bytes(quota)
                )
            }
            (Some(size), _) => format!("{} (quota unavailable)", format_bytes(size)),
            (None, _) => "Size unavailable".to_owned(),
        }
    }
}

#[allow(clippy::too_many_lines)] // toolbar + filters + table + totals row read best together
pub fn show(
    ui: &mut egui::Ui,
    connections: &[Connection],
    state: &mut DashboardState,
    actions: &mut Vec<AppAction>,
) {
    #[cfg(not(target_arch = "wasm32"))]
    if connections.iter().any(Connection::is_connected)
        && ui.button("Investigate dead letters…").clicked()
    {
        actions.push(AppAction::InvestigateDeadLetters);
    }
    if !connections.iter().any(Connection::can_manage) {
        show_unavailable_counts(ui, connections, actions);
        if connections.is_empty() {
            ui.weak("Connect to a namespace to see counts.");
        }
        return;
    }
    ui.horizontal_wrapped(|ui| {
        if ui
            .button(format!("{} Refresh", icon(Icon::RefreshCw)))
            .clicked()
        {
            actions.push(AppAction::RefreshDashboard);
        }
        ui.separator();
        ui.label("Auto-refresh:");
        let mut selected = state.auto_refresh;
        egui::ComboBox::from_id_salt("dashboard-auto-refresh")
            .selected_text(selected.label())
            .show_ui(ui, |ui| {
                for option in AutoRefresh::ALL {
                    ui.selectable_value(&mut selected, option, option.label());
                }
            });
        if selected != state.auto_refresh {
            actions.push(AppAction::SetDashboardAutoRefresh(selected));
        }
        if state.auto_refresh != AutoRefresh::Off {
            ui.label(
                egui::RichText::new("auto-refresh adds load to the namespace")
                    .weak()
                    .small(),
            );
        }
    });

    ui.add_space(2.0);
    filter_bar(ui, state);
    ui.separator();

    let DashboardReport {
        rows: all_rows,
        coverage,
    } = collect_counts(connections, state);
    let total_entities = all_rows.len();
    let complete = connections.iter().all(Connection::can_manage)
        && all_rows
            .iter()
            .all(|r| r.counts.total().is_some() && r.size_bytes.is_some())
        && coverage.iter().all(CoverageLine::is_loaded);
    let rows = filter_and_sort_rows(all_rows, state);
    show_unavailable_counts(ui, connections, actions);
    show_coverage(ui, &coverage, total_entities, &rows, complete);
    if total_entities == 0 {
        ui.add_space(8.0);
        if complete {
            ui.weak("No queues or subscriptions were reported.");
        } else {
            ui.weak("No counts yet. Refresh, or expand topics in the tree to load subscriptions.");
        }
        return;
    }

    if rows.is_empty() {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.weak("No loaded rows match these filters.");
            if ui.button("Clear filters").clicked() {
                state.clear_filters();
            }
        });
        return;
    }

    let totals = DashboardCounts::sum(rows.iter().map(|row| row.counts));
    let theme = super::theme::current(ui.ctx());
    let footer_reserve = 32.0;
    let gutter = ui.spacing().scroll.allocated_width();
    let spacing = ui.spacing().item_spacing.x;
    let table_scroll_height = (ui.available_height() - footer_reserve - 22.0 - gutter).max(80.0);
    // Size the Name column to fill wide panes while allowing narrow split panes
    // to scroll horizontally without clipping Total or Size / Quota.
    let fixed_width = 86.0 + 76.0 + 108.0 + 92.0 + 76.0 + 124.0 + spacing * 7.0;
    let name_width = (ui.available_width() - fixed_width - gutter - 8.0).max(180.0);

    egui::ScrollArea::horizontal()
        .id_salt("dashboard-grid-horizontal")
        .auto_shrink([false, true])
        .show(ui, |ui| {
            TableBuilder::new(ui)
                .striped(true)
                .resizable(true)
                .sense(egui::Sense::click())
                .min_scrolled_height(0.0)
                .max_scroll_height(table_scroll_height)
                .column(Column::auto().at_least(86.0)) // kind
                .column(Column::initial(name_width).at_least(140.0).clip(true)) // name
                .column(Column::auto().at_least(76.0)) // active
                .column(Column::auto().at_least(108.0)) // dead-letter
                .column(Column::auto().at_least(92.0)) // scheduled
                .column(Column::auto().at_least(76.0)) // total
                .column(Column::auto().at_least(124.0)) // size / quota
                .header(22.0, |mut header| {
                    sort_header(&mut header, state, DashboardSortColumn::Kind, "Kind", false);
                    sort_header(&mut header, state, DashboardSortColumn::Name, "Name", false);
                    sort_header(
                        &mut header,
                        state,
                        DashboardSortColumn::Active,
                        "Active",
                        true,
                    );
                    sort_header(
                        &mut header,
                        state,
                        DashboardSortColumn::DeadLetter,
                        "Dead-letter",
                        true,
                    );
                    sort_header(
                        &mut header,
                        state,
                        DashboardSortColumn::Scheduled,
                        "Scheduled",
                        true,
                    );
                    sort_header(
                        &mut header,
                        state,
                        DashboardSortColumn::Total,
                        "Total",
                        true,
                    );
                    sort_header(
                        &mut header,
                        state,
                        DashboardSortColumn::SizeQuota,
                        "Size / Quota",
                        true,
                    );
                })
                .body(|body| {
                    body.rows(22.0, rows.len(), |mut row| {
                        let r = &rows[row.index()];
                        let warn = r.counts.dead_letter > Some(0);
                        row.col(|ui| {
                            ui.label(egui::RichText::new(r.kind).weak());
                        });
                        row.col(|ui| {
                            let display = if r.stale {
                                format!("{} · Stale", r.display)
                            } else {
                                r.display.clone()
                            };
                            let widget_text = match r.environment {
                                Some(env) => environment_badge::with_badge_for_palette(
                                    &display,
                                    env,
                                    theme.palette(),
                                ),
                                None => egui::WidgetText::from(display),
                            };
                            ui.add(egui::Label::new(widget_text).truncate().selectable(false))
                                .on_hover_text(sample_hover(r));
                        });
                        num(&mut row, r.counts.active);
                        let opened_dlq = dlq_cell(&mut row, r, warn);
                        if opened_dlq {
                            actions.push(AppAction::OpenEntityPage {
                                scoped: ScopedEntity::new(r.ns, r.path.clone()),
                                page: EntityPage::DeadLetter,
                            });
                        }
                        num(&mut row, r.counts.scheduled);
                        num(&mut row, r.counts.total());
                        size_quota_cell(&mut row, r);

                        if !opened_dlq && row.response().double_clicked() {
                            actions.push(AppAction::OpenEntity(ScopedEntity::new(
                                r.ns,
                                r.path.clone(),
                            )));
                        }
                        row.response().on_hover_text(
                            "Double-click to open · Click Dead-letter count for DLQ",
                        );
                    });
                });
        });

    ui.separator();
    ui.horizontal_wrapped(|ui| {
        let qualification = match (complete, rows.iter().any(|row| row.stale)) {
            (true, _) => "",
            (false, true) => " (partial coverage; includes stale values)",
            (false, false) => " (partial coverage)",
        };
        ui.label(
            egui::RichText::new(format!(
                "Visible loaded rows{qualification} — active {}, dead-letter {}, scheduled {}",
                count_text(totals.active),
                count_text(totals.dead_letter),
                count_text(totals.scheduled),
            ))
            .strong(),
        );
    });
}

fn filter_bar(ui: &mut egui::Ui, state: &mut DashboardState) {
    ui.horizontal_wrapped(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut state.filter_query)
                .desired_width(180.0)
                .hint_text("Filter entities"),
        )
        .on_hover_text("Filter entities by name or namespace");

        ui.separator();
        ui.label(egui::RichText::new("Env:").weak());
        for env in DashboardEnvFilter::ALL {
            ui.selectable_value(&mut state.env_filter, env, env.label());
        }

        ui.separator();
        let dlq_text = if state.dlq_only {
            egui::RichText::new("DLQ > 0 only")
                .strong()
                .color(ui.visuals().warn_fg_color)
        } else {
            egui::RichText::new("DLQ > 0 only")
        };
        let dlq_chip = ui
            .selectable_label(state.dlq_only, dlq_text)
            .on_hover_text("Show only entities with dead-letter messages");
        if dlq_chip.clicked() {
            state.dlq_only = !state.dlq_only;
        }

        if state.has_active_filters() && ui.button("Clear filters").clicked() {
            state.clear_filters();
        }
    });
}

fn sort_header(
    header: &mut egui_extras::TableRow<'_, '_>,
    state: &mut DashboardState,
    column: DashboardSortColumn,
    title: &str,
    right_align: bool,
) {
    let active = state.sort_column == column;
    let display = if active {
        let glyph = match state.sort_direction {
            SortDirection::Ascending => icon(Icon::ArrowUp),
            SortDirection::Descending => icon(Icon::ArrowDown),
        };
        format!("{title} {glyph}")
    } else {
        title.to_owned()
    };
    let accessible = if active {
        let arrow = match state.sort_direction {
            SortDirection::Ascending => "↑",
            SortDirection::Descending => "↓",
        };
        format!("{title} {arrow}")
    } else {
        title.to_owned()
    };
    let hover = if active {
        match state.sort_direction {
            SortDirection::Ascending => {
                format!("Sorted by {title} ascending — click to sort descending")
            }
            SortDirection::Descending => {
                format!("Sorted by {title} descending — click to sort ascending")
            }
        }
    } else {
        match column.default_direction() {
            SortDirection::Ascending => format!("Sort by {title} ascending"),
            SortDirection::Descending => format!("Sort by {title} descending"),
        }
    };

    header.col(|ui| {
        let render = |ui: &mut egui::Ui| {
            let text = egui::RichText::new(display).strong();
            let response = ui
                .add(egui::Button::new(text).frame(false))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(hover);
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &accessible)
            });
            if response.clicked() {
                state.toggle_sort(column);
            }
        };
        if right_align {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), render);
        } else {
            render(ui);
        }
    });
}

fn dlq_cell(row: &mut egui_extras::TableRow<'_, '_>, entry: &Row, warn: bool) -> bool {
    let mut opened = false;
    let count = count_text(entry.counts.dead_letter);
    let accessible = format!("Open Dead-letter for {} ({})", entry.display, count);
    let hover = format!("Click to open Dead-letter tab for {}", entry.display);
    row.col(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let mut text = egui::RichText::new(count).monospace();
            if warn {
                text = text.strong().color(ui.visuals().warn_fg_color);
            } else {
                text = text.weak();
            }
            let response = ui
                .add(egui::Button::new(text).frame(false))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(hover);
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &accessible)
            });
            if response.clicked() || response.double_clicked() {
                opened = true;
            }
        });
    });
    opened
}

fn size_quota_cell(row: &mut egui_extras::TableRow<'_, '_>, entry: &Row) {
    let text = entry.size_quota_text();
    let hover = entry.size_quota_hover();
    let ratio = entry.quota_ratio();
    row.col(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let mut rich = egui::RichText::new(&text).monospace();
            match ratio {
                Some(r) if r >= 0.95 => {
                    rich = rich.strong().color(ui.visuals().error_fg_color);
                }
                Some(r) if r >= 0.80 => {
                    rich = rich.color(ui.visuals().warn_fg_color);
                }
                None if entry.size_bytes.is_none() => {
                    rich = rich.weak();
                }
                _ => {}
            }
            ui.add(egui::Label::new(rich).truncate().selectable(false))
                .on_hover_text(hover);
        });
    });
}

#[derive(Debug)]
struct DashboardReport<'a> {
    rows: Vec<Row>,
    coverage: Vec<CoverageLine<'a>>,
}

#[derive(Debug)]
struct CoverageLine<'a> {
    label: String,
    status: SampleStatus<'a>,
    count: Option<usize>,
    observed_at: Option<time::OffsetDateTime>,
    details: String,
}

impl<'a> CoverageLine<'a> {
    fn sample<T>(label: String, sample: &Sample<'a, T>) -> Self {
        Self {
            label,
            status: sample.status,
            count: sample.rows.map(<[T]>::len),
            observed_at: sample.observed_at,
            details: String::new(),
        }
    }

    fn counts<T>(
        label: String,
        sample: &Sample<'a, T>,
        runtime: impl Fn(&T) -> &sift_mgmt::EntityRuntimeInfo,
    ) -> Self {
        let mut line = Self::sample(label, sample);
        if sample.rows.is_some_and(|rows| {
            rows.iter().any(|row| {
                let data = runtime(row);
                data.dashboard_counts().total().is_none() || data.observed_size().is_none()
            })
        }) {
            line.details = " · Partial metrics".into();
            if let Some((previous, at)) = sample.previous {
                let totals = DashboardCounts::sum(
                    previous.iter().map(|row| runtime(row).dashboard_counts()),
                );
                let _ = write!(
                    line.details,
                    " · Last good: {} UTC — active {}, dead-letter {}, scheduled {}",
                    super::messages_view::format_time(at),
                    count_text(totals.active),
                    count_text(totals.dead_letter),
                    count_text(totals.scheduled)
                );
            }
        }
        line
    }

    fn is_loaded(&self) -> bool {
        self.status == SampleStatus::Loaded
    }

    fn description(&self) -> String {
        let state = match self.status {
            SampleStatus::NotLoaded => "Not loaded",
            SampleStatus::Updating => "Updating",
            SampleStatus::Loaded => "Loaded",
            SampleStatus::Failed(_) => "Refresh failed",
        };
        let Some(count) = self.count else {
            return state.to_owned();
        };
        let at = self.observed_at.map_or_else(String::new, |at| {
            format!(" · {} UTC", super::messages_view::format_time(at))
        });
        if self.is_loaded() {
            format!("{state} · {count}{at}")
        } else {
            format!("{state} · Stale · Last good: {count}{at}")
        }
    }
}

fn sample_hover(row: &Row) -> String {
    match (row.stale, row.observed_at) {
        (false, _) => row.display.clone(),
        (true, Some(at)) => format!(
            "{}\nStale · Last good: {} UTC",
            row.display,
            super::messages_view::format_time(at),
        ),
        (true, None) => format!("{}\nStale · Previous successful counts", row.display),
    }
}

fn show_unavailable_counts(
    ui: &mut egui::Ui,
    connections: &[Connection],
    actions: &mut Vec<AppAction>,
) {
    for conn in connections.iter().filter(|conn| !conn.can_manage()) {
        if let Some(path) = conn.scope.as_ref().filter(|_| conn.is_connected()) {
            ui.horizontal_wrapped(|ui| {
                ui.weak(format!(
                    "{} · Messaging only — counts unavailable",
                    conn.name
                ));
                if ui.button(format!("Open {path}")).clicked() {
                    actions.push(AppAction::OpenEntity(ScopedEntity::new(
                        conn.profile_id,
                        path.clone(),
                    )));
                }
            });
        } else {
            ui.weak(format!("{} · Connecting — counts not loaded", conn.name));
        }
    }
}

fn show_coverage(
    ui: &mut egui::Ui,
    coverage: &[CoverageLine<'_>],
    loaded: usize,
    rows: &[Row],
    complete: bool,
) {
    ui.horizontal_wrapped(|ui| {
        if rows.len() == loaded {
            ui.weak(format!("{loaded} loaded rows"));
        } else {
            ui.weak(format!("{} of {loaded} loaded rows", rows.len()));
        }
        if complete {
            ui.label("Complete count coverage");
        } else {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "Incomplete coverage — counts may be missing",
            );
        }
    });
    if !coverage.is_empty() {
        egui::CollapsingHeader::new("Coverage details")
            .id_salt("dashboard-count-coverage")
            .show(ui, |ui| {
                let row_height = ui.spacing().interact_size.y;
                egui::ScrollArea::vertical()
                    .max_height(160.0)
                    .auto_shrink([false, true])
                    .show_rows(ui, row_height, coverage.len(), |ui, range| {
                        for line in &coverage[range] {
                            let text =
                                format!("{} — {}{}", line.label, line.description(), line.details);
                            let response = ui.add(egui::Label::new(&text).truncate());
                            match line.status {
                                SampleStatus::Failed(error) => {
                                    response.on_hover_text(format!("{text}\n{error}"))
                                }
                                _ => response.on_hover_text(&text),
                            };
                        }
                    });
            });
    }
}

fn collect_counts<'a>(
    connections: &'a [Connection],
    state: &'a DashboardState,
) -> DashboardReport<'a> {
    let mut rows = Vec::new();
    let mut coverage = Vec::new();
    // Prefix names with the connection when more than one is open, so
    // same-named entities across namespaces stay distinguishable.
    let multi = connections.len() > 1;
    for conn in connections.iter().filter(|conn| conn.can_manage()) {
        let prefix = |name: &str| {
            if multi {
                format!("{} · {name}", conn.name)
            } else {
                name.to_owned()
            }
        };
        let tree = &conn.tree;
        let observations = state.count_samples.get(&conn.profile_id);
        let queues = Sample::read(Some(&tree.queues), observations.map(|obs| &obs.queues));
        let topics = Sample::read(Some(&tree.topics), observations.map(|obs| &obs.topics));
        coverage.push(CoverageLine::counts(
            format!("{} · Queues", conn.name),
            &queues,
            |q| &q.runtime,
        ));
        coverage.push(CoverageLine::sample(
            format!("{} · Topic list", conn.name),
            &topics,
        ));
        if let Some(queue_rows) = queues.rows {
            for q in queue_rows {
                rows.push(Row {
                    ns: conn.profile_id,
                    connection_name: conn.name.clone(),
                    environment: conn.environment,
                    kind: "queue",
                    path: EntityPath::Queue(q.properties.name.clone()),
                    display: prefix(&q.properties.name),
                    counts: q.runtime.dashboard_counts(),
                    size_bytes: q.runtime.observed_size(),
                    quota_bytes: q.observed_quota(),
                    stale: queues.is_stale(),
                    observed_at: queues.observed_at,
                });
            }
        }
        let mut names: BTreeSet<&str> = topics
            .rows
            .into_iter()
            .flatten()
            .map(|topic| topic.properties.name.as_str())
            .collect();
        if topics.rows.is_none() {
            names.extend(tree.subscriptions.keys().map(String::as_str));
        }
        for topic in names {
            let mut sample = Sample::read(
                tree.subscriptions.get(topic),
                observations.and_then(|obs| obs.subscriptions.get(topic)),
            );
            // Failed or pending discovery cannot confirm cached membership.
            if sample.status == SampleStatus::Loaded
                && matches!(
                    topics.status,
                    SampleStatus::Updating | SampleStatus::Failed(_)
                )
            {
                sample.status = topics.status;
            }
            coverage.push(CoverageLine::counts(
                format!("{} · {topic} subscriptions", conn.name),
                &sample,
                |s| &s.runtime,
            ));
            if let Some(sub_rows) = sample.rows {
                for s in sub_rows {
                    rows.push(Row {
                        ns: conn.profile_id,
                        connection_name: conn.name.clone(),
                        environment: conn.environment,
                        kind: "subscription",
                        path: EntityPath::Subscription {
                            topic: s.properties.topic.clone(),
                            name: s.properties.name.clone(),
                        },
                        display: prefix(&format!("{}/{}", s.properties.topic, s.properties.name)),
                        counts: s.runtime.dashboard_counts(),
                        size_bytes: s.runtime.observed_size(),
                        quota_bytes: None,
                        stale: sample.is_stale(),
                        observed_at: sample.observed_at,
                    });
                }
            }
        }
    }
    DashboardReport { rows, coverage }
}

/// Current membership only. A previous sample during refresh is not enough
/// to resolve a saved source. Reading this list never triggers discovery.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn current_investigation_sources(
    connections: &[Connection],
    state: &DashboardState,
) -> Vec<(NamespaceId, EntityPath)> {
    collect_counts(connections, state)
        .rows
        .into_iter()
        .filter(|row| !row.stale)
        .map(|row| (row.ns, row.path))
        .collect()
}

/// Snapshot eligible loaded targets independently of dashboard count filters.
/// Stale observations are not current broker counts. No discovery is started.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn investigation_sources(
    connections: &[Connection],
    state: &DashboardState,
) -> Vec<(NamespaceId, EntityPath, Option<u64>)> {
    let report = collect_counts(connections, state);
    let mut result = Vec::new();
    for row in report.rows {
        let count = row.counts.dead_letter.and_then(|n| u64::try_from(n).ok());
        result.push((row.ns, row.path, if row.stale { None } else { count }));
    }
    for conn in connections.iter().filter(|conn| conn.is_connected()) {
        if let Some(path @ (EntityPath::Queue(_) | EntityPath::Subscription { .. })) = &conn.scope {
            result.push((conn.profile_id, path.clone(), None));
        }
    }
    result
}

fn filter_and_sort_rows(mut rows: Vec<Row>, state: &DashboardState) -> Vec<Row> {
    let needle = state.filter_query.trim().to_lowercase();
    rows.retain(|row| {
        if !state.env_filter.matches(row.environment) {
            return false;
        }
        if state.dlq_only && row.counts.dead_letter <= Some(0) {
            return false;
        }
        if !needle.is_empty()
            && !row.display.to_lowercase().contains(&needle)
            && !row.connection_name.to_lowercase().contains(&needle)
        {
            return false;
        }
        true
    });

    let column = state.sort_column;
    let direction = state.sort_direction;
    rows.sort_by(|a, b| compare_rows(a, b, column, direction));
    rows
}

fn compare_rows(
    a: &Row,
    b: &Row,
    column: DashboardSortColumn,
    direction: SortDirection,
) -> Ordering {
    let count = |left: Option<i128>, right: Option<i128>| match (left, right) {
        (Some(x), Some(y)) => apply_direction(x.cmp(&y), direction),
        _ => right.is_some().cmp(&left.is_some()),
    };
    let primary = match column {
        DashboardSortColumn::Kind => apply_direction(a.kind.cmp(b.kind), direction),
        DashboardSortColumn::Name => {
            apply_direction(cmp_case_insensitive(&a.display, &b.display), direction)
        }
        DashboardSortColumn::Active => count(a.counts.active, b.counts.active),
        DashboardSortColumn::DeadLetter => count(a.counts.dead_letter, b.counts.dead_letter),
        DashboardSortColumn::Scheduled => count(a.counts.scheduled, b.counts.scheduled),
        DashboardSortColumn::Total => count(a.counts.total(), b.counts.total()),
        DashboardSortColumn::SizeQuota => compare_size_quota(a, b, direction),
    };
    primary
        .then_with(|| cmp_case_insensitive(&a.display, &b.display))
        .then_with(|| a.kind.cmp(b.kind))
        .then_with(|| a.ns.cmp(&b.ns))
}

fn compare_size_quota(a: &Row, b: &Row, direction: SortDirection) -> Ordering {
    // Entities with size/quota always sort ahead of entities without ("—").
    let key = |row: &Row| -> Option<(f64, u64)> {
        if let Some(ratio) = row.quota_ratio() {
            Some((ratio, row.size_bytes.unwrap_or(0)))
        } else {
            row.size_bytes.map(|size| (-1.0, size))
        }
    };
    match (key(a), key(b)) {
        (Some((ra, sa)), Some((rb, sb))) => {
            let ord = ra.total_cmp(&rb).then_with(|| sa.cmp(&sb));
            apply_direction(ord, direction)
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn apply_direction(ord: Ordering, direction: SortDirection) -> Ordering {
    match direction {
        SortDirection::Ascending => ord,
        SortDirection::Descending => ord.reverse(),
    }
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

fn format_size_quota(size_bytes: Option<u64>, quota_bytes: Option<u64>) -> String {
    let Some(size) = size_bytes else {
        return "—".to_owned();
    };
    let size_text = format_bytes(size);
    let Some(quota) = quota_bytes.filter(|&bytes| bytes > 0) else {
        return size_text;
    };
    #[allow(clippy::cast_precision_loss)]
    let pct = (size as f64 / quota as f64) * 100.0;
    let pct_text = if size == 0 {
        "0%".to_owned()
    } else if pct < 0.1 {
        "<0.1%".to_owned()
    } else if pct < 10.0 {
        format!("{pct:.1}%")
    } else {
        format!("{pct:.0}%")
    };
    format!("{size_text} ({pct_text})")
}

#[allow(clippy::cast_precision_loss)]
fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else if bytes < GIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    }
}

fn count_text(value: Option<i128>) -> String {
    value.map_or_else(|| "—".into(), |n| n.to_string())
}

fn num(row: &mut egui_extras::TableRow<'_, '_>, value: Option<i128>) {
    row.col(|ui| {
        let text = egui::RichText::new(count_text(value)).monospace();
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(text);
        });
    });
}

#[cfg(test)]
mod tests {
    use sift_mgmt::{
        EntityRuntimeInfo, MessageCountDetails, QueueInfo, QueueProperties, SubscriptionInfo,
        SubscriptionProperties,
    };
    use uuid::Uuid;

    use super::*;
    use crate::state::{EntityTree, Loadable};

    fn queue(
        name: &str,
        active: i64,
        dead_letter: i64,
        scheduled: i64,
        size_in_bytes: i64,
        max_size_mb: i64,
    ) -> QueueInfo {
        QueueInfo {
            properties: QueueProperties {
                name: name.to_owned(),
                max_size_in_megabytes: max_size_mb,
                ..QueueProperties::default()
            },
            runtime: EntityRuntimeInfo {
                message_count: active + dead_letter + scheduled,
                size_in_bytes,
                count_details: MessageCountDetails {
                    active,
                    dead_letter,
                    scheduled,
                    ..MessageCountDetails::default()
                },
                ..EntityRuntimeInfo::default()
            },
        }
    }

    fn subscription(topic: &str, name: &str, active: i64, dead_letter: i64) -> SubscriptionInfo {
        SubscriptionInfo {
            properties: SubscriptionProperties {
                topic: topic.to_owned(),
                name: name.to_owned(),
                ..SubscriptionProperties::default()
            },
            runtime: EntityRuntimeInfo {
                missing: sift_mgmt::model::MissingRuntimeFields {
                    size_in_bytes: true,
                    ..Default::default()
                },
                message_count: active + dead_letter,
                count_details: MessageCountDetails {
                    active,
                    dead_letter,
                    ..MessageCountDetails::default()
                },
                ..EntityRuntimeInfo::default()
            },
        }
    }

    fn sample_connections() -> Vec<Connection> {
        let mut prod = Connection::connecting(
            Uuid::from_u128(1),
            "Prod".into(),
            Some(ProfileEnvironment::Prod),
        );
        prod.tree = EntityTree {
            queues: Loadable::Loaded(vec![
                queue("orders", 120, 42, 3, 850 * 1024 * 1024, 1024),
                queue("billing", 15, 0, 10, 12 * 1024 * 1024, 1024),
            ]),
            subscriptions: [(
                "events".to_owned(),
                Loadable::Loaded(vec![subscription("events", "audit", 8, 95)]),
            )]
            .into_iter()
            .collect(),
            ..EntityTree::default()
        };

        let mut staging = Connection::connecting(
            Uuid::from_u128(2),
            "Staging".into(),
            Some(ProfileEnvironment::Staging),
        );
        staging.tree = EntityTree {
            queues: Loadable::Loaded(vec![queue("shipments", 500, 7, 0, 200 * 1024, 2048)]),
            ..EntityTree::default()
        };

        let mut dev = Connection::connecting(
            Uuid::from_u128(3),
            "Dev".into(),
            Some(ProfileEnvironment::Dev),
        );
        dev.tree = EntityTree {
            queues: Loadable::Loaded(vec![queue("sandbox", 4, 0, 0, 0, 1024)]),
            ..EntityTree::default()
        };

        let mut connections = vec![prod, staging, dev];
        for connection in &mut connections {
            connection.info = Some(sift_mgmt::NamespaceInfo {
                name: connection.name.clone(),
                ..Default::default()
            });
        }
        connections
    }

    #[test]
    fn dead_letter_sort_bubbles_hot_dlqs_and_dlq_only_filters_zeros() {
        let connections = sample_connections();
        let mut state = DashboardState::default();
        state.toggle_sort(DashboardSortColumn::DeadLetter);
        assert_eq!(state.sort_column, DashboardSortColumn::DeadLetter);
        assert_eq!(state.sort_direction, SortDirection::Descending);

        let sorted = filter_and_sort_rows(collect_counts(&connections, &state).rows, &state);
        let dlqs: Vec<i128> = sorted.iter().filter_map(|r| r.counts.dead_letter).collect();
        assert_eq!(dlqs, vec![95, 42, 7, 0, 0]);
        assert_eq!(sorted[0].display, "Prod · events/audit");
        assert_eq!(sorted[1].display, "Prod · orders");

        state.dlq_only = true;
        let only_dlq = filter_and_sort_rows(collect_counts(&connections, &state).rows, &state);
        assert_eq!(
            only_dlq
                .iter()
                .filter_map(|r| r.counts.dead_letter)
                .collect::<Vec<_>>(),
            vec![95, 42, 7]
        );
    }

    #[test]
    fn environment_and_name_filters_compose_cleanly() {
        let connections = sample_connections();
        let mut state = DashboardState {
            env_filter: DashboardEnvFilter::Prod,
            ..DashboardState::default()
        };
        let prod_rows = filter_and_sort_rows(collect_counts(&connections, &state).rows, &state);
        assert_eq!(prod_rows.len(), 3);
        assert!(
            prod_rows
                .iter()
                .all(|r| r.environment == Some(ProfileEnvironment::Prod))
        );

        state.filter_query = "ORD".into();
        let matched = filter_and_sort_rows(collect_counts(&connections, &state).rows, &state);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].display, "Prod · orders");

        state.env_filter = DashboardEnvFilter::Dev;
        state.filter_query.clear();
        let dev_rows = filter_and_sort_rows(collect_counts(&connections, &state).rows, &state);
        assert_eq!(dev_rows.len(), 1);
        assert_eq!(dev_rows[0].display, "Dev · sandbox");
    }

    #[test]
    fn size_quota_sorting_keeps_unavailable_subscriptions_last_in_both_directions() {
        let connections = sample_connections();
        let mut state = DashboardState::default();
        state.toggle_sort(DashboardSortColumn::SizeQuota);
        assert_eq!(state.sort_direction, SortDirection::Descending);

        let desc = filter_and_sort_rows(collect_counts(&connections, &state).rows, &state);
        assert_eq!(desc[0].display, "Prod · orders"); // ~83%
        assert_eq!(desc[1].display, "Prod · billing"); // ~1.2%
        assert_eq!(desc.last().expect("sub row").kind, "subscription");
        assert_eq!(desc.last().expect("sub row").size_quota_text(), "—");

        state.toggle_sort(DashboardSortColumn::SizeQuota);
        assert_eq!(state.sort_direction, SortDirection::Ascending);
        let asc = filter_and_sort_rows(collect_counts(&connections, &state).rows, &state);
        assert_eq!(asc[0].display, "Dev · sandbox"); // 0%
        assert_eq!(asc.last().expect("sub row").kind, "subscription");
    }

    #[test]
    fn format_size_quota_renders_compact_human_readable_values() {
        assert_eq!(format_size_quota(None, None), "—");
        assert_eq!(
            format_size_quota(Some(0), Some(1024 * 1024 * 1024)),
            "0 B (0%)"
        );
        assert_eq!(
            format_size_quota(Some(256 * 1024), Some(1024 * 1024 * 1024)),
            "256.0 KiB (<0.1%)"
        );
        assert_eq!(
            format_size_quota(Some(12 * 1024 * 1024), Some(1024 * 1024 * 1024)),
            "12.0 MiB (1.2%)"
        );
        assert_eq!(
            format_size_quota(Some(850 * 1024 * 1024), Some(1024 * 1024 * 1024)),
            "850.0 MiB (83%)"
        );
        assert_eq!(format_size_quota(Some(2048), None), "2.0 KiB");
    }
}
