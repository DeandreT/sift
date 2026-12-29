//! The explicit-route editor and immutable confirmation.

mod bodies;

use std::collections::HashMap;

use sift_backend::{
    EntityPath, MessageSource, NamespaceId, ReplayMode, ReplayPatch, ReplayPlan, ReplayScope,
    ReplayTarget, RouteConnection,
};
use sift_core::body::bounded_text;
use sift_core::config::ProfileEnvironment;
use sift_core::message::SiftMessage;
use sift_core::write_confirmation::{WriteEndpoint, authorize_apply, is_production};
use sift_mgmt::EntityStatus;

use crate::state::{Connection, Loadable, MessagesView, ReplayPreview, replay_lock};
use crate::ui::{
    environment_badge,
    send_dialog::property_editor::{self, PropertyDraft},
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct Endpoint {
    identity: RouteConnection,
    label: String,
    environment: Option<ProfileEnvironment>,
}

impl Endpoint {
    fn from_connection(connection: &Connection) -> Option<Self> {
        if !connection.can_manage() {
            return None;
        }
        let service = connection.info.as_ref()?.name.trim();
        let profile = connection.name.trim();
        let label = if profile.is_empty() || profile == service {
            service.to_owned()
        } else if service.is_empty() {
            profile.to_owned()
        } else {
            format!("{profile} ({service})")
        };
        (!label.is_empty()).then_some(Self {
            identity: RouteConnection {
                ns: connection.profile_id,
                generation: connection.generation,
            },
            label,
            environment: connection.environment,
        })
    }

    fn production(&self) -> bool {
        is_production(self.environment)
    }
}

fn connected_endpoints(connections: &[Connection]) -> Vec<Endpoint> {
    let mut endpoints: Vec<_> = connections
        .iter()
        .filter_map(Endpoint::from_connection)
        .collect();
    let mut counts = HashMap::new();
    for endpoint in &endpoints {
        *counts
            .entry(endpoint.label.to_ascii_lowercase())
            .or_insert(0) += 1;
    }
    for endpoint in &mut endpoints {
        if counts[&endpoint.label.to_ascii_lowercase()] > 1 {
            endpoint.label = format!("{} [{}]", endpoint.label, endpoint.identity.ns);
        }
    }
    endpoints
}

#[derive(Debug)]
struct Review {
    plan: ReplayPlan,
    target: Endpoint,
    source_typed: String,
    target_typed: String,
    changes: Vec<Change>,
    bodies: Vec<serde_json::Value>,
}

impl Review {
    fn confirmed(&self, origin: &Endpoint, source: &MessageSource) -> bool {
        authorize_apply(
            true,
            Some(WriteEndpoint {
                actual_name: source.entity.name(),
                environment: origin.environment,
                typed_name: Some(&self.source_typed),
            }),
            Some(WriteEndpoint {
                actual_name: self.plan.target.entity.name(),
                environment: self.target.environment,
                typed_name: Some(&self.target_typed),
            }),
        )
        .is_ok()
    }
}

#[derive(Debug)]
struct Change {
    message: String,
    field: String,
    before: String,
    after: String,
}

#[derive(Debug)]
pub struct RouteDialog {
    pub source: MessageSource,
    origin: Endpoint,
    preview: Option<ReplayPreview>,
    target_ns: Option<RouteConnection>,
    entity: Option<EntityPath>,
    mode: ReplayMode,
    headers: [Option<String>; 4],
    properties: Vec<PropertyDraft>,
    drafts: bodies::Drafts,
    review: Option<Review>,
    error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteAction {
    Load(NamespaceId),
    Dispatch,
    Close,
}

const HEADERS: [&str; 4] = [
    "Subject",
    "Content type",
    "Correlation ID",
    "Time to live (ms)",
];

impl RouteDialog {
    pub fn new(
        connections: &[Connection],
        ns: NamespaceId,
        source: MessageSource,
        preview: Option<ReplayPreview>,
    ) -> Option<Self> {
        source.replay_destination()?;
        if preview
            .as_ref()
            .is_some_and(|preview| preview.selected.is_empty())
        {
            return None;
        }
        let mode = if preview.is_some() {
            ReplayMode::Copy
        } else {
            ReplayMode::Move
        };
        Some(Self {
            source,
            origin: connected_endpoints(connections)
                .into_iter()
                .find(|endpoint| endpoint.identity.ns == ns)?,
            preview,
            target_ns: None,
            entity: None,
            mode,
            headers: [None, None, None, None],
            properties: Vec::new(),
            drafts: bodies::Drafts::default(),
            review: None,
            error: None,
        })
    }

    pub fn source_namespace(&self) -> NamespaceId {
        self.origin.identity.ns
    }

    pub fn uses_connection(&self, namespace: NamespaceId) -> bool {
        self.origin.identity.ns == namespace
            || self.target_ns.is_some_and(|target| target.ns == namespace)
    }

    fn make_review(
        &self,
        target: Endpoint,
        entity: EntityPath,
        view: Option<&MessagesView>,
    ) -> Result<Review, String> {
        let [subject, content_type, correlation_id, ttl] = self.headers.clone();
        let ttl_ms = ttl
            .map(|text| {
                text.trim()
                    .parse::<u32>()
                    .map_err(|_| "Enter time to live as a positive number of milliseconds.")
            })
            .transpose()?;
        let mut application_properties = Vec::new();
        for property in &self.properties {
            application_properties.push(
                property
                    .build()?
                    .ok_or("Enter a name for each custom property override.")?,
            );
        }
        let mut patch = ReplayPatch {
            subject,
            content_type,
            correlation_id,
            ttl_ms,
            application_properties,
            bodies: Vec::new(),
        };
        patch.validate()?;
        let (scope, bodies) = if let Some(preview) = &self.preview {
            let bodies = self.drafts.review(preview, view, &mut patch)?;
            (ReplayScope::Selected(preview.selected.clone()), bodies)
        } else {
            (ReplayScope::All, Vec::new())
        };
        let changes = patch_preview(&patch, &scope, view);
        Ok(Review {
            plan: ReplayPlan {
                source_connection: self.origin.identity,
                target: ReplayTarget {
                    connection: target.identity,
                    entity,
                },
                scope,
                mode: self.mode,
                patch,
            },
            target,
            source_typed: String::new(),
            target_typed: String::new(),
            changes,
            bodies,
        })
    }

    pub fn dispatch(
        &mut self,
        connections: &[Connection],
        view: Option<&MessagesView>,
    ) -> Result<(ReplayPlan, String, String), String> {
        let review = self
            .review
            .take()
            .ok_or("Review the destination before replaying.")?;
        let endpoints = connected_endpoints(connections);
        let target_is_current = connections
            .iter()
            .find(|connection| connection.profile_id == review.target.identity.ns)
            .is_some_and(|connection| catalog(connection).contains(&review.plan.target.entity));
        if !endpoints.contains(&self.origin)
            || !endpoints.contains(&review.target)
            || !target_is_current
        {
            return Err("A connection or destination changed. Select it and review again.".into());
        }
        if !review.bodies.is_empty() {
            let preview = self.preview.as_ref().ok_or("No selected messages.")?;
            let mut patch = review.plan.patch.clone();
            patch.bodies.clear();
            if self.drafts.review(preview, view, &mut patch)? != review.bodies
                || patch != review.plan.patch
            {
                return Err("The reviewed messages changed. Review again.".into());
            }
        }
        if !review.confirmed(&self.origin, &self.source) {
            return Err("Confirm each Production endpoint by typing its entity name.".into());
        }
        Ok((review.plan, self.origin.label.clone(), review.target.label))
    }

    pub fn show(
        &mut self,
        ctx: &egui::Context,
        connections: &[Connection],
        view: Option<&MessagesView>,
    ) -> Option<RouteAction> {
        let mut action = None;
        let modal = egui::Modal::new(egui::Id::new("routed-replay")).show(ctx, |ui| {
            ui.set_width(600.0);
            ui.heading(if self.review.is_some() {
                "Review replay route"
            } else {
                "Replay to a queue or topic"
            });
            ui.horizontal_wrapped(|ui| {
                environment_badge::badge(ui, self.origin.environment);
                ui.label(format!("Source: {} / {}", self.origin.label, self.source));
            });
            if let Some(preview) = &self.preview {
                ui.strong(format!("Selected messages: {}", preview.selected.len()));
            } else {
                ui.strong("All available dead-letter messages (Move)");
                ui.weak("Messages already held by another receiver are not included.");
            }
            ui.separator();
            if let Some(review) = &mut self.review {
                match show_review(ui, &self.origin, &self.source, review) {
                    ReviewAction::Back => self.review = None,
                    ReviewAction::Dispatch => action = Some(RouteAction::Dispatch),
                    ReviewAction::None => {}
                }
            } else if let Some(ns) = self.edit(ui, connections, view) {
                action = Some(RouteAction::Load(ns));
            }
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            ui.separator();
            if ui.button("Cancel").clicked() {
                action = Some(RouteAction::Close);
            }
        });
        if modal.should_close() && action.is_none() {
            action = Some(RouteAction::Close);
        }
        action
    }

    fn edit(
        &mut self,
        ui: &mut egui::Ui,
        connections: &[Connection],
        view: Option<&MessagesView>,
    ) -> Option<NamespaceId> {
        let mut load = None;
        let endpoints = connected_endpoints(connections);
        let chosen = endpoints
            .iter()
            .find(|endpoint| Some(endpoint.identity) == self.target_ns);
        let mut new_target = self.target_ns;
        egui::ComboBox::from_label("Destination namespace")
            .selected_text(chosen.map_or("Choose connected namespace", |endpoint| &endpoint.label))
            .show_ui(ui, |ui| {
                for endpoint in &endpoints {
                    ui.selectable_value(&mut new_target, Some(endpoint.identity), &endpoint.label);
                }
            });
        if new_target != self.target_ns {
            self.target_ns = new_target;
            self.entity = None;
            self.error = None;
            load = new_target.map(|target| target.ns);
        }
        let connection = connections.iter().find(|connection| {
            Endpoint::from_connection(connection)
                .is_some_and(|endpoint| Some(endpoint.identity) == self.target_ns)
        });
        let entities = connection.map_or_else(Vec::new, catalog);
        egui::ComboBox::from_label("Destination entity")
            .selected_text(
                self.entity
                    .as_ref()
                    .map_or_else(|| "Choose a queue or topic".into(), entity_label),
            )
            .show_ui(ui, |ui| {
                for entity in &entities {
                    ui.selectable_value(
                        &mut self.entity,
                        Some(entity.clone()),
                        entity_label(entity),
                    );
                }
            });
        if let Some(connection) = connection
            && entities.is_empty()
            && ui.button("Reload destination entities").clicked()
        {
            load = Some(connection.profile_id);
        }
        if self.preview.is_some() {
            ui.horizontal(|ui| {
                ui.radio_value(&mut self.mode, ReplayMode::Copy, "Copy");
                ui.radio_value(&mut self.mode, ReplayMode::Move, "Move");
            });
        }
        ui.weak(mode_help(self.mode));
        if let (Some(preview), Some(view)) = (&self.preview, view) {
            self.drafts.edit(ui, preview, view);
        }
        self.show_overrides(ui);
        let target = endpoints
            .iter()
            .find(|endpoint| Some(endpoint.identity) == self.target_ns)
            .cloned()
            .zip(self.entity.clone())
            .filter(|(_, entity)| entities.contains(entity));
        if ui
            .add_enabled(target.is_some(), egui::Button::new("Review replay"))
            .clicked()
            && let Some((endpoint, entity)) = target
        {
            match self.make_review(endpoint, entity, view) {
                Ok(review) => {
                    self.error = None;
                    self.review = Some(review);
                }
                Err(error) => self.error = Some(error),
            }
        }
        load
    }

    fn show_overrides(&mut self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new("Optional overrides").show(ui, |ui| {
            ui.weak("Apply these replacements to every outgoing message. Unchecked headers and unlisted properties are kept.");
            for (header, value) in HEADERS.into_iter().zip(&mut self.headers) {
                let mut enabled = value.is_some();
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut enabled, header).changed() {
                        *value = enabled.then(String::new);
                    }
                    if let Some(value) = value {
                        ui.add(egui::TextEdit::singleline(value).hint_text(header));
                    }
                });
            }
            property_editor::show(ui, &mut self.properties);
        });
    }
}

fn catalog(connection: &Connection) -> Vec<EntityPath> {
    let send_enabled =
        |status| !matches!(status, EntityStatus::Disabled | EntityStatus::SendDisabled);
    let mut entities = Vec::new();
    if let Loadable::Loaded(queues) = &connection.tree.queues {
        entities.extend(
            queues
                .iter()
                .filter(|queue| send_enabled(queue.properties.status))
                .map(|queue| EntityPath::Queue(queue.properties.name.clone())),
        );
    }
    if let Loadable::Loaded(topics) = &connection.tree.topics {
        entities.extend(
            topics
                .iter()
                .filter(|topic| send_enabled(topic.properties.status))
                .map(|topic| EntityPath::Topic(topic.properties.name.clone())),
        );
    }
    entities.retain(ReplayTarget::valid_entity);
    entities.sort_by(|left, right| left.name().cmp(right.name()));
    entities
}

fn entity_label(entity: &EntityPath) -> String {
    format!("{entity} ({})", entity.kind())
}

fn mode_help(mode: ReplayMode) -> &'static str {
    match mode {
        ReplayMode::Copy => {
            "Copy publishes a new message and leaves the original unsettled and unchanged."
        }
        ReplayMode::Move => {
            "Move requests completion of each original only after the destination accepts the replay."
        }
    }
}

enum ReviewAction {
    Back,
    Dispatch,
    None,
}

fn show_review(
    ui: &mut egui::Ui,
    origin: &Endpoint,
    source: &MessageSource,
    review: &mut Review,
) -> ReviewAction {
    ui.horizontal_wrapped(|ui| {
        environment_badge::badge(ui, review.target.environment);
        ui.label(format!(
            "Destination: {} / {}",
            review.target.label,
            entity_label(&review.plan.target.entity)
        ));
    });
    ui.label(mode_help(review.plan.mode));
    if matches!(review.plan.target.entity, EntityPath::Topic(_)) {
        ui.colored_label(ui.visuals().warn_fg_color, "Topic fan-out: matching subscriptions may receive a copy. If none match, the topic can accept the replay without delivering a copy. A replay cannot target one subscription.");
    }
    ui.weak("Fresh IDs can bypass duplicate detection. Dead-letter metadata is removed; unedited bytes and unlisted user properties are kept.");
    ui.strong("Before / after overrides");
    if review.changes.is_empty() && review.bodies.is_empty() {
        ui.label("No overrides.");
    } else {
        egui::ScrollArea::vertical()
            .id_salt("patch-preview")
            .max_height(195.0)
            .show(ui, |ui| {
                for change in &review.changes {
                    ui.label(format!("{} · {}", change.message, change.field));
                    ui.weak(format!("Before: {}", change.before));
                    ui.label(format!("After: {}", change.after));
                }
                bodies::show(ui, &review.bodies);
            });
    }
    for (endpoint, role, name, typed) in [
        (
            origin,
            "source",
            source.entity.name(),
            &mut review.source_typed,
        ),
        (
            &review.target,
            "destination",
            review.plan.target.entity.name(),
            &mut review.target_typed,
        ),
    ] {
        if endpoint.production() {
            let prompt = ui.label(format!("Type '{name}' to confirm the Production {role}:"));
            ui.add(egui::TextEdit::singleline(typed).hint_text(name))
                .labelled_by(prompt.id);
        }
    }
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                review.confirmed(origin, source),
                egui::Button::new(match review.plan.mode {
                    ReplayMode::Copy => "Copy messages",
                    ReplayMode::Move => "Move messages",
                }),
            )
            .clicked()
        {
            return ReviewAction::Dispatch;
        }
        if ui.button("Back").clicked() {
            return ReviewAction::Back;
        }
        ReviewAction::None
    })
    .inner
}

fn patch_preview(
    patch: &ReplayPatch,
    scope: &ReplayScope,
    view: Option<&MessagesView>,
) -> Vec<Change> {
    let now = time::OffsetDateTime::now_utc();
    let mut changes = Vec::new();
    let edits =
        |changes: &mut Vec<Change>, message: String, row: Option<&SiftMessage>, unknown: &str| {
            let mut push = |field: &str, before: Option<String>, after: String| {
                changes.push(Change {
                    message: message.clone(),
                    field: field.to_owned(),
                    before: before.unwrap_or_else(|| {
                        if row.is_some() {
                            "(unset)".into()
                        } else {
                            unknown.into()
                        }
                    }),
                    after,
                });
            };
            for (field, before, after) in [
                (
                    HEADERS[0],
                    row.and_then(|row| row.subject.as_ref()),
                    patch.subject.as_ref(),
                ),
                (
                    HEADERS[1],
                    row.and_then(|row| row.content_type.as_ref()),
                    patch.content_type.as_ref(),
                ),
            ] {
                if let Some(after) = after {
                    push(field, before.map(|text| quoted(text)), quoted(after));
                }
            }
            if let Some(after) = &patch.correlation_id {
                let before = row.and_then(sift_backend::correction::correlation_id);
                push(
                    HEADERS[2],
                    before.as_ref().map(property_label),
                    format!("String: {}", quoted(after)),
                );
            }
            if let Some(ms) = patch.ttl_ms {
                push(
                    HEADERS[3],
                    row.and_then(|row| row.time_to_live)
                        .map(|ttl| ttl.as_millis().to_string()),
                    ms.to_string(),
                );
            }
            for (key, value) in &patch.application_properties {
                let before = row
                    .and_then(|row| {
                        row.application_properties
                            .iter()
                            .find(|(name, _)| name == key)
                    })
                    .map(|(_, value)| property_label(value));
                push(
                    &format!("Custom property {}", quoted(key)),
                    before,
                    property_label(value),
                );
            }
        };
    match scope {
        ReplayScope::Selected(selected) => {
            for entry in selected {
                let row = view.and_then(|view| {
                    view.rows.iter().find(|row| {
                        row.sequence_number == entry.sequence_number
                            && replay_lock(row, now) == Some(&entry.lock_token)
                    })
                });
                edits(
                    &mut changes,
                    format!("#{}", entry.sequence_number),
                    row,
                    "(original no longer loaded or locked)",
                );
            }
        }
        ReplayScope::All | ReplayScope::BoundedDrain(_) | ReplayScope::BoundedResubmit(_) => edits(
            &mut changes,
            "All available".into(),
            None,
            "(read from each delivery at replay time)",
        ),
    }
    changes
}

fn quoted(text: &str) -> String {
    format!("{:?}", bounded_text(text, 100))
}

fn property_label(value: &sift_core::message::PropertyValue) -> String {
    let kind = value.kind().label();
    if value.stored_len() > 512 {
        return format!("{kind}: ({} bytes)", value.stored_len());
    }
    format!("{kind}: {}", quoted(&value.text()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_named_connections_have_distinct_labels() {
        let connections = [1, 2].map(|id| {
            let mut connection =
                Connection::connecting(uuid::Uuid::from_u128(id), "Local profile".into(), None);
            connection.info = Some(sift_mgmt::NamespaceInfo {
                name: "same-broker".into(),
                ..Default::default()
            });
            connection
        });
        let endpoints = connected_endpoints(&connections);
        assert_eq!(endpoints.len(), 2);
        assert_ne!(endpoints[0].label, endpoints[1].label);
        for endpoint in endpoints {
            assert!(endpoint.label.contains(&endpoint.identity.ns.to_string()));
        }
    }
}
