//! Dashboard investigation is independent of the tab grid and held deliveries.

use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded};
use sift_backend::archive::reader::Stop;
use sift_backend::investigation::{
    self, Finding, Limits, MAX_ROWS, MAX_SOURCES, MIB, Report, Target, Update,
};
use sift_backend::{MessageSource, RouteConnection};

use super::{CommandPort, SiftApp};
use crate::ui::dashboard;

struct Choice {
    name: String,
    route: RouteConnection,
    target: Target,
    selected: bool,
}

struct Worker {
    cancel: Sender<()>,
    updates: Receiver<Update>,
    result: Receiver<Result<Report, Stop>>,
    progress: Vec<(String, Option<Update>)>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.cancel.try_send(());
    }
}

#[derive(Default)]
pub(super) struct Dialog {
    choices: Vec<Choice>,
    omitted: usize,
    search: String,
    saved: super::saved::SavePanel,
    property: String,
    limits: Limits,
    worker: Option<Worker>,
    pub(super) report: Option<Report>,
    note: Option<&'static str>,
}

impl SiftApp {
    pub(super) fn open_investigation(&mut self) {
        if self.investigation.is_some() {
            return;
        }
        let mut dialog = Dialog::default();
        let rows = dashboard::investigation_sources(&self.connections, &self.dashboard);
        for (ns, entity, broker_count) in rows {
            let Some(conn) = self.connection(ns) else {
                continue;
            };
            let host = conn
                .info
                .as_ref()
                .and_then(|info| info.namespace_host.clone());
            let Some(host) = host else {
                dialog.omitted += 1;
                continue;
            };
            if !conn.allows_entity(&entity) {
                dialog.omitted += 1;
                continue;
            }
            dialog.choices.push(Choice {
                name: conn.name.clone(),
                route: RouteConnection {
                    ns,
                    generation: conn.generation,
                },
                target: Target {
                    profile: ns,
                    host,
                    source: MessageSource::dead_letter(entity),
                    broker_count,
                },
                selected: false,
            });
        }
        self.investigation = Some(dialog);
    }

    pub(super) fn restore_investigation(
        &mut self,
        plan: &sift_backend::investigation::saved::Definition,
    ) {
        self.open_investigation();
        let Some(dialog) = &mut self.investigation else {
            return;
        };
        dialog.saved = super::saved::SavePanel::restored(plan);
        dialog.search.clone_from(&plan.source_filter);
        dialog.limits = plan.limits.clone();
        dialog.property = dialog.limits.property.take().unwrap_or_default();
        for choice in &mut dialog.choices {
            choice.selected = super::saved::position(plan, &choice.target) != usize::MAX;
        }
        dialog
            .choices
            .sort_by_key(|choice| super::saved::position(plan, &choice.target));
    }

    pub(super) fn show_investigation(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.investigation.take() else {
            return;
        };
        dialog.poll(ctx);
        let mut close = false;
        egui::Window::new("Dead-letter investigation")
            .default_width(660.0)
            .collapsible(false)
            .vscroll(true)
            .show(ctx, |ui| {
                ui.label("Read-only Peek · one source at a time · no message actions");
                ui.weak("Broker counts are dashboard samples, not scan totals. Queues can change.");
                if let Some(worker) = &dialog.worker {
                    worker.show(ui);
                } else if let Some(report) = &dialog.report {
                    if let Some(note) = results(ui, report) {
                        dialog.note = Some(note);
                    }
                } else {
                    dialog.settings(ui, self);
                }
                if let Some(note) = dialog.note {
                    ui.label(note);
                }
                if dialog.worker.is_none() {
                    close = ui.button("Close investigation").clicked();
                }
            });
        if !close {
            self.investigation = Some(dialog);
        }
    }
}

impl Dialog {
    pub(super) fn cancel(&self) -> bool {
        if let Some(job) = &self.worker {
            let _ = job.cancel.try_send(());
            return true;
        }
        false
    }

    fn settings(&mut self, ui: &mut egui::Ui, app: &SiftApp) {
        ui.label(
            "Loaded queues and subscriptions only. Refresh Dashboard before opening to update.",
        );
        if self.omitted != 0 {
            ui.label(format!(
                "{} unavailable targets (host or scope)",
                self.omitted
            ));
        }
        self.saved.layout(ui);
        ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Filter available targets"));
        let filter = self.search.to_lowercase();
        egui::ScrollArea::vertical()
            .max_height(210.0)
            .id_salt("investigation-sources")
            .show(ui, |ui| {
                for choice in &mut self.choices {
                    let label = format!("{} · {}", choice.name, choice.target.label());
                    // Keep checked targets visible when filtering the list.
                    if choice.selected
                        || (!self.saved.settings.selected_only
                            && label.to_lowercase().contains(&filter))
                    {
                        ui.add_enabled_ui(!self.saved.pinned(), |ui| {
                            ui.checkbox(&mut choice.selected, label);
                        });
                    }
                }
            });
        let count = self.choices.iter().filter(|c| c.selected).count();
        ui.label(format!("Selected: {count} / {MAX_SOURCES}"));
        ui.separator();
        let limits = &mut self.limits;
        ui.horizontal_wrapped(|ui| {
            ui.label("Each source");
            controls(
                ui,
                &mut limits.per_source,
                &mut limits.source_bytes,
                &mut limits.source_ms,
                120_000,
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Entire scan");
            controls(
                ui,
                &mut limits.total,
                &mut limits.total_bytes,
                &mut limits.total_ms,
                600_000,
            );
        });
        ui.add(egui::TextEdit::singleline(&mut self.property).hint_text("Optional property name"));
        ui.weak("Reason, property and description samples may contain sensitive text.");
        let missing = self.saved.needs_property() && self.property.trim().is_empty();
        if missing {
            ui.label("Re-enter the saved grouping key.");
        }
        let ready = (1..=MAX_SOURCES).contains(&count) && !missing;
        if ui
            .add_enabled(ready, egui::Button::new("Start read-only scan"))
            .clicked()
        {
            self.note = None;
            if let Err(error) = self.start(app) {
                self.note = Some(error);
            }
            return;
        }
        self.saved.show(ui, app, ready, |settings, config| {
            let (targets, routes): (Vec<_>, Vec<_>) = self
                .choices
                .iter()
                .filter(|c| c.selected)
                .map(|c| (c.target.clone(), c.route))
                .unzip();
            let mut limits = self.limits.clone();
            limits.property = (!self.property.is_empty()).then(|| self.property.clone());
            Ok((
                settings.dead_letters(config, &targets, limits, &self.search)?,
                routes,
            ))
        });
    }

    fn start(&mut self, app: &SiftApp) -> Result<(), &'static str> {
        let mut limits = self.limits.clone();
        limits.property = (!self.property.is_empty()).then(|| self.property.clone());
        let mut targets = Vec::new();
        let mut routes = Vec::new();
        for choice in self.choices.iter().filter(|choice| choice.selected) {
            targets.push(choice.target.clone());
            routes.push(choice.route);
        }
        limits
            .validate(&targets)
            .map_err(|_| "Check sources and limits.")?;
        self.saved.check(app, &targets, &routes)?;
        let progress = targets.iter().map(|t| (t.label(), None)).collect();
        let (cancel, signal) = bounded(1);
        let (send, updates) = bounded(64);
        let (finish, result) = bounded(1);
        let handle = match &app.backend {
            CommandPort::Live(handle) => Some(handle.clone()),
            #[cfg(test)]
            CommandPort::Fixture(_) => None,
        };
        std::thread::Builder::new()
            .name("sift-investigation".into())
            .spawn(move || {
                let report = investigation::investigate(
                    targets,
                    limits,
                    &signal,
                    |probe| {
                        let handle = handle.as_ref().ok_or(Stop::SourceError)?;
                        let route = routes.iter().find(|r| r.ns == probe.target().profile);
                        probe.peek(handle, *route.ok_or(Stop::SourceError)?)
                    },
                    |update| {
                        let _ = send.try_send(update);
                        Ok(())
                    },
                );
                let _ = finish.send(report);
            })
            .map_err(|_| "Cannot start the investigation worker.")?;
        self.worker = Some(Worker {
            cancel,
            updates,
            result,
            progress,
        });
        Ok(())
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let Some(job) = &mut self.worker else {
            return;
        };
        for update in job.updates.try_iter() {
            job.progress[update.index].1 = Some(update);
        }
        match job.result.try_recv() {
            Ok(Ok(report)) => self.report = Some(report),
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(40));
                return;
            }
            _ => self.note = Some("Scan interrupted. Check your connections."),
        }
        self.worker = None;
    }
}

pub(super) fn controls(
    ui: &mut egui::Ui,
    count: &mut u32,
    bytes: &mut u64,
    ms: &mut u64,
    max_ms: u64,
) {
    ui.add(
        egui::DragValue::new(count)
            .range(1..=MAX_ROWS)
            .suffix(" rows"),
    );
    let mut mib = *bytes / MIB;
    if bytes.is_multiple_of(MIB) {
        ui.add(egui::DragValue::new(&mut mib).range(1..=512).suffix(" MiB"));
        *bytes = mib * MIB;
    } else {
        ui.add(
            egui::DragValue::new(bytes)
                .range(1..=512 * MIB)
                .suffix(" bytes"),
        );
    }
    ui.add(egui::DragValue::new(ms).range(1..=max_ms).suffix(" ms"));
}

fn broker(count: Option<u64>) -> String {
    count.map_or_else(|| "unknown".into(), |n| n.to_string())
}

impl Worker {
    fn show(&self, ui: &mut egui::Ui) {
        if ui.button("Cancel scan").clicked() {
            let _ = self.cancel.try_send(());
        }
        for (label, update) in &self.progress {
            ui.label(label);
            if let Some(update) = update {
                let state = update.finished.map_or("Scanning", |(_, stop)| stop.label());
                ui.label(format!(
                    "{state} · {} inspected · {} body bytes · broker {}",
                    update.inspected,
                    update.body_bytes,
                    broker(update.broker_count)
                ));
            } else {
                ui.weak("Waiting");
            }
        }
    }
}

fn results(ui: &mut egui::Ui, report: &Report) -> Option<&'static str> {
    ui.label(format!(
        "{} inspected · {} body bytes",
        report.inspected, report.body_bytes
    ));
    ui.weak(
        "Times are Enqueued, not dead-letter times. Complete means the current end was reached.",
    );
    ui.weak("JSON includes labels, sequences and description samples. Choose a private new file.");
    let mut note = None;
    if ui.button("Export investigation JSON…").clicked()
        && let Some(path) = rfd::FileDialog::new()
            .set_file_name("investigation.json")
            .save_file()
    {
        note = Some(if report.export(&path).is_ok() {
            "Saved investigation report."
        } else {
            "Cannot create report. Choose a new writable file."
        });
    }
    for source in &report.sources {
        ui.separator();
        ui.strong(source.target.label());
        ui.label(format!(
            "{:?} · broker {} · {} inspected · {} body bytes · {}",
            source.coverage,
            broker(source.target.broker_count),
            source.inspected,
            source.body_bytes,
            source.stop.label()
        ));
        ui.push_id(source.target.label(), |ui| groups(ui, source));
    }
    note
}

fn groups(ui: &mut egui::Ui, source: &Finding) {
    for (index, group) in source.groups.iter().enumerate() {
        let reason = group.reason.as_deref().unwrap_or("(missing reason)");
        let property = group.property_value.as_deref().unwrap_or("—");
        let oldest = group.oldest_enqueued.as_deref().unwrap_or("unknown");
        let newest = group.newest_enqueued.as_deref().unwrap_or("unknown");
        let count = group.messages.len();
        let label = format!("{count} × {reason} · property {property} · {oldest} → {newest}");
        egui::CollapsingHeader::new(label)
            .id_salt(index)
            .show(ui, |ui| {
                ui.label(source.target.label());
                for row in &group.messages {
                    let time = row.enqueued.as_deref().unwrap_or("unknown");
                    let text = row.description.as_deref().unwrap_or("No description");
                    ui.label(format!("#{} · Enqueued {time} · {text}", row.sequence));
                }
            });
    }
}
