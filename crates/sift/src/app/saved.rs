//! Opening a local definition never refreshes the dashboard or dispatches a command.
use std::path::Path;

use sift_backend::investigation::Target;
use sift_backend::investigation::saved::{Criteria, Definition, Pin, Settings};
use sift_backend::{EntityPath, NamespaceId, RouteConnection};
use sift_core::config::AppConfig;

use super::{SiftApp, search};
use crate::ui::dashboard;

pub(super) struct Review {
    plan: Result<Definition, &'static str>,
    bindings: Vec<Result<RouteConnection, &'static str>>,
    note: Option<&'static str>,
}

fn resolve(
    app: &SiftApp,
    config: &AppConfig,
    current: &[(NamespaceId, EntityPath)],
    pin: &Pin,
) -> Result<RouteConnection, &'static str> {
    pin.check(config)?;
    pin.check(&app.config)?;
    let target = &pin.target;
    let ns = target.profile;
    let conn = app
        .connection(ns)
        .filter(|c| c.is_connected())
        .ok_or("Disconnected. Connect separately, then refresh.")?;
    if conn.name != pin.profile_name {
        return Err("Connected profile name changed");
    }
    if conn.environment != pin.environment {
        return Err("Connected environment changed");
    }
    if conn
        .info
        .as_ref()
        .and_then(|info| info.namespace_host.as_ref())
        != Some(&target.host)
    {
        return Err("Connected namespace host changed");
    }
    if conn.scope.is_some() != pin.scoped || !conn.allows_entity(&target.source.entity) {
        return Err("Connected scope changed or narrowed");
    }
    if !pin.scoped
        && !current
            .iter()
            .any(|(id, path)| *id == ns && path == &target.source.entity)
    {
        return Err("Entity missing, stale or not loaded. Refresh Dashboard separately.");
    }
    Ok(RouteConnection {
        ns,
        generation: conn.generation,
    })
}

fn bindings(app: &SiftApp, plan: &Definition) -> Vec<Result<RouteConnection, &'static str>> {
    let config = app
        .read_latest_config()
        .map_err(|_| "Cannot read current profiles");
    let current = dashboard::current_investigation_sources(&app.connections, &app.dashboard);
    plan.sources
        .iter()
        .map(|pin| match &config {
            Ok(config) => resolve(app, config, &current, pin),
            Err(message) => Err(*message),
        })
        .collect()
}

fn verify(
    app: &SiftApp,
    plan: &Definition,
    routes: &[RouteConnection],
) -> Result<(), &'static str> {
    plan.validate()?;
    let current = bindings(app, plan)
        .into_iter()
        .collect::<Result<Vec<_>, _>>()?;
    if current != routes {
        return Err("Connection changed. Reopen and review this investigation.");
    }
    Ok(())
}

impl SiftApp {
    pub(super) fn open_saved(&mut self) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("Investigation", &["json"])
            .pick_file()
        {
            self.review_saved(&path);
        }
    }

    pub(super) fn review_saved(&mut self, path: &Path) {
        let plan = Definition::load(path);
        let bindings = plan
            .as_ref()
            .map(|plan| bindings(self, plan))
            .unwrap_or_default();
        self.saved = Some(Review {
            plan,
            bindings,
            note: None,
        });
    }

    pub(super) fn show_saved(&mut self, ctx: &egui::Context) {
        let Some(mut review) = self.saved.take() else {
            return;
        };
        let mut close = false;
        let window = egui::Window::new("Saved investigation")
            .default_width(650.0)
            .collapsible(false)
            .vscroll(true);
        window.show(ctx, |ui| {
            ui.weak("Offline review only. No automatic connection or scan.");
            match &review.plan {
                Err(message) => {
                    ui.label(*message);
                }
                Ok(plan) => {
                    ui.heading(&plan.name);
                    ui.label(plan.criteria.label());
                    if plan.criteria.needs_input() {
                        ui.label("A private value was omitted. Enter it in the next step.");
                    } else {
                        ui.weak("The next step displays saved criteria. Keep this screen private.");
                    }
                    let l = &plan.limits;
                    ui.label(format!(
                        "Per source: {} rows, {} bytes, {} ms · Total: {} rows, {} bytes, {} ms",
                        l.per_source,
                        l.source_bytes,
                        l.source_ms,
                        l.total,
                        l.total_bytes,
                        l.total_ms
                    ));
                    if ui.button("Refresh local bindings").clicked() {
                        review.bindings = bindings(self, plan);
                        review.note = None;
                    }
                    for (pin, state) in plan.sources.iter().zip(&review.bindings) {
                        let env = pin.environment.map_or("Unlabeled", |e| e.label());
                        let section = if pin.target.source.is_dead_letter() {
                            "DLQ"
                        } else {
                            "Main"
                        };
                        ui.label(format!(
                            "{} · {env} · {section} · {}",
                            pin.profile_name,
                            pin.target.label()
                        ));
                        match state {
                            Ok(_) => {
                                ui.weak("Resolved locally");
                            }
                            Err(reason) => {
                                ui.strong(*reason);
                            }
                        }
                    }
                    let available = match plan.criteria {
                        Criteria::Search { .. } => self.search.is_none(),
                        Criteria::DeadLetters { .. } => self.investigation.is_none(),
                    };
                    if !available {
                        ui.label("Close the current investigation of this type first.");
                    }
                    let ready = available && review.bindings.iter().all(Result::is_ok);
                    if ui
                        .add_enabled(ready, egui::Button::new("Review sources and criteria"))
                        .clicked()
                    {
                        let routes: Vec<_> = review.bindings.iter().flatten().copied().collect();
                        match verify(self, plan, &routes) {
                            Err(reason) => review.note = Some(reason),
                            Ok(()) => {
                                match plan.criteria {
                                    Criteria::Search { .. } => {
                                        self.search = Some(search::Dialog::restore(self, plan));
                                    }
                                    Criteria::DeadLetters { .. } => {
                                        self.restore_investigation(plan);
                                    }
                                }
                                close = true;
                            }
                        }
                    }
                }
            }
            if let Some(note) = review.note {
                ui.label(note);
            }
            close |= ui.button("Close saved review").clicked();
        });
        if !close {
            self.saved = Some(review);
        }
    }
}

#[derive(Default)]
pub(super) struct SavePanel {
    pub(super) settings: Settings,
    original: Option<Definition>,
    note: Option<&'static str>,
}

impl SavePanel {
    pub(super) fn restored(plan: &Definition) -> Self {
        Self {
            settings: Settings {
                name: plan.name.clone(),
                selected_only: plan.selected_only,
                include_values: false,
            },
            original: Some(plan.clone()),
            note: None,
        }
    }

    pub(super) fn pinned(&self) -> bool {
        self.original.is_some()
    }

    pub(super) fn needs_property(&self) -> bool {
        self.original.as_ref().is_some_and(|plan| {
            matches!(
                plan.criteria,
                Criteria::DeadLetters {
                    needs_property: true
                }
            )
        })
    }

    pub(super) fn check(
        &self,
        app: &SiftApp,
        targets: &[Target],
        routes: &[RouteConnection],
    ) -> Result<(), &'static str> {
        if let Some(plan) = &self.original {
            if targets.len() != plan.sources.len()
                || targets
                    .iter()
                    .zip(&plan.sources)
                    .any(|(target, pin)| !same(target, &pin.target))
            {
                return Err("Saved sources changed. Reopen and review.");
            }
            verify(app, plan, routes)?;
        }
        Ok(())
    }

    pub(super) fn layout(&mut self, ui: &mut egui::Ui) {
        if let Some(plan) = &self.original {
            ui.strong(format!(
                "{} · saved sources pinned in scan order",
                plan.name
            ));
        }
        ui.checkbox(
            &mut self.settings.selected_only,
            "Show selected sources only",
        );
    }

    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        app: &SiftApp,
        ready: bool,
        build: impl FnOnce(
            &Settings,
            &AppConfig,
        ) -> Result<(Definition, Vec<RouteConnection>), &'static str>,
    ) {
        ui.collapsing("Save investigation…", |ui| {
            ui.label("Keep this file private. It lists profiles, hosts and entity paths.");
            ui.add(egui::TextEdit::singleline(&mut self.settings.name).hint_text("Investigation name").char_limit(100));
            ui.checkbox(&mut self.settings.include_values,"Include private ID, filter and grouping key in plaintext");
            ui.weak("Otherwise re-enter the ID or grouping key after opening. The source filter is omitted.");
            if ui.add_enabled(ready && !self.settings.name.trim().is_empty(),egui::Button::new("Save as new file…")).clicked()
                && let Some(path) = rfd::FileDialog::new().set_file_name("investigation.sift.json").save_file() {
                let result = app.read_latest_config().map_err(|_| "Cannot read current profiles").and_then(|config| {
                    let (plan, routes) = build(&self.settings,&config)?;
                    self.check(app,&plan.targets(),&routes)?;
                    verify(app,&plan,&routes)?;
                    plan.save(&path)
                });
                self.note = Some(result.err().unwrap_or("Saved a new private definition."));
                self.settings.include_values = false;
            }
            if let Some(message) = self.note { ui.label(message); }
        });
    }
}

fn same(a: &Target, b: &Target) -> bool {
    a.profile == b.profile && a.host == b.host && a.source == b.source
}

pub(super) fn position(plan: &Definition, target: &Target) -> usize {
    plan.sources
        .iter()
        .position(|pin| same(target, &pin.target))
        .unwrap_or(usize::MAX)
}
