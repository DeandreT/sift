use std::fmt::Write as _;
use std::path::PathBuf;

use sift_backend::{BackendError, Command, NamespaceId, RequestId, ReviewedNamespaceFile};
use sift_core::{config::ProfileEnvironment, write_confirmation::matches_typed_name};
use sift_mgmt::ImportPolicy;
use sift_mgmt::transfer::{
    ImportBlock, ImportDecision, ImportDefinition, ImportReceipt, ImportResult, ImportReview,
};

use super::{SiftApp, ToastKind};
use crate::state::Connection;

pub(super) struct ImportDialog {
    target: NamespaceId,
    generation: RequestId,
    profile: String,
    namespace: String,
    environment: Option<ProfileEnvironment>,
    file: PathBuf,
    policy: ImportPolicy,
    typed: String,
    selected: Option<usize>,
    phase: Phase,
}

enum Phase {
    Reviewing(RequestId),
    Ready(Box<ReviewedNamespaceFile>),
    Applying(RequestId),
    Applied(ImportReceipt),
    Error(String),
}

enum Action {
    Close,
    PickFile,
    Review(NamespaceId, ImportPolicy),
    Apply,
}

impl SiftApp {
    pub(super) fn open_namespace_import(&mut self, ns: NamespaceId, overwrite: bool) {
        if !self.connection(ns).is_some_and(Connection::can_manage) {
            self.explain_namespace_transfer_scope();
            return;
        }
        if self.namespace_import.is_none()
            && let Some(file) = self.pick_namespace_import_file()
        {
            let mode = if overwrite {
                ImportPolicy::Overwrite
            } else {
                ImportPolicy::Skip
            };
            self.begin_namespace_review(ns, file, mode);
        }
    }

    pub(super) fn explain_namespace_transfer_scope(&mut self) {
        self.toast(
            ToastKind::Info,
            "Namespace import and export require namespace management access.",
        );
        if self.connect_dialog.is_none() {
            self.run_action(crate::state::AppAction::OpenConnectDialog);
        }
    }

    fn begin_namespace_review(&mut self, ns: NamespaceId, file: PathBuf, policy: ImportPolicy) {
        let Some(connection) = self
            .connection(ns)
            .filter(|connection| connection.can_manage())
        else {
            self.toast(ToastKind::Info, "Choose a connected management profile.");
            return;
        };
        let Some(info) = &connection.info else { return };
        let req = self.backend.next_request();
        let dialog = ImportDialog {
            target: ns,
            generation: connection.generation,
            profile: connection.name.clone(),
            namespace: info.name.clone(),
            environment: connection.environment,
            file: file.clone(),
            policy,
            typed: String::new(),
            selected: None,
            phase: Phase::Reviewing(req),
        };
        self.backend.send(Command::ReviewNamespaceImport {
            req,
            ns,
            generation: dialog.generation,
            path: file,
            policy,
        });
        self.namespace_import = Some(dialog);
    }

    pub(super) fn namespace_import_reviewed(
        &mut self,
        req: RequestId,
        result: Result<Box<ReviewedNamespaceFile>, BackendError>,
    ) {
        if let Some(dialog) = &mut self.namespace_import
            && matches!(dialog.phase, Phase::Reviewing(pending) if pending == req)
        {
            dialog.phase = match result {
                Ok(review) => Phase::Ready(review),
                Err(error) => Phase::Error(error.message),
            };
        }
    }

    pub(super) fn namespace_import_applied(
        &mut self,
        req: RequestId,
        result: Result<ImportReceipt, BackendError>,
    ) {
        if let Some(dialog) = &mut self.namespace_import
            && matches!(dialog.phase, Phase::Applying(pending) if pending == req)
        {
            let target = dialog.target;
            let generation = dialog.generation;
            self.pending_overwrite_imports.remove(&target);
            dialog.phase = match result {
                Ok(receipt) => Phase::Applied(receipt),
                Err(error) => Phase::Error(error.message),
            };
            if self
                .connection(target)
                .is_some_and(|connection| connection.generation == generation)
            {
                if let Some(tree) = self.tree_mut(target) {
                    tree.clear();
                }
                self.refresh_open_entities(target);
            }
        }
    }

    pub(super) fn show_namespace_import(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.namespace_import.take() else {
            return;
        };
        let current = self.connection(dialog.target).is_some_and(|connection| {
            connection.can_manage() && connection.generation == dialog.generation
        });
        if !current && matches!(dialog.phase, Phase::Reviewing(_) | Phase::Ready(_)) {
            dialog.typed.clear();
            dialog.phase =
                Phase::Error("The destination connection changed. Start a fresh review.".into());
        }
        let busy = self.production_write_pending(dialog.target, None);
        let action = dialog.show(ctx, &self.connections, busy);
        match action {
            Some(Action::Close) => {}
            Some(Action::Review(ns, policy)) => {
                self.begin_namespace_review(ns, dialog.file, policy);
            }
            Some(Action::PickFile) => {
                if let Some(file) = self.pick_namespace_import_file() {
                    self.begin_namespace_review(dialog.target, file, dialog.policy);
                } else {
                    self.namespace_import = Some(dialog);
                }
            }
            Some(Action::Apply) if current => {
                let req = self.backend.next_request();
                if let Phase::Ready(review) =
                    std::mem::replace(&mut dialog.phase, Phase::Applying(req))
                {
                    if self
                        .backend
                        .try_send(Command::ApplyReviewedNamespaceImport { req, review })
                    {
                        if dialog.environment == Some(ProfileEnvironment::Prod) {
                            self.pending_overwrite_imports.insert(dialog.target, req);
                        }
                    } else {
                        dialog.phase =
                            Phase::Error("The backend stopped before applying the import.".into());
                    }
                }
                self.namespace_import = Some(dialog);
            }
            _ => self.namespace_import = Some(dialog),
        }
    }
}

impl ImportDialog {
    fn show(
        &mut self,
        ctx: &egui::Context,
        connections: &[Connection],
        busy: bool,
    ) -> Option<Action> {
        let modal = egui::Modal::new(egui::Id::new("namespace-import-review")).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.heading("Import entities");
            crate::ui::environment_badge::badge(ui, self.environment);
            let file_name = self.file.file_name().unwrap_or_default().to_string_lossy();
            ui.label(format!("File: {file_name}"))
                .on_hover_text(self.file.to_string_lossy());
            ui.label(format!(
                "Destination: {} · {}",
                self.profile, self.namespace
            ));
            ui.weak("Namespace scope · Definitions only. No messages are moved.");
            if matches!(self.phase, Phase::Applying(_)) {
                ui.spinner();
                ui.label("Applying the reviewed changes…");
                return None;
            }
            if let Some(action) = self.controls(ui, connections) {
                return Some(action);
            }
            match &self.phase {
                Phase::Reviewing(_) => {
                    ui.spinner();
                    ui.label("Reading the destination…");
                }
                Phase::Ready(review) => {
                    show_plan(ui, review.review(), &mut self.selected);
                    if !review.review().can_apply() {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            "Resolve blocked rows or choose a different mode before applying.",
                        );
                    }
                    let production = self.environment == Some(ProfileEnvironment::Prod);
                    if production {
                        let label = ui.label("Confirm profile name");
                        ui.text_edit_singleline(&mut self.typed)
                            .labelled_by(label.id);
                    }
                    let count = review
                        .review()
                        .rows()
                        .iter()
                        .filter(|row| {
                            matches!(
                                row.decision,
                                ImportDecision::Create | ImportDecision::Update
                            )
                        })
                        .count();
                    let allowed = !busy
                        && review.review().can_apply()
                        && count != 0
                        && (!production || matches_typed_name(&self.profile, &self.typed));
                    if ui
                        .add_enabled(allowed, egui::Button::new(format!("Apply {count} changes")))
                        .clicked()
                    {
                        return Some(Action::Apply);
                    }
                }
                Phase::Applied(receipt) => {
                    show_results(ui, receipt);
                    if ui.button("Start fresh review…").clicked() {
                        return Some(Action::Review(self.target, self.policy));
                    }
                }
                Phase::Error(error) => {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                    if ui.button("Start fresh review…").clicked() {
                        return Some(Action::Review(self.target, self.policy));
                    }
                }
                Phase::Applying(_) => {}
            }
            ui.button(if matches!(self.phase, Phase::Applied(_)) {
                "Close"
            } else {
                "Cancel"
            })
            .clicked()
            .then_some(Action::Close)
        });
        let close = !matches!(self.phase, Phase::Applying(_)) && modal.should_close();
        modal.inner.or(close.then_some(Action::Close))
    }

    fn controls(&self, ui: &mut egui::Ui, connections: &[Connection]) -> Option<Action> {
        ui.horizontal_wrapped(|ui| {
            if ui.button("Choose file…").clicked() {
                return Some(Action::PickFile);
            }
            let mut target = self.target;
            egui::ComboBox::from_label("Switch profile")
                .selected_text(&self.profile)
                .show_ui(ui, |ui| {
                    for connection in connections
                        .iter()
                        .filter(|connection| connection.can_manage())
                    {
                        ui.selectable_value(&mut target, connection.profile_id, &connection.name);
                    }
                });
            let mut policy = self.policy;
            ui.selectable_value(&mut policy, ImportPolicy::Skip, "Create missing only");
            ui.selectable_value(&mut policy, ImportPolicy::Overwrite, "Create and overwrite");
            (target != self.target || policy != self.policy)
                .then_some(Action::Review(target, policy))
        })
        .inner
    }
}

fn address(definition: &ImportDefinition) -> String {
    match definition {
        ImportDefinition::Queue(queue) => format!("Queue · {}", queue.name),
        ImportDefinition::Topic(topic) => format!("Topic · {}", topic.name),
        ImportDefinition::Subscription(sub) => {
            format!("Subscription · {} / {}", sub.topic, sub.name)
        }
        ImportDefinition::Rule(rule) => format!(
            "Rule · {} / {} / {}",
            rule.topic, rule.subscription, rule.name
        ),
    }
}

fn show_plan(ui: &mut egui::Ui, review: &ImportReview, selected: &mut Option<usize>) {
    ui.weak("Destination read. Nothing has been written.");
    let rows = review.rows();
    let row_height = ui.spacing().interact_size.y;
    egui::ScrollArea::vertical().max_height(165.0).show_rows(
        ui,
        row_height,
        rows.len(),
        |ui, range| {
            for index in range {
                let row = &rows[index];
                let caption = match row.decision {
                    ImportDecision::Create => "Create",
                    ImportDecision::Update => "Update",
                    ImportDecision::Unchanged => "Unchanged",
                    ImportDecision::Skip => "Skip existing",
                    ImportDecision::BrokerDefault => "Skipped · broker creates this default",
                    ImportDecision::Blocked(ImportBlock::RuleReplacementUnavailable) => {
                        "Blocked · changed rule"
                    }
                    ImportDecision::Blocked(ImportBlock::InitialRuleUnavailable) => {
                        "Blocked · subscription would generate a match-all $Default"
                    }
                    ImportDecision::Blocked(ImportBlock::ForwardingTargetMissing) => {
                        "Blocked · create the forwarding destination first"
                    }
                    ImportDecision::Blocked(ImportBlock::LookupDenied) => "Blocked · access denied",
                    ImportDecision::Blocked(ImportBlock::LookupUnverified) => {
                        "Blocked · lookup not verified"
                    }
                    ImportDecision::Blocked(ImportBlock::SubscriptionDisappeared) => {
                        "Blocked · subscription disappeared"
                    }
                    ImportDecision::Blocked(ImportBlock::MissingRevision) => {
                        "Blocked · strong revision unavailable"
                    }
                };
                ui.selectable_value(
                    selected,
                    Some(index),
                    format!("{} — {caption}", address(&row.desired)),
                );
            }
        },
    );
    if let Some(row) = selected.as_ref().and_then(|index| rows.get(*index)) {
        show_settings_diff(ui, &row.desired, row.existing.as_ref());
    }
}

fn show_settings_diff(
    ui: &mut egui::Ui,
    desired: &ImportDefinition,
    old: Option<&ImportDefinition>,
) {
    let Ok(proposed) = serde_json::to_value(desired) else {
        return;
    };
    let previous = old.and_then(|definition| serde_json::to_value(definition).ok());
    let Some(properties) = proposed["properties"].as_object() else {
        return;
    };
    egui::ScrollArea::vertical()
        .max_height(100.0)
        .id_salt("import-property-diffs")
        .show(ui, |ui| {
            for (name, value) in properties {
                let before = previous
                    .as_ref()
                    .and_then(|data| data["properties"].get(name));
                if before != Some(value) {
                    let proposed = value.to_string();
                    let previous = before.map(ToString::to_string);
                    let value = sift_core::body::bounded_text(&proposed, 96);
                    let old = sift_core::body::bounded_text(previous.as_deref().unwrap_or("—"), 96);
                    ui.label(format!("{name}: {old} to {value}"));
                }
            }
        });
}

fn show_results(ui: &mut egui::Ui, receipt: &ImportReceipt) {
    let caption = |result| match result {
        ImportResult::Created => "Created",
        ImportResult::Updated => "Updated",
        ImportResult::Unchanged => "Unchanged",
        ImportResult::Skipped => "Skipped",
        ImportResult::Denied => "Denied · not applied",
        ImportResult::Conflict => "Conflict · not applied",
        ImportResult::Rejected => "Rejected · not applied",
        ImportResult::Unconfirmed => "Unconfirmed · refresh before retrying",
        ImportResult::NotAttempted => "Not attempted",
    };
    let mut applied = false;
    let mut incomplete = false;
    for row in &receipt.rows {
        applied |= matches!(row.result, ImportResult::Created | ImportResult::Updated);
        incomplete |= !matches!(
            row.result,
            ImportResult::Created
                | ImportResult::Updated
                | ImportResult::Skipped
                | ImportResult::Unchanged
        );
    }
    ui.strong(match (applied, incomplete) {
        (true, true) => "Partially applied",
        (true, false) => "Applied",
        (false, true) => "Import did not complete",
        (false, false) => "No changes",
    });
    let row_height = ui.spacing().interact_size.y;
    egui::ScrollArea::vertical().max_height(165.0).show_rows(
        ui,
        row_height,
        receipt.rows.len(),
        |ui, range| {
            for index in range {
                let row = &receipt.rows[index];
                ui.label(format!(
                    "{} — {}",
                    address(&row.definition),
                    caption(row.result)
                ));
            }
        },
    );
    if ui.button("Copy results").clicked() {
        let mut text = String::new();
        for row in &receipt.rows {
            let _ = writeln!(
                text,
                "{} — {}",
                address(&row.definition),
                caption(row.result)
            );
            if text.len() > 64 * 1024 {
                text.push_str("… additional rows omitted from the copy.\n");
                break;
            }
        }
        ui.ctx().copy_text(text);
    }
}
