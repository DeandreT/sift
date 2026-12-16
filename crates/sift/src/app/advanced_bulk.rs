use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::Duration;

use sift_backend::bulk::{Job, Limits, Monitor, Plan, Result, review};
use sift_backend::{Command, NamespaceId, RouteConnection};
use sift_core::config::NamespaceProfile;

use super::SiftApp;

enum Ready {
    Reviewed(Box<Plan>),
    Approved(Box<Job>, Monitor),
}

pub(super) struct Dialog {
    profile: NamespaceProfile,
    route: RouteConnection,
    scope: Option<sift_backend::EntityPath>,
    #[cfg(test)]
    pub(super) receipt_selection: Option<PathBuf>,
    #[cfg(test)]
    pub(super) manifest_selection: Option<PathBuf>,
    manifest: Option<PathBuf>,
    root: Option<PathBuf>,
    receipts: Option<PathBuf>,
    limits: Limits,
    pending: Option<Receiver<Result<Ready>>>,
    cancel: Arc<AtomicBool>,
    plan: Option<Box<Plan>>,
    names: Vec<String>,
    monitor: Option<Monitor>,
    submitted: bool,
    total: usize,
    status: String,
}

impl SiftApp {
    pub(super) fn open_bulk(&mut self, ns: NamespaceId) {
        if self.bulk.is_some() {
            return;
        }
        let Some(profile) = self.config.profile(ns).cloned() else {
            self.toast(egui_toast::ToastKind::Error, "Select a saved profile.");
            return;
        };
        if let Some(connection) = self.connection(ns) {
            let route = RouteConnection {
                ns,
                generation: connection.generation,
            };
            self.bulk = Some(Dialog::new(profile, route, connection.scope.clone()));
        }
    }

    fn bulk_current(&self, dialog: &Dialog) -> bool {
        let ns = dialog.route.ns;
        self.config.profile(ns) == Some(&dialog.profile)
            && self.connection(ns).is_some_and(|c| {
                c.generation == dialog.route.generation
                    && c.is_connected()
                    && c.environment == dialog.profile.environment
                    && c.scope == dialog.scope
                    && dialog
                        .plan
                        .as_ref()
                        .is_none_or(|p| p.targets().all(|t| c.allows_entity(t)))
            })
    }

    pub(super) fn show_bulk(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.bulk.take() else {
            return;
        };
        match dialog.poll() {
            Ok(Some(Ready::Reviewed(_))) if dialog.cancel.load(Ordering::Relaxed) => {
                dialog.status = "Review cancelled.".into();
            }
            Ok(Some(Ready::Reviewed(plan))) => {
                dialog.names = vec![String::new(); plan.groups().len()];
                dialog.total = plan.rows().len();
                dialog.plan = Some(plan);
            }
            Ok(Some(Ready::Approved(job, monitor))) => {
                if self.bulk_current(&dialog)
                    && !dialog.cancel.load(Ordering::Relaxed)
                    && self.backend.try_send(Command::AdvancedBulk(job))
                {
                    dialog.submitted = true;
                    dialog.monitor = Some(monitor);
                } else {
                    dialog.status = "Stopped before submission.".into();
                }
            }
            Ok(None) => {}
            Err(error) => dialog.status = error.into(),
        }
        let current = self.bulk_current(&dialog);
        if !current {
            dialog.stop();
        }
        let mut close = false;
        egui::Modal::new(egui::Id::new("advanced-bulk")).show(ctx, |ui| {
            ui.set_width(620.0_f32.min(ctx.content_rect().width() - 48.0));
            ui.heading("Advanced bulk job");
            ui.label(format!(
                "{} · {:?} · {}",
                dialog.profile.name, dialog.profile.environment, dialog.route.ns
            ));
            if !current {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    "Connection or scope changed. Reopen this job.",
                );
            }
            egui::ScrollArea::vertical()
                .max_height(ctx.content_rect().height() * 0.65)
                .show(ui, |ui| {
                    dialog.show(ui, current && !dialog.cancel.load(Ordering::Relaxed));
                });
            ui.separator();
            if dialog.pending.is_some() || dialog.monitor.is_some() {
                ctx.request_repaint_after(Duration::from_millis(100));
                if ui.button("Stop queued work").clicked() {
                    dialog.stop();
                }
            } else {
                close = ui.button("Close").clicked();
            }
        });
        if !close {
            self.bulk = Some(dialog);
        }
    }
}

impl Dialog {
    fn new(
        profile: NamespaceProfile,
        route: RouteConnection,
        scope: Option<sift_backend::EntityPath>,
    ) -> Self {
        Self {
            profile,
            route,
            scope,
            #[cfg(test)]
            receipt_selection: None,
            #[cfg(test)]
            manifest_selection: None,
            manifest: None,
            root: None,
            receipts: None,
            limits: Limits::default(),
            pending: None,
            cancel: Arc::default(),
            plan: None,
            names: Vec::new(),
            monitor: None,
            submitted: false,
            total: 0,
            status: String::new(),
        }
    }

    fn pick_receipts(&mut self) -> Option<PathBuf> {
        #[cfg(test)]
        {
            self.receipt_selection.take()
        }
        #[cfg(not(test))]
        rfd::FileDialog::new()
            .set_title(format!("Save bulk receipts for {}", self.profile.name))
            .set_file_name("receipts.jsonl")
            .save_file()
    }

    fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(monitor) = &self.monitor {
            monitor.cancel();
        }
    }

    fn poll(&mut self) -> Result<Option<Ready>> {
        if let Some(rx) = &self.pending {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => Err("File worker stopped."),
            };
            self.pending = None;
            return result.map(Some);
        }
        if let Some(monitor) = &self.monitor {
            let result = monitor.poll();
            if matches!(result, Ok(None)) {
                return Ok(None);
            }
            self.monitor = None;
            if let Some(r) = result? {
                self.status = format!(
                    "{} sent · {} rejected · {} unknown · {} not started. {}",
                    r.sent,
                    r.rejected,
                    r.unknown,
                    r.not_started,
                    r.detail.unwrap_or("")
                );
            }
        }
        Ok(None)
    }

    fn background(&mut self, work: impl FnOnce() -> Result<Ready> + Send + 'static) {
        let (tx, rx) = channel();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(work());
        });
    }

    fn show(&mut self, ui: &mut egui::Ui, current: bool) {
        if let Some(path) = &self.receipts {
            ui.label(format!("Receipts: {}", path.display()));
        }
        if let Some(monitor) = &self.monitor {
            ui.label(format!(
                "{} of {} processed",
                monitor.completed(),
                self.total
            ));
            ui.weak("Stopping cannot recall an in-flight message. Check unknown receipts.");
        } else if self.pending.is_some() {
            ui.spinner();
            ui.label("Preparing reviewed messages or receipt journal…");
        } else if !self.status.is_empty() {
            ui.label(&self.status);
        } else if self.plan.is_some() {
            self.review_panel(ui, current);
        } else if current {
            self.setup(ui);
        }
        if current
            && !self.submitted
            && self.pending.is_none()
            && (self.plan.is_some() || !self.status.is_empty())
            && ui.button("Back to settings").clicked()
        {
            self.plan = None;
            self.names.clear();
            self.status.clear();
            self.receipts = None;
            self.total = 0;
        }
    }

    fn setup(&mut self, ui: &mut egui::Ui) {
        if ui.button("Select JSONL manifest…").clicked() {
            #[cfg(test)]
            let path = self.manifest_selection.take();
            #[cfg(not(test))]
            let path = rfd::FileDialog::new().pick_file();
            self.manifest = path;
        }
        if let Some(path) = &self.manifest {
            ui.label(path.display().to_string());
        }
        ui.weak(
            "Optional: authorize files in a dedicated folder containing only approved payloads.",
        );
        if ui.button("Select payload folder…").clicked() {
            self.root = rfd::FileDialog::new().pick_folder();
        }
        if let Some(path) = &self.root {
            ui.label(path.display().to_string());
            if ui.button("Clear folder").clicked() {
                self.root = None;
            }
        }
        let limits = &mut self.limits;
        egui::Grid::new("bulk-limits").show(ui, |ui| {
            ui.label("Records");
            ui.add(egui::DragValue::new(&mut limits.records).range(1..=50_000));
            ui.end_row();
            ui.label("Body bytes");
            ui.add(egui::DragValue::new(&mut limits.bytes).range(1..=262_144));
            ui.end_row();
            ui.label("In-flight frame bytes");
            ui.add(egui::DragValue::new(&mut limits.in_flight).range(1..=16_777_216));
            ui.end_row();
            ui.label("Workers (more than one can reorder sends)");
            ui.add(egui::DragValue::new(&mut limits.workers).range(1..=8));
            ui.end_row();
            ui.label("Send timeout (ms)");
            ui.add(egui::DragValue::new(&mut limits.timeout_ms).range(1..=120_000));
            ui.end_row();
        });
        ui.checkbox(
            &mut limits.independent,
            "Send valid rows even if other rows are rejected",
        );
        if let Some(path) = self.manifest.clone()
            && ui.button("Review bulk job").clicked()
        {
            let profile = self.profile.clone();
            let root = self.root.clone();
            let limits = self.limits;
            let stop = self.cancel.clone();
            self.background(move || {
                review(&profile, &path, root.as_deref(), limits, None, || {
                    stop.load(Ordering::Relaxed)
                })
                .map(|plan| Ready::Reviewed(Box::new(plan)))
            });
        }
    }

    fn review_panel(&mut self, ui: &mut egui::Ui, current: bool) {
        let Some(plan) = &self.plan else { return };
        let rejected = plan.rows().iter().filter(|row| row.error.is_some()).count();
        ui.label(format!(
            "{} records · {rejected} rejected · {} workers · independent: {}",
            self.total, self.limits.workers, self.limits.independent
        ));
        let fresh = plan.current();
        if fresh {
            if let Ok(expiry) = time::OffsetDateTime::from_unix_timestamp(plan.expires_at()) {
                ui.label(format!(
                    "Review expires at {} {:02}:{:02}:{:02} UTC",
                    expiry.date(),
                    expiry.hour(),
                    expiry.minute(),
                    expiry.second()
                ));
            }
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        } else {
            ui.colored_label(
                ui.visuals().error_fg_color,
                "Review expired. Return to settings and review again.",
            );
        }
        ui.weak(
            "Frozen messages. Type each exact entity name without the queue: or topic: prefix.",
        );
        for (group, typed) in plan.groups().iter().zip(&mut self.names) {
            ui.label(format!("{} · {} messages", group.destination, group.count));
            let field = egui::TextEdit::singleline(typed)
                .id(egui::Id::new(("bulk-confirm", &group.destination)))
                .hint_text(&group.destination);
            ui.add(field);
        }
        egui::ScrollArea::both()
            .max_height(180.0)
            .show_rows(ui, 20.0, self.total, |ui, range| {
                for row in &plan.rows()[range] {
                    ui.monospace(format!(
                        "{} · {} · {} · {} · ID {} · correlation {}",
                        row.line,
                        row.id.as_deref().unwrap_or("—"),
                        row.destination.as_deref().unwrap_or("—"),
                        row.error.unwrap_or("ready"),
                        row.message_id.as_deref().unwrap_or("—"),
                        row.correlation_id.as_deref().unwrap_or("—")
                    ));
                }
            });
        if !plan.ready() {
            ui.label(
                "Job blocked. Fix validation errors or explicitly choose independent rejection.",
            );
        }
        let enabled = current && fresh && plan.confirm(&self.profile, &self.names).is_ok();
        if ui
            .add_enabled(
                enabled,
                egui::Button::new("Send reviewed job and save receipts…"),
            )
            .clicked()
            && let Some(path) = self.pick_receipts()
            && let Some(plan) = self.plan.take()
        {
            self.receipts = Some(path.clone());
            let profile = self.profile.clone();
            let names = self.names.clone();
            let route = self.route;
            self.background(move || {
                plan.approve(&profile, &names, route, &path)
                    .map(|(job, monitor)| Ready::Approved(job, monitor))
            });
        }
    }
}
