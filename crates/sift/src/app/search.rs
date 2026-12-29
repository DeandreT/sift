//! Review a fixed list of targets. Never feed a search hit into a message-action tab.
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded};
use sift_backend::archive::reader::{Bounds, Stop};
use sift_backend::investigation::search::{Detail, InspectError, Mode, Query, Results, valid_id};
use sift_backend::investigation::{Coverage, Limits, MAX_SOURCES, Target, Update};
use sift_backend::{BackendHandle, MessageSource, RouteConnection};
use sift_core::message::{PropertyKind, PropertyValue};

use super::investigation::controls;
use super::{CommandPort, SiftApp, TabId};
use crate::ui::dashboard;

struct Choice {
    label: String,
    target: Target,
    route: RouteConnection,
    selected: bool,
}

enum Finished {
    Scan(Result<Results, Stop>),
    Inspect(usize, Result<Detail, InspectError>),
}

struct Worker {
    cancel: Sender<()>,
    updates: Receiver<Update>,
    result: Receiver<Finished>,
    progress: Vec<(String, Option<Update>)>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.cancel.try_send(());
    }
}

pub(super) struct Dialog {
    choices: Vec<Choice>,
    filter: String,
    saved: super::saved::SavePanel,
    limits: Limits,
    mode: Mode,
    kind: PropertyKind,
    input: String,
    worker: Option<Worker>,
    results: Option<Arc<Results>>,
    detail: Option<(usize, Detail)>,
    note: Option<&'static str>,
}

impl SiftApp {
    fn selected_correlation(&mut self) -> Option<PropertyValue> {
        let TabId::Entity(scoped) = self.active_dock_tab()? else {
            return None;
        };
        let tab = self.open_entities.get_mut(&scoped)?;
        let source = tab.page.message_sub_queue()?;
        let row = tab.view_mut(source).selected_message()?;
        row.broker_ids
            .as_ref()?
            .correlation
            .as_ref()
            .filter(|id| valid_id(id))
            .cloned()
    }

    pub(super) fn search_menu(&mut self, ui: &mut egui::Ui) {
        let available = self.search.is_none();
        if ui
            .add_enabled(available, egui::Button::new("Find messages…"))
            .clicked()
        {
            self.search = Some(Dialog::new(self, Mode::Message));
            ui.close();
        }
        if ui
            .add_enabled(available, egui::Button::new("Trace correlation…"))
            .clicked()
        {
            self.search = Some(Dialog::new(self, Mode::Trace));
            ui.close();
        }
        let pivot = self.selected_correlation();
        if ui
            .add_enabled(
                available && pivot.is_some(),
                egui::Button::new("Trace selected message’s correlation…"),
            )
            .clicked()
            && let Some(id) = pivot
        {
            let mut dialog = Dialog::new(self, Mode::Trace);
            dialog.pivot(&id);
            self.search = Some(dialog);
            ui.close();
        }
    }

    pub(super) fn show_search(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.search.take() else {
            return;
        };
        dialog.poll(ctx);
        let mut close = false;
        egui::Window::new("Find messages and trace correlation")
            .default_width(760.0)
            .collapsible(false)
            .vscroll(true)
            .show(ctx, |ui| {
                ui.weak("Read-only Peek · no locks, payloads or message actions");
                if let Some(job) = &dialog.worker {
                    job.show(ui);
                } else if let Some(results) = dialog.results.clone() {
                    dialog.show_results(ui, self, &results);
                } else {
                    dialog.review(ui, self);
                }
                if let Some(note) = dialog.note {
                    ui.label(note);
                }
                if dialog.worker.is_none() {
                    close = ui.button("Close search").clicked();
                }
            });
        if !close {
            self.search = Some(dialog);
        }
    }
}

impl Dialog {
    fn new(app: &SiftApp, mode: Mode) -> Self {
        let mut choices = Vec::new();
        for (ns, entity, _) in dashboard::investigation_sources(&app.connections, &app.dashboard) {
            let Some(conn) = app
                .connection(ns)
                .filter(|conn| conn.allows_entity(&entity))
            else {
                continue;
            };
            let Some(host) = conn.info.as_ref().and_then(|i| i.namespace_host.as_ref()) else {
                continue;
            };
            for source in [
                MessageSource::main(entity.clone()),
                MessageSource::dead_letter(entity),
            ] {
                let section = if source.is_dead_letter() {
                    "DLQ"
                } else {
                    "Main"
                };
                let target = Target {
                    profile: ns,
                    host: host.clone(),
                    source,
                    broker_count: None,
                };
                choices.push(Choice {
                    label: format!("{} · {section} · {}", conn.name, target.label()),
                    target,
                    route: RouteConnection {
                        ns,
                        generation: conn.generation,
                    },
                    selected: false,
                });
            }
        }
        choices.sort_by(|a, b| a.label.cmp(&b.label));
        Self {
            choices,
            filter: String::new(),
            saved: super::saved::SavePanel::default(),
            limits: Limits::default(),
            mode,
            kind: PropertyKind::String,
            input: String::new(),
            worker: None,
            results: None,
            detail: None,
            note: None,
        }
    }

    pub(super) fn restore(
        app: &SiftApp,
        plan: &sift_backend::investigation::saved::Definition,
    ) -> Self {
        use sift_backend::investigation::saved::Criteria;
        let Criteria::Search { mode, id_type, id } = &plan.criteria else {
            unreachable!()
        };
        let mut dialog = Self::new(app, *mode);
        dialog.kind = id_type.kind();
        dialog.input = id
            .as_ref()
            .map(|value| value.text().into_owned())
            .unwrap_or_default();
        dialog.limits = plan.limits.clone();
        dialog.filter.clone_from(&plan.source_filter);
        dialog.saved = super::saved::SavePanel::restored(plan);
        for choice in &mut dialog.choices {
            choice.selected = super::saved::position(plan, &choice.target) != usize::MAX;
        }
        dialog
            .choices
            .sort_by_key(|choice| super::saved::position(plan, &choice.target));
        dialog
    }

    fn pivot(&mut self, id: &PropertyValue) {
        self.mode = Mode::Trace;
        self.kind = id.kind();
        self.input = id.text().into_owned();
        self.back();
    }

    fn back(&mut self) {
        self.detail = None;
        self.results = None;
        self.note = None;
    }

    fn selected(&self) -> impl Iterator<Item = &Choice> {
        self.choices.iter().filter(|choice| choice.selected)
    }

    fn review(&mut self, ui: &mut egui::Ui, app: &SiftApp) {
        ui.horizontal_wrapped(|ui| {
            ui.radio_value(&mut self.mode, Mode::Message, "Message ID");
            ui.radio_value(&mut self.mode, Mode::Correlation, "Correlation ID");
            ui.radio_value(&mut self.mode, Mode::Trace, "Trace correlation");
        });
        ui.horizontal_wrapped(|ui| {
            for kind in [
                PropertyKind::String,
                PropertyKind::Ulong,
                PropertyKind::Uuid,
                PropertyKind::Binary,
            ] {
                ui.selectable_value(&mut self.kind, kind, kind.label());
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.input)
                    .hint_text("Exact ID · binary as base64")
                    .char_limit(6000),
            );
        });
        self.sources(ui);
        let count = self.selected().count();
        let l = &mut self.limits;
        ui.horizontal_wrapped(|ui| {
            ui.label("Each source");
            controls(
                ui,
                &mut l.per_source,
                &mut l.source_bytes,
                &mut l.source_ms,
                120_000,
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Entire scan");
            controls(
                ui,
                &mut l.total,
                &mut l.total_bytes,
                &mut l.total_ms,
                600_000,
            );
        });
        let id = self.kind.parse(&self.input).filter(valid_id);
        let ready = (1..=MAX_SOURCES).contains(&count) && id.is_some();
        if ui
            .add_enabled(ready, egui::Button::new("Start read-only search"))
            .clicked()
            && let Some(id) = &id
        {
            let query = self.query(id.clone());
            self.start(app, query);
            return;
        }
        let choices = &self.choices;
        let filter = &self.filter;
        let mode = self.mode;
        let limits = &self.limits;
        self.saved.show(ui, app, ready, |settings, config| {
            let (targets, routes) = choices
                .iter()
                .filter(|c| c.selected)
                .map(|c| (c.target.clone(), c.route))
                .unzip();
            let query = Query {
                version: 1,
                targets,
                limits: limits.clone(),
                mode,
                id: id.ok_or("Enter a valid ID.")?,
            };
            Ok((settings.search(config, &query, filter)?, routes))
        });
    }

    #[cfg(test)]
    pub(super) fn reviewed_settings(&self) -> (Query, &str, bool) {
        let id = self.kind.parse(&self.input).expect("restored typed ID");
        (
            self.query(id),
            &self.filter,
            self.saved.settings.selected_only,
        )
    }

    fn query(&self, id: PropertyValue) -> Query {
        Query {
            version: 1,
            targets: self.selected().map(|c| c.target.clone()).collect(),
            limits: self.limits.clone(),
            mode: self.mode,
            id,
        }
    }

    fn sources(&mut self, ui: &mut egui::Ui) {
        ui.label("Loaded sources only. Refresh Dashboard before opening to update this list.");
        self.saved.layout(ui);
        ui.add(
            egui::TextEdit::singleline(&mut self.filter)
                .hint_text("Filter by profile, namespace, queue, subscription or DLQ"),
        );
        let filter = self.filter.to_lowercase();
        ui.horizontal(|ui| {
            if self.saved.pinned() {
                return;
            }
            if ui.button("Select filtered").clicked() {
                for choice in &mut self.choices {
                    choice.selected |= choice.label.to_lowercase().contains(&filter);
                }
            }
            if ui.button("Clear selection").clicked() {
                for choice in &mut self.choices {
                    choice.selected = false;
                }
            }
        });
        egui::ScrollArea::vertical()
            .max_height(200.0)
            .id_salt("sources")
            .show(ui, |ui| {
                for choice in &mut self.choices {
                    if choice.selected
                        || (!self.saved.settings.selected_only
                            && choice.label.to_lowercase().contains(&filter))
                    {
                        ui.add_enabled(
                            !self.saved.pinned(),
                            egui::Checkbox::new(&mut choice.selected, &choice.label),
                        );
                    }
                }
            });
        let count = self.selected().count();
        ui.label(format!(
            "Selected {count} / {MAX_SOURCES} · checked rows stay visible"
        ));
    }

    fn start(&mut self, app: &SiftApp, query: Query) {
        if query.validate().is_err() {
            self.note = Some("Check the exact ID, limits and selected sources.");
            return;
        }
        let routes: Vec<_> = self.selected().map(|c| c.route).collect();
        if let Err(reason) = self.saved.check(app, &query.targets, &routes) {
            self.note = Some(reason);
            return;
        }
        let labels = self.selected().map(|c| c.label.clone()).collect();
        self.spawn(app, labels, move |handle, cancel, send| {
            Finished::Scan(query.run(
                &cancel,
                |probe| probe.peek(&handle, routes[probe.index()]),
                |update| {
                    let _ = send.try_send(update);
                    Ok(())
                },
            ))
        });
    }

    fn spawn(
        &mut self,
        app: &SiftApp,
        labels: Vec<String>,
        work: impl FnOnce(BackendHandle, Receiver<()>, Sender<Update>) -> Finished + Send + 'static,
    ) {
        self.note = None;
        self.detail = None;
        let handle = match &app.backend {
            CommandPort::Live(handle) => handle.clone(),
            #[cfg(test)]
            CommandPort::Fixture(_) => {
                self.note = Some("No live reader.");
                return;
            }
        };
        let (cancel, signal) = bounded(1);
        let (send, updates) = bounded(64);
        let (finish, result) = bounded(1);
        if std::thread::Builder::new()
            .name("sift-search".into())
            .spawn(move || {
                let _ = finish.send(work(handle, signal, send));
            })
            .is_err()
        {
            self.note = Some("Cannot start search worker.");
            return;
        }
        self.worker = Some(Worker {
            cancel,
            updates,
            result,
            progress: labels.into_iter().map(|label| (label, None)).collect(),
        });
    }

    pub(super) fn cancel(&self) -> bool {
        if let Some(job) = &self.worker {
            let _ = job.cancel.try_send(());
            return true;
        }
        false
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let Some(job) = &mut self.worker else { return };
        for update in job.updates.try_iter() {
            job.progress[update.index].1 = Some(update);
        }
        match job.result.try_recv() {
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(40));
                return;
            }
            Err(_) => self.note = Some("Search interrupted."),
            Ok(Finished::Scan(Ok(results))) => self.results = Some(Arc::new(results)),
            Ok(Finished::Scan(Err(stop))) => self.note = Some(stop.label()),
            Ok(Finished::Inspect(index, Ok(detail))) => self.detail = Some((index, detail)),
            Ok(Finished::Inspect(_, Err(error))) => self.note = Some(error.label()),
        }
        self.worker = None;
    }

    fn show_results(&mut self, ui: &mut egui::Ui, app: &SiftApp, results: &Arc<Results>) {
        if ui.button("Review search again").clicked() {
            self.back();
            return;
        }
        if let Some((index, detail)) = &self.detail {
            let hit = &results.hits[*index];
            ui.strong(results.report.sources[hit.source].target.label());
            ui.label(format!(
                "#{} · {}",
                hit.sequence,
                hit.enqueued.as_deref().unwrap_or("unknown time")
            ));
            ui.monospace(serde_json::to_string_pretty(detail).unwrap_or_default());
            let id = detail
                .correlation
                .as_ref()
                .filter(|id| valid_id(id))
                .cloned();
            if ui
                .add_enabled(id.is_some(), egui::Button::new("Trace this correlation…"))
                .clicked()
                && let Some(id) = id
            {
                self.pivot(&id);
                return;
            }
        }
        let report = &results.report;
        ui.heading(format!(
            "{:?} · {} matches in {} inspected rows",
            results.mode,
            results.hits.len(),
            report.inspected
        ));
        ui.weak(results.notice);
        if report
            .sources
            .iter()
            .any(|f| !matches!(f.coverage, Coverage::Empty | Coverage::Complete))
        {
            ui.strong("Incomplete coverage. Missing hits may be outside the scan.");
        }
        for (index, f) in report.sources.iter().enumerate() {
            ui.label(format!(
                "[{index}] {} · {:?} · {} rows · {} bytes · {}",
                f.target.label(),
                f.coverage,
                f.inspected,
                f.body_bytes,
                f.stop.label()
            ));
        }
        ui.separator();
        ui.weak("Inspect rechecks one sequence and reveals private headers here only.");
        for (index, hit) in results.hits.iter().enumerate() {
            let mut label = format!(
                "{} · [{}] {} · #{}",
                hit.enqueued.as_deref().unwrap_or("Unknown time"),
                hit.source,
                report.sources[hit.source].target.source,
                hit.sequence
            );
            if hit.duplicate_message_id {
                label.push_str(" · repeated message ID");
            }
            if hit.source_change {
                label.push_str(" · source changed");
            }
            if let Some(ms) = hit.elapsed_ms {
                use std::fmt::Write as _;
                let _ = write!(label, " · +{ms} ms");
            }
            if ui.button(format!("Inspect · {label}")).clicked() {
                let Some(route) = self.selected().nth(hit.source).map(|c| c.route) else {
                    return;
                };
                let results = Arc::clone(results);
                self.spawn(app, vec![label], move |handle, cancel, _| {
                    let l = &results.report.limits;
                    let bounds = Bounds {
                        count: 1,
                        bytes: l.source_bytes.min(l.total_bytes),
                        until: Instant::now() + Duration::from_millis(l.source_ms.min(l.total_ms)),
                        cancel,
                    };
                    Finished::Inspect(index, results.inspect(index, &handle, route, &bounds))
                });
                return;
            }
        }
    }
}

impl Worker {
    fn show(&self, ui: &mut egui::Ui) {
        if ui.button("Cancel read").clicked() {
            let _ = self.cancel.try_send(());
        }
        for (label, update) in &self.progress {
            ui.label(label);
            if let Some(update) = update {
                let state = update
                    .finished
                    .map_or("Reading", |(_, reason)| reason.label());
                ui.weak(format!(
                    "{state} · {} rows · {} bytes",
                    update.inspected, update.body_bytes
                ));
            }
        }
    }
}
