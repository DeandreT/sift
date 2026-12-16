//! Modal dialog for managing saved namespace profiles and connecting.
//!
//! Connection strings and client secrets are handled by the credential store.

use sift_core::config::{AppConfig, AuthMethod, NamespaceProfile, ProfileEnvironment};
use sift_core::connection::{
    AzureCloud, DataScope, NamespaceConnection, TransportType, entra_endpoint,
};
use sift_core::secrets::SecretStoreStatus;
use uuid::Uuid;

use crate::icons::{Icon, icon};
use crate::state::Connection;

use super::profile_status::{
    CredentialObservations, CredentialReadiness, scope_label, show_connection_status,
};

const TEXT_WIDTH: f32 = 358.0;

#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
pub enum Authentication {
    #[default]
    Sas,
    Cli,
    ServicePrincipal,
}

#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
enum ScopeKind {
    #[default]
    Namespace,
    Queue,
    Topic,
    Subscription,
}

/// State of the open dialog (the dialog is open iff the app holds `Some`).
#[derive(Default)]
pub struct ConnectDialog {
    /// Currently selected saved profile, if any.
    pub selected: Option<Uuid>,
    /// Metadata at selection time, even if another window refreshes the app's config.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) profile_snapshot: Option<NamespaceProfile>,
    pub name: String,
    pub environment: Option<ProfileEnvironment>,
    /// Pasted connection string; empty means "use the stored secret".
    pub connection_string: String,
    /// Connect this profile automatically when the app starts.
    pub auto_connect: bool,
    pub authentication: Authentication,
    pub namespace: String,
    pub tenant_id: String,
    pub client_id: String,
    pub client_secret: String,
    pub cloud: AzureCloud,
    scope_kind: ScopeKind,
    scope_name: String,
    scope_topic: String,
    pub sas_entity_is_topic: bool,
    pub scope_session_id: String,
    pub transport: TransportType,
    pub error: Option<String>,
}

impl std::fmt::Debug for ConnectDialog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectDialog")
            .field("selected", &self.selected)
            .field("authentication", &self.authentication)
            .finish_non_exhaustive()
    }
}

impl ConnectDialog {
    #[must_use]
    pub fn from_profile(profile: &NamespaceProfile) -> Self {
        let mut dialog = Self {
            selected: Some(profile.id),
            #[cfg(not(target_arch = "wasm32"))]
            profile_snapshot: Some(profile.clone()),
            name: profile.name.clone(),
            auto_connect: profile.auto_connect,
            environment: profile.environment,
            ..Self::default()
        };
        match &profile.auth {
            AuthMethod::ConnectionString => {}
            AuthMethod::AzureAd { tenant_id } => {
                dialog.authentication = Authentication::Cli;
                dialog.tenant_id = tenant_id.clone().unwrap_or_default();
            }
            AuthMethod::ServicePrincipal {
                tenant_id,
                client_id,
            } => {
                dialog.authentication = Authentication::ServicePrincipal;
                dialog.tenant_id = tenant_id.to_string();
                dialog.client_id = client_id.to_string();
            }
        }
        match &profile.data_scope {
            None => {}
            Some(DataScope::Queue { name }) => {
                dialog.scope_kind = ScopeKind::Queue;
                dialog.scope_name.clone_from(name);
            }
            Some(DataScope::Topic { name }) => {
                dialog.scope_kind = ScopeKind::Topic;
                dialog.scope_name.clone_from(name);
            }
            Some(DataScope::Subscription { topic, name }) => {
                dialog.scope_kind = ScopeKind::Subscription;
                dialog.scope_topic.clone_from(topic);
                dialog.scope_name.clone_from(name);
            }
        }
        profile
            .endpoint
            .as_ref()
            .and_then(|endpoint| endpoint.host_str())
            .unwrap_or_default()
            .clone_into(&mut dialog.namespace);
        dialog.cloud = profile
            .cloud
            .or_else(|| AzureCloud::from_host(&dialog.namespace))
            .unwrap_or_default();
        dialog.transport = profile.transport;
        dialog.sas_entity_is_topic = profile.sas_entity_is_topic;
        profile
            .scope_session_id
            .as_deref()
            .unwrap_or_default()
            .clone_into(&mut dialog.scope_session_id);
        dialog
    }

    pub fn data_scope(&self) -> Option<DataScope> {
        let name = self.scope_name.trim();
        match self.scope_kind {
            ScopeKind::Namespace => None,
            ScopeKind::Queue => Some(DataScope::Queue { name: name.into() }),
            ScopeKind::Topic => Some(DataScope::Topic { name: name.into() }),
            ScopeKind::Subscription => Some(DataScope::Subscription {
                topic: self.scope_topic.trim().into(),
                name: name.into(),
            }),
        }
    }

    pub fn session_id(&self) -> Option<String> {
        let can_probe_session = self.authentication == Authentication::Sas
            || matches!(self.scope_kind, ScopeKind::Queue | ScopeKind::Subscription);
        let id = self.scope_session_id.trim();
        (can_probe_session && !id.is_empty()).then(|| id.to_owned())
    }

    pub(crate) fn saved_principal_matches(
        &self,
        profile: &NamespaceProfile,
        cloud: AzureCloud,
    ) -> bool {
        matches!(profile.auth, AuthMethod::ServicePrincipal { tenant_id, client_id }
            if profile.cloud == Some(cloud)
                && self.tenant_id.trim().parse::<Uuid>().ok() == Some(tenant_id)
                && self.client_id.trim().parse::<Uuid>().ok() == Some(client_id))
    }
}

/// What the user asked the dialog to do this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogAction {
    Save,
    Connect,
    SignIn,
    Delete(Uuid),
    Close,
}

#[allow(clippy::too_many_lines)] // Saved profiles, authentication fields, and actions share one modal.
pub fn show(
    ctx: &egui::Context,
    dialog: &mut ConnectDialog,
    config: &AppConfig,
    connections: &[Connection],
    credentials: &CredentialObservations,
    store: &SecretStoreStatus,
) -> Option<DialogAction> {
    let mut action = None;

    let modal = egui::Modal::new(egui::Id::new("connect-dialog")).show(ctx, |ui| {
        ui.set_width(520.0);
        ui.heading("Connect to Service Bus");
        ui.add_space(8.0);

        // Saved profiles.
        let selected_label = dialog
            .selected
            .and_then(|id| config.profile(id))
            .map_or_else(
                || "New profile…".to_owned(),
                |p| super::connection_label::saved(p, &config.profiles),
            );
        // ComboBox scrolls longer lists inside this height limit.
        let row_height = ui.spacing().interact_size.y.max(
            ui.text_style_height(&egui::TextStyle::Button) + 2.0 * ui.spacing().button_padding.y,
        ) + ui.spacing().item_spacing.y;
        egui::ComboBox::from_label("Saved profiles")
            .height((12.0 * row_height).min(ctx.content_rect().height() * 0.5))
            .width(350.0_f32.min(ui.available_width() * 0.7))
            .truncate()
            .selected_text(&selected_label)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(dialog.selected.is_none(), "New profile…")
                    .clicked()
                {
                    *dialog = ConnectDialog::default();
                }
                for profile in &config.profiles {
                    let label = super::connection_label::saved(profile, &config.profiles);
                    if ui
                        .add(
                            egui::Button::selectable(dialog.selected == Some(profile.id), &label)
                                .truncate(),
                        )
                        .on_hover_text(label)
                        .clicked()
                    {
                        *dialog = ConnectDialog::from_profile(profile);
                    }
                }
            })
            .response
            .on_hover_text(selected_label);

        ui.add_space(8.0);

        egui::Grid::new("connect-fields")
            .num_columns(2)
            .spacing([8.0, 6.0])
            .show(ui, |ui| {
                let name = ui.label("Name");
                ui.add(
                    egui::TextEdit::singleline(&mut dialog.name)
                        .hint_text("e.g. prod-orders")
                        .desired_width(TEXT_WIDTH),
                )
                .labelled_by(name.id);
                ui.end_row();

                let environment = ui.label("Environment");
                egui::ComboBox::from_id_salt("profile-environment")
                    .selected_text(
                        dialog
                            .environment
                            .map_or("Unset", ProfileEnvironment::label),
                    )
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut dialog.environment, None, "Unset");
                        for value in [
                            ProfileEnvironment::Prod,
                            ProfileEnvironment::Staging,
                            ProfileEnvironment::Dev,
                        ] {
                            ui.selectable_value(
                                &mut dialog.environment,
                                Some(value),
                                value.label(),
                            );
                        }
                    })
                    .response
                    .labelled_by(environment.id)
                    .on_hover_text("The label applies when you connect this profile.");
                ui.end_row();

                ui.label("Authentication");
                ui.horizontal(|ui| {
                    ui.selectable_value(
                        &mut dialog.authentication,
                        Authentication::Sas,
                        "SAS connection string",
                    );
                    ui.selectable_value(
                        &mut dialog.authentication,
                        Authentication::Cli,
                        "Microsoft Entra ID",
                    );
                    ui.selectable_value(
                        &mut dialog.authentication,
                        Authentication::ServicePrincipal,
                        "Service principal",
                    );
                });
                ui.end_row();

                if dialog.authentication == Authentication::Sas {
                    sas_fields(ui, dialog);
                } else {
                    entra_fields(ui, dialog);
                }
            });

        ui.add_space(6.0);
        show_access(ui, dialog, config, connections, credentials, store);
        ui.checkbox(&mut dialog.auto_connect, "Connect automatically on startup")
            .on_hover_text("Open this namespace when sift launches");

        if let Some(error) = &dialog.error {
            ui.add_space(4.0);
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        ui.add_space(12.0);

        ui.horizontal(|ui| {
            let connect = format!("{} Connect", icon(Icon::Plug));
            if ui.button(connect).clicked() {
                action = Some(DialogAction::Connect);
            }
            if dialog.authentication == Authentication::Cli
                && ui.button("Sign in and connect").clicked()
            {
                action = Some(DialogAction::SignIn);
            }
            if ui.button("Save").clicked() {
                action = Some(DialogAction::Save);
            }
            if let Some(id) = dialog.selected
                && ui.button("Delete").clicked()
            {
                action = Some(DialogAction::Delete(id));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Cancel").clicked() {
                    action = Some(DialogAction::Close);
                }
            });
        });
    });

    if modal.should_close() && action.is_none() {
        action = Some(DialogAction::Close);
    }
    action
}

fn sas_fields(ui: &mut egui::Ui, dialog: &mut ConnectDialog) {
    let label = ui.label("Connection string");
    ui.vertical(|ui| {
        let hint = if dialog.selected.is_some() {
            "Leave blank to try the saved credential"
        } else {
            "Endpoint=sb://…;SharedAccessKeyName=…;SharedAccessKey=…"
        };
        ui.add(
            egui::TextEdit::singleline(&mut dialog.connection_string)
                .hint_text(hint)
                .password(true)
                .desired_width(TEXT_WIDTH),
        )
        .labelled_by(label.id);
    });
    ui.end_row();
    let label = ui.label("SAS EntityPath");
    ui.horizontal(|ui| {
        ui.selectable_value(&mut dialog.sas_entity_is_topic, false, "Queue");
        ui.selectable_value(&mut dialog.sas_entity_is_topic, true, "Topic");
    })
    .response
    .labelled_by(label.id)
    .on_hover_text(
        "Used only for scoped SAS strings. Subscription paths are recognized automatically.",
    );
    ui.end_row();
    session_field(ui, dialog);
}

fn show_access(
    ui: &mut egui::Ui,
    dialog: &ConnectDialog,
    config: &AppConfig,
    connections: &[Connection],
    credentials: &CredentialObservations,
    store: &SecretStoreStatus,
) {
    ui.separator();
    let saved = dialog.selected.and_then(|id| config.profile(id));
    let sas = dialog.authentication == Authentication::Sas;
    let typed = if sas {
        !dialog.connection_string.trim().is_empty()
    } else {
        !dialog.client_secret.is_empty()
    };
    let (host, scope, reusable) = if sas && typed {
        NamespaceConnection::parse(&dialog.connection_string)
            .ok()
            .map_or(
                (None, "Unknown · invalid connection string".into(), false),
                |conn| {
                    let scope = conn
                        .data_scope(dialog.sas_entity_is_topic)
                        .map_or_else(|_| "Invalid entity scope".into(), scope_label);
                    (Some(conn.fully_qualified_namespace), scope, false)
                },
            )
    } else if sas {
        let saved = saved.filter(|profile| matches!(profile.auth, AuthMethod::ConnectionString));
        let host = saved
            .and_then(|profile| profile.endpoint.as_ref())
            .and_then(|url| url.host_str())
            .map(str::to_owned);
        let scope = saved.map_or_else(
            || "Unknown until a connection string is entered".into(),
            |profile| credentials.sas_request_label(config, profile.id, dialog.sas_entity_is_topic),
        );
        (host, scope, saved.is_some())
    } else {
        let endpoint = entra_endpoint(&dialog.namespace, Some(dialog.cloud)).ok();
        let reusable = endpoint.as_ref().is_some_and(|(_, cloud)| {
            saved.is_some_and(|profile| dialog.saved_principal_matches(profile, *cloud))
        });
        let host = endpoint.and_then(|(url, _)| url.host_str().map(str::to_owned));
        (host, scope_label(dialog.data_scope()), reusable)
    };
    ui.label(format!(
        "Requested access: {scope} · {}",
        host.as_deref().unwrap_or("Namespace not set or invalid")
    ));
    ui.weak("Requested access is not confirmed until Connect.");
    ui.strong("Current connection");
    show_connection_status(
        ui,
        dialog
            .selected
            .and_then(|id| connections.iter().find(|conn| conn.profile_id == id)),
    );
    if dialog.authentication == Authentication::Cli {
        ui.label("Already signed in? Choose Connect to reuse your Azure CLI session (2.54+).");
        ui.weak("Sign in and connect starts a new browser sign-in every time.");
    } else {
        let status = if typed {
            "New credential entered · not saved yet"
        } else if let Some(id) = dialog.selected.filter(|_| reusable) {
            credentials.readiness(config, id).label()
        } else if sas && dialog.selected.is_some() {
            // Switching back to SAS can expose an unchecked stored reference,
            // independent of the last credential used by this profile.
            CredentialReadiness::Unchecked.label()
        } else {
            CredentialReadiness::Missing.label()
        };
        ui.label(status);
        if store.is_fallback() {
            ui.weak(
                "The OS credential store is unavailable. Credentials kept here are session only.",
            );
        } else if !store.is_persistent() {
            ui.weak("Session-only storage: credentials are not remembered after exit.");
        }
    }
    ui.weak("Save keeps the profile without connecting.");
}

fn entra_fields(ui: &mut egui::Ui, dialog: &mut ConnectDialog) {
    let cloud_label = ui.label("Azure cloud");
    egui::ComboBox::from_id_salt("azure-cloud")
        .selected_text(dialog.cloud.label())
        .show_ui(ui, |ui| {
            for cloud in AzureCloud::ALL {
                ui.selectable_value(&mut dialog.cloud, cloud, cloud.label());
            }
        })
        .response
        .labelled_by(cloud_label.id);
    ui.end_row();
    let sample = format!("orders{}", dialog.cloud.namespace_suffix());
    text_field(ui, "Namespace", &mut dialog.namespace, &sample);
    let principal = dialog.authentication == Authentication::ServicePrincipal;
    let tenant_hint = if principal {
        "Directory (tenant) ID"
    } else {
        "Tenant ID or domain (optional)"
    };
    text_field(ui, "Tenant", &mut dialog.tenant_id, tenant_hint);
    if principal {
        text_field(
            ui,
            "Client ID",
            &mut dialog.client_id,
            "Application (client) ID",
        );
        let label = ui.label("Client secret");
        ui.add(
            egui::TextEdit::singleline(&mut dialog.client_secret)
                .password(true)
                .hint_text("Secret value; leave blank to use the saved value")
                .desired_width(TEXT_WIDTH),
        )
        .labelled_by(label.id);
        ui.end_row();
    }
    ui.label("Transport");
    ui.horizontal(|ui| {
        ui.selectable_value(&mut dialog.transport, TransportType::AmqpTcp, "AMQP TCP");
        ui.selectable_value(
            &mut dialog.transport,
            TransportType::AmqpWebSockets,
            "AMQP WebSockets",
        );
    });
    ui.end_row();
    ui.label("Access");
    ui.horizontal(|ui| {
        for (kind, label) in [
            (ScopeKind::Namespace, "Namespace"),
            (ScopeKind::Queue, "Queue"),
            (ScopeKind::Topic, "Topic"),
            (ScopeKind::Subscription, "Subscription"),
        ] {
            ui.selectable_value(&mut dialog.scope_kind, kind, label);
        }
    });
    ui.end_row();
    match dialog.scope_kind {
        ScopeKind::Namespace => {}
        ScopeKind::Queue => text_field(ui, "Queue name", &mut dialog.scope_name, "orders"),
        ScopeKind::Topic => text_field(ui, "Topic name", &mut dialog.scope_name, "orders"),
        ScopeKind::Subscription => {
            text_field(ui, "Topic name", &mut dialog.scope_topic, "orders");
            text_field(ui, "Subscription name", &mut dialog.scope_name, "billing");
        }
    }
    if matches!(
        dialog.scope_kind,
        ScopeKind::Queue | ScopeKind::Subscription
    ) {
        session_field(ui, dialog);
    }
}

fn session_field(ui: &mut egui::Ui, dialog: &mut ConnectDialog) {
    text_field(
        ui,
        "Verify session ID",
        &mut dialog.scope_session_id,
        "Optional, for session-enabled queues or subscriptions",
    );
}

fn text_field(ui: &mut egui::Ui, label: &str, text: &mut String, hint: &str) {
    let label = ui.label(label);
    ui.add(
        egui::TextEdit::singleline(text)
            .hint_text(hint)
            .desired_width(TEXT_WIDTH),
    )
    .labelled_by(label.id);
    ui.end_row();
}
