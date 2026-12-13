//! Modal dialogs for mutation confirmation and entity creation.

use sift_backend::{
    Disposition, EntityDescription, EntityPath, HeldDelivery, LockAction, MessageSource,
    NamespaceId, SessionStateChange, SessionStateTarget,
};
use sift_core::config::ProfileEnvironment;
use sift_core::write_confirmation::{is_production, matches_typed_name};
use sift_mgmt::{
    CorrelationPropertyType, EntityStatus, QueueProperties, RuleFilter, RuleProperties,
    SubscriptionProperties, TopicProperties,
};

use super::{
    edit_dialog::{optional_sql, rule_filter, validate_rule_filter},
    rule_preview::RulePreview,
};
use crate::state::{CreateKind, ReplayPreview, ScopedEntity};
use crate::ui::checked_rows::HiddenLockReview;
use crate::ui::environment_badge;

// ---- destructive-action confirmation ----------------------------------------

/// What a confirmed dialog will do. Carries the payload the app needs.
#[derive(Debug)]
pub enum PendingConfirm {
    Delete(ScopedEntity),
    Purge {
        ns: NamespaceId,
        source: MessageSource,
    },
    ReceiveAndDelete {
        ns: NamespaceId,
        source: MessageSource,
        count: u32,
    },
    SettleLocks {
        ns: NamespaceId,
        source: MessageSource,
        selected: Vec<HeldDelivery>,
        disposition: Disposition,
        review: Option<HiddenLockReview>,
    },
    ResubmitAll {
        ns: NamespaceId,
        source: MessageSource,
        target: EntityPath,
    },
    ReplaySelected {
        ns: NamespaceId,
        source: MessageSource,
        destination: EntityPath,
        preview: ReplayPreview,
    },
    SendImportedBatch {
        ns: NamespaceId,
        target: EntityPath,
        count: usize,
    },
    OverwriteImport(NamespaceId),
    SessionState {
        target: SessionStateTarget,
        change: SessionStateChange,
    },
    ChangeStatus {
        ns: NamespaceId,
        description: Box<EntityDescription>,
        status: EntityStatus,
        from_editor: bool,
    },
}

impl PendingConfirm {
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn namespace(&self) -> NamespaceId {
        match self {
            Self::Delete(scoped) => scoped.ns,
            Self::SessionState { target, .. } => target.ns,
            Self::Purge { ns, .. }
            | Self::ReceiveAndDelete { ns, .. }
            | Self::SettleLocks { ns, .. }
            | Self::ResubmitAll { ns, .. }
            | Self::ReplaySelected { ns, .. }
            | Self::SendImportedBatch { ns, .. }
            | Self::OverwriteImport(ns)
            | Self::ChangeStatus { ns, .. } => *ns,
        }
    }

    pub fn confirmation_policy(
        &self,
        environment: Option<ProfileEnvironment>,
        confirm_delete_typed_name: bool,
    ) -> Option<bool> {
        match self {
            Self::Delete(_) | Self::Purge { .. } => Some(confirm_delete_typed_name),
            Self::ReplaySelected { .. } | Self::SendImportedBatch { .. } => {
                Some(is_production(environment))
            }
            Self::SettleLocks {
                selected,
                disposition,
                review,
                ..
            } => {
                if is_production(environment) {
                    Some(true)
                } else if review.is_some()
                    || selected.len() > 1
                    || matches!(disposition, Disposition::DeadLetter { .. })
                {
                    Some(false)
                } else {
                    None
                }
            }
            Self::ReceiveAndDelete { .. }
            | Self::ResubmitAll { .. }
            | Self::OverwriteImport(_)
            | Self::SessionState { .. }
            | Self::ChangeStatus { .. } => is_production(environment).then_some(true),
        }
    }
}

#[derive(Debug)]
pub struct ConfirmDialog {
    pub action: PendingConfirm,
    environment: Option<ProfileEnvironment>,
    namespace: String,
    /// The entity or profile name that must be typed back to arm the button.
    name: String,
    typed: String,
    require_typed_name: bool,
}

impl ConfirmDialog {
    #[must_use]
    pub fn new(
        action: PendingConfirm,
        environment: Option<ProfileEnvironment>,
        profile_name: &str,
        namespace: String,
        require_typed_name: bool,
    ) -> Self {
        let name = match &action {
            PendingConfirm::Delete(scoped) => scoped.path.name().to_owned(),
            PendingConfirm::Purge { source, .. }
            | PendingConfirm::ReceiveAndDelete { source, .. }
            | PendingConfirm::SettleLocks { source, .. }
            | PendingConfirm::ResubmitAll { source, .. }
            | PendingConfirm::ReplaySelected { source, .. } => source.entity.name().to_owned(),
            PendingConfirm::OverwriteImport(_) if profile_name.trim().is_empty() => {
                namespace.clone()
            }
            PendingConfirm::OverwriteImport(_) => profile_name.trim().to_owned(),
            PendingConfirm::SessionState { target, .. } => target.session_id.clone(),
            PendingConfirm::ChangeStatus { description, .. } => {
                description.path().name().to_owned()
            }
            PendingConfirm::SendImportedBatch { target, .. } => target.name().to_owned(),
        };
        Self {
            action,
            environment,
            namespace,
            name,
            typed: String::new(),
            require_typed_name,
        }
    }

    fn heading(&self) -> String {
        match &self.action {
            PendingConfirm::Delete(scoped) => format!("Delete {}", scoped.path.kind()),
            PendingConfirm::Purge { source, .. } if source.is_dead_letter() => {
                "Purge dead-letter queue".to_owned()
            }
            PendingConfirm::Purge { .. } => "Purge messages".to_owned(),
            PendingConfirm::ReceiveAndDelete { .. } => "Receive and delete messages".to_owned(),
            PendingConfirm::SettleLocks { disposition, .. } => {
                format!("{} selected messages", disposition.label())
            }
            PendingConfirm::ResubmitAll { .. } => "Resubmit all dead-letter messages".to_owned(),
            PendingConfirm::ReplaySelected { .. } => {
                "Replay selected dead-letter messages".to_owned()
            }
            PendingConfirm::SendImportedBatch { .. } => "Confirm batch send".to_owned(),
            PendingConfirm::OverwriteImport(_) => "Import and overwrite entities".to_owned(),
            PendingConfirm::SessionState { .. } => "Change session state".into(),
            PendingConfirm::ChangeStatus { .. } => "Change entity status".to_owned(),
        }
    }

    fn body(&self) -> String {
        match &self.action {
            PendingConfirm::Delete(scoped) => {
                format!(
                    "This permanently deletes '{}' and everything in it.",
                    scoped.path
                )
            }
            PendingConfirm::Purge { source, .. } if source.is_dead_letter() => {
                format!("This permanently deletes every message in '{source}'.")
            }
            PendingConfirm::Purge { source, .. } => {
                format!("This permanently deletes every message in '{source}' (main).")
            }
            PendingConfirm::ReceiveAndDelete { source, count, .. } => {
                format!(
                    "Receive up to {count} messages from '{source}' and permanently remove them."
                )
            }
            PendingConfirm::ResubmitAll {
                source,
                target: target @ EntityPath::Topic(_),
                ..
            } => {
                format!(
                    "Republish every dead-letter message from '{source}' to '{target}'. Current subscription rules determine delivery; a message may match no subscriptions. Originals are removed once published."
                )
            }
            PendingConfirm::SettleLocks {
                source,
                selected,
                disposition,
                ..
            } => {
                format!(
                    "{} {} held message(s) on '{source}'.",
                    disposition.label(),
                    selected.len()
                )
            }
            PendingConfirm::ResubmitAll { source, target, .. } => {
                format!(
                    "Replay every message from '{source}' to '{target}' and remove it from the dead-letter queue once sent."
                )
            }
            PendingConfirm::ReplaySelected { .. } => {
                "Each original is completed only after the destination accepts its replay.".into()
            }
            PendingConfirm::SendImportedBatch { target, count, .. } => {
                format!(
                    "Send {count} imported messages to {} '{target}'?",
                    target.kind()
                )
            }
            PendingConfirm::OverwriteImport(_) => {
                "The selected import can overwrite existing entity settings in this namespace."
                    .into()
            }
            PendingConfirm::SessionState { target, change } => match change {
                SessionStateChange::Set(bytes) => format!(
                    "Replace state on session '{}' in '{}' with {} bytes.",
                    target.session_id,
                    target.source,
                    bytes.len()
                ),
                SessionStateChange::Clear => format!(
                    "Clear state on session '{}' in '{}'.",
                    target.session_id, target.source
                ),
            },
            PendingConfirm::ChangeStatus {
                description,
                status,
                ..
            } => {
                format!("Set the status of '{}' to {status}.", description.path())
            }
        }
    }

    fn confirm_label(&self) -> &'static str {
        match &self.action {
            PendingConfirm::Delete(_) => "Delete",
            PendingConfirm::Purge { .. } => "Purge",
            PendingConfirm::ReceiveAndDelete { .. } => "Receive and delete",
            PendingConfirm::SettleLocks { disposition, .. } => disposition.label(),
            PendingConfirm::ResubmitAll { .. } => "Resubmit all",
            PendingConfirm::ReplaySelected { .. } => "Replay",
            PendingConfirm::SendImportedBatch { .. } => "Send batch",
            PendingConfirm::OverwriteImport(_) => "Choose import file…",
            PendingConfirm::SessionState {
                change: SessionStateChange::Set(_),
                ..
            } => "Set session state",
            PendingConfirm::SessionState {
                change: SessionStateChange::Clear,
                ..
            } => "Clear session state",
            PendingConfirm::ChangeStatus { .. } => "Change status",
        }
    }
}

fn dead_letter_fields(ui: &mut egui::Ui, action: &mut PendingConfirm) -> bool {
    let PendingConfirm::SettleLocks {
        source,
        disposition: disposition @ Disposition::DeadLetter { .. },
        ..
    } = action
    else {
        return true;
    };
    if let Disposition::DeadLetter {
        reason,
        description,
    } = disposition
    {
        let label = ui.label("Dead-letter reason");
        ui.add(
            egui::TextEdit::singleline(reason.get_or_insert_with(String::new))
                .hint_text("e.g. Invalid invoice")
                .desired_width(f32::INFINITY)
                .char_limit(4096),
        )
        .labelled_by(label.id);
        let label = ui.label("Dead-letter description");
        ui.add(
            egui::TextEdit::multiline(description.get_or_insert_with(String::new))
                .hint_text("e.g. Missing currency")
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .char_limit(4096),
        )
        .labelled_by(label.id);
    }
    match LockAction::Settle(disposition.clone()).validate(source) {
        Ok(()) => true,
        Err(error) => {
            ui.weak(error.message);
            false
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmAction {
    Confirm,
    Close,
}

pub fn show_confirm(ctx: &egui::Context, dialog: &mut ConfirmDialog) -> Option<ConfirmAction> {
    let mut action = None;

    let modal = egui::Modal::new(egui::Id::new("confirm-destructive")).show(ctx, |ui| {
        ui.set_width(420.0);
        ui.horizontal(|ui| {
            environment_badge::badge(ui, dialog.environment);
            ui.heading(dialog.heading());
        });
        ui.add_space(8.0);
        ui.label(format!("Namespace: {}", dialog.namespace));
        if let PendingConfirm::ReplaySelected {
            source,
            destination,
            preview,
            ..
        } = &dialog.action
        {
            super::replay::show_preview(ui, source, destination, preview);
        }
        ui.label(dialog.body());
        let has_targets = if let PendingConfirm::SettleLocks {
            review: Some(review),
            selected,
            ..
        } = &dialog.action
        {
            review.show(ui);
            !selected.is_empty()
        } else {
            true
        };
        let valid = dead_letter_fields(ui, &mut dialog.action) && has_targets;

        let confirmed = if dialog.require_typed_name {
            ui.add_space(8.0);
            let session = matches!(dialog.action, PendingConfirm::SessionState { .. });
            let name = if session {
                dialog.name.as_str()
            } else {
                dialog.name.trim()
            };
            if name.is_empty() {
                ui.label("This action cannot be confirmed without a target name.");
                false
            } else {
                let prompt = ui.label(format!("Type '{}' to confirm:", dialog.name));
                ui.add(
                    egui::TextEdit::singleline(&mut dialog.typed)
                        .hint_text(&dialog.name)
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(prompt.id);
                if session {
                    dialog.typed == dialog.name
                } else {
                    matches_typed_name(&dialog.name, &dialog.typed)
                }
            }
        } else {
            true
        };

        ui.add_space(12.0);
        ui.horizontal(|ui| {
            let label = match &dialog.action {
                PendingConfirm::SettleLocks {
                    review: Some(_),
                    selected,
                    disposition,
                    ..
                } => {
                    let count = selected.len();
                    let noun = if count == 1 { "delivery" } else { "deliveries" };
                    format!("{} {count} held {noun}", disposition.label())
                }
                _ => dialog.confirm_label().to_owned(),
            };
            let confirm =
                egui::Button::new(egui::RichText::new(label).color(ui.visuals().error_fg_color));
            if ui.add_enabled(confirmed && valid, confirm).clicked() {
                action = Some(ConfirmAction::Confirm);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Cancel").clicked() {
                    action = Some(ConfirmAction::Close);
                }
            });
        });
    });

    if modal.should_close() && action.is_none() {
        action = Some(ConfirmAction::Close);
    }
    action
}

// ---- entity creation ------------------------------------------------------------

/// Form buffer for the create dialog; validated into an [`EntityDescription`]
/// on submit.
#[derive(Debug)]
pub struct CreateDialog {
    /// Namespace the new entity will be created on.
    pub ns: NamespaceId,
    pub kind: CreateKind,
    pub name: String,
    pub requires_session: bool,
    pub requires_duplicate_detection: bool,
    pub enable_partitioning: bool,
    pub dead_lettering_on_message_expiration: bool,
    pub support_ordering: bool,
    pub max_delivery_count: i32,
    pub lock_duration_secs: u32,
    rule_filter: RuleFilter,
    sql_action: Option<String>,
    correlation_property_types: Vec<CorrelationPropertyType>,
    rule_preview: RulePreview,
    pub error: Option<String>,
}

impl CreateDialog {
    #[must_use]
    pub fn new(ns: NamespaceId, kind: CreateKind) -> Self {
        Self {
            ns,
            kind,
            name: String::new(),
            requires_session: false,
            requires_duplicate_detection: false,
            enable_partitioning: false,
            dead_lettering_on_message_expiration: false,
            support_ordering: false,
            max_delivery_count: 10,
            lock_duration_secs: 60,
            rule_filter: RuleFilter::Sql {
                expression: "1=1".into(),
            },
            sql_action: None,
            correlation_property_types: Vec::new(),
            rule_preview: RulePreview::default(),
            error: None,
        }
    }

    fn title(&self) -> String {
        match &self.kind {
            CreateKind::Queue => "Create queue".into(),
            CreateKind::Topic => "Create topic".into(),
            CreateKind::Subscription { topic } => format!("Create subscription on '{topic}'"),
            CreateKind::Rule {
                topic,
                subscription,
            } => format!("Add rule to '{topic}/{subscription}'"),
        }
    }

    /// Validate the buffer into a description; sets `error` on failure.
    pub fn build(&mut self) -> Option<EntityDescription> {
        let name = self.name.trim();
        if name.is_empty() {
            self.error = Some("Enter a name.".into());
            return None;
        }
        if name.len() > 260 || name.starts_with('/') || name.ends_with('/') {
            self.error = Some(
                "Entity names must be at most 260 characters and cannot start or end with '/'."
                    .into(),
            );
            return None;
        }
        let lock_duration = std::time::Duration::from_secs(u64::from(self.lock_duration_secs));

        Some(match &self.kind {
            CreateKind::Queue => EntityDescription::Queue(QueueProperties {
                name: name.into(),
                lock_duration,
                requires_session: self.requires_session,
                requires_duplicate_detection: self.requires_duplicate_detection,
                enable_partitioning: self.enable_partitioning,
                dead_lettering_on_message_expiration: self.dead_lettering_on_message_expiration,
                max_delivery_count: self.max_delivery_count,
                ..QueueProperties::default()
            }),
            CreateKind::Topic => EntityDescription::Topic(TopicProperties {
                name: name.into(),
                requires_duplicate_detection: self.requires_duplicate_detection,
                enable_partitioning: self.enable_partitioning,
                support_ordering: self.support_ordering,
                ..TopicProperties::default()
            }),
            CreateKind::Subscription { topic } => {
                EntityDescription::Subscription(SubscriptionProperties {
                    topic: topic.clone(),
                    name: name.into(),
                    lock_duration,
                    requires_session: self.requires_session,
                    dead_lettering_on_message_expiration: self.dead_lettering_on_message_expiration,
                    max_delivery_count: self.max_delivery_count,
                    ..SubscriptionProperties::default()
                })
            }
            CreateKind::Rule {
                topic,
                subscription,
            } => {
                let mut filter = self.rule_filter.clone();
                if let RuleFilter::Sql { expression } = &mut filter {
                    *expression = expression.trim().to_owned();
                }
                if let Err(error) =
                    validate_rule_filter(&mut filter, &self.correlation_property_types)
                {
                    self.error = Some(error);
                    return None;
                }
                EntityDescription::Rule(RuleProperties {
                    topic: topic.clone(),
                    subscription: subscription.clone(),
                    name: name.into(),
                    filter,
                    action: self
                        .sql_action
                        .as_deref()
                        .map(str::trim)
                        .filter(|a| !a.is_empty())
                        .map(str::to_owned),
                })
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateAction {
    Create,
    Close,
}

pub fn show_create(ctx: &egui::Context, dialog: &mut CreateDialog) -> Option<CreateAction> {
    let mut action = None;

    let modal = egui::Modal::new(egui::Id::new("create-entity")).show(ctx, |ui| {
        let is_rule = matches!(dialog.kind, CreateKind::Rule { .. });
        ui.set_width(if is_rule { 560.0 } else { 420.0 });
        ui.heading(dialog.title());
        ui.add_space(8.0);

        if is_rule {
            egui::ScrollArea::vertical()
                .max_height((ctx.content_rect().height() * 0.65).max(120.0))
                .show(ui, |ui| {
                    create_fields(ui, dialog);
                    dialog.rule_preview.show(
                        ui,
                        dialog.ns,
                        &dialog.rule_filter,
                        &dialog.correlation_property_types,
                        None,
                    );
                });
        } else {
            create_fields(ui, dialog);
        }

        if let Some(error) = &dialog.error {
            ui.add_space(4.0);
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        ui.add_space(12.0);

        ui.horizontal(|ui| {
            if ui.button("Create").clicked() {
                action = Some(CreateAction::Create);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Cancel").clicked() {
                    action = Some(CreateAction::Close);
                }
            });
        });
    });

    if modal.should_close() && action.is_none() {
        action = Some(CreateAction::Close);
    }
    action
}

fn create_fields(ui: &mut egui::Ui, dialog: &mut CreateDialog) {
    egui::Grid::new("create-fields")
        .num_columns(2)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            let name = ui.label("Name");
            ui.add(egui::TextEdit::singleline(&mut dialog.name).desired_width(f32::INFINITY))
                .labelled_by(name.id);
            ui.end_row();

            match dialog.kind {
                CreateKind::Queue => queue_like_fields(ui, dialog, true),
                CreateKind::Topic => {
                    ui.label("Options");
                    ui.vertical(|ui| {
                        ui.checkbox(
                            &mut dialog.requires_duplicate_detection,
                            "Duplicate detection",
                        );
                        ui.checkbox(&mut dialog.enable_partitioning, "Partitioning");
                        ui.checkbox(&mut dialog.support_ordering, "Support ordering");
                    });
                    ui.end_row();
                }
                CreateKind::Subscription { .. } => queue_like_fields(ui, dialog, false),
                CreateKind::Rule { .. } => {
                    if rule_filter(
                        ui,
                        &mut dialog.rule_filter,
                        &mut dialog.correlation_property_types,
                    ) {
                        dialog.rule_preview.clear();
                    }
                    optional_sql(ui, "SQL action", &mut dialog.sql_action);
                }
            }
        });
}

/// Fields shared by queue and subscription forms; `partitioning` only applies
/// to queues.
fn queue_like_fields(ui: &mut egui::Ui, dialog: &mut CreateDialog, partitioning: bool) {
    ui.label("Options");
    ui.vertical(|ui| {
        ui.checkbox(&mut dialog.requires_session, "Requires session");
        ui.checkbox(
            &mut dialog.dead_lettering_on_message_expiration,
            "Dead-letter expired messages",
        );
        if partitioning {
            ui.checkbox(
                &mut dialog.requires_duplicate_detection,
                "Duplicate detection",
            );
            ui.checkbox(&mut dialog.enable_partitioning, "Partitioning");
        }
    });
    ui.end_row();

    ui.label("Max delivery count");
    ui.add(egui::DragValue::new(&mut dialog.max_delivery_count).range(1..=2000));
    ui.end_row();

    ui.label("Lock duration (s)");
    ui.add(egui::DragValue::new(&mut dialog.lock_duration_secs).range(5..=300));
    ui.end_row();
}

#[cfg(test)]
mod confirmation_tests {
    use super::*;

    #[test]
    fn create_uses_the_typed_correlation_draft() {
        let mut dialog = CreateDialog::new(
            NamespaceId::nil(),
            CreateKind::Rule {
                topic: "events".into(),
                subscription: "audit".into(),
            },
        );
        dialog.name = "audit-orders".into();
        dialog.rule_filter = RuleFilter::empty_correlation();
        assert!(dialog.build().is_none());
        let RuleFilter::Correlation {
            subject,
            properties,
            ..
        } = &mut dialog.rule_filter
        else {
            unreachable!();
        };
        *subject = Some("order.created".into());
        properties.push(("attempt".into(), "bad number".into()));
        dialog
            .correlation_property_types
            .push(CorrelationPropertyType::Int);
        assert!(dialog.build().is_none());
        let RuleFilter::Correlation { properties, .. } = &mut dialog.rule_filter else {
            unreachable!();
        };
        properties[0].1 = "7".into();
        let Some(EntityDescription::Rule(RuleProperties { filter, .. })) = dialog.build() else {
            panic!("valid Correlation rule");
        };
        assert_eq!(
            filter.correlation_system_fields().expect("Correlation")[4],
            ("Label", Some("order.created"))
        );
        let RuleFilter::Correlation { property_types, .. } = filter else {
            panic!("typed filter");
        };
        assert_eq!(property_types["attempt"], CorrelationPropertyType::Int);
    }

    #[test]
    fn overwrite_uses_the_namespace_if_the_saved_profile_name_is_blank() {
        let dialog = ConfirmDialog::new(
            PendingConfirm::OverwriteImport(NamespaceId::nil()),
            Some(ProfileEnvironment::Prod),
            "   ",
            "orders-prod".into(),
            true,
        );
        assert_eq!(dialog.name, "orders-prod");
    }

    #[test]
    fn only_production_adds_typed_guards_and_delete_purge_keep_their_setting() {
        let ns = NamespaceId::nil();
        let path = EntityPath::Queue("orders".into());
        let source = MessageSource::dead_letter(path.clone());
        let existing = [
            PendingConfirm::Delete(ScopedEntity::new(ns, path.clone())),
            PendingConfirm::Purge {
                ns,
                source: source.clone(),
            },
        ];
        let replay_selected = PendingConfirm::ReplaySelected {
            ns,
            source: source.clone(),
            destination: path.clone(),
            preview: ReplayPreview {
                selected: Vec::new(),
                reasons: std::collections::BTreeMap::new(),
            },
        };
        let added = [
            PendingConfirm::ReceiveAndDelete {
                ns,
                source: source.clone(),
                count: 1,
            },
            PendingConfirm::ResubmitAll {
                ns,
                source,
                target: path,
            },
            PendingConfirm::OverwriteImport(ns),
            PendingConfirm::ChangeStatus {
                ns,
                description: Box::new(EntityDescription::Queue(QueueProperties::default())),
                status: EntityStatus::Active,
                from_editor: false,
            },
        ];

        for environment in [
            None,
            Some(ProfileEnvironment::Prod),
            Some(ProfileEnvironment::Staging),
            Some(ProfileEnvironment::Dev),
        ] {
            for typed_setting in [false, true] {
                for action in &existing {
                    assert_eq!(
                        action.confirmation_policy(environment, typed_setting),
                        Some(typed_setting)
                    );
                }
                assert_eq!(
                    replay_selected.confirmation_policy(environment, typed_setting),
                    Some(environment == Some(ProfileEnvironment::Prod)),
                );
                for action in &added {
                    assert_eq!(
                        action.confirmation_policy(environment, typed_setting),
                        (environment == Some(ProfileEnvironment::Prod)).then_some(true),
                    );
                }
            }
        }
    }
}
