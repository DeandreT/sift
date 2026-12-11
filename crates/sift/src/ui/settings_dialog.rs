//! Modal dialog for inspecting and editing application settings live.
//!
//! Exposes `AppConfig`'s UI and management-retry preferences plus read-only
//! secret store backend / keyring canary fallback diagnostics.

use egui::{Key, KeyboardShortcut, Modifiers};
use sift_core::config::{AppConfig, RetryConfig, ThemePreference, UiConfig};
use sift_core::secrets::SecretStoreStatus;
use sift_core::theme::{CustomTheme, ThemeError, ThemeMode, audit_palette, upsert_custom_theme};

use crate::icons::{Icon, icon};

use super::appearance::Appearance;
pub use super::appearance::theme_icon;

/// Standard desktop shortcut for opening Settings (`Ctrl+,` / `Cmd+,`).
pub const SETTINGS_SHORTCUT: KeyboardShortcut =
    KeyboardShortcut::new(Modifiers::COMMAND, Key::Comma);

/// Mutable form state while the Settings modal is open.
#[derive(Debug)]
pub struct SettingsDialog {
    pub appearance: Appearance,
    pub custom_themes: Vec<CustomTheme>,
    pub pending_imports: Vec<CustomTheme>,
    pub peek_batch: String,
    pub confirm_delete_typed_name: bool,
    pub retry_count: String,
    pub retry_backoff_ms: String,
    pub error: Option<String>,
}

/// Validated `UiConfig` and `RetryConfig` ready to persist and apply live.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedSettings {
    pub ui: UiConfig,
    pub retry: RetryConfig,
}

/// Intent returned by [`show`] for the application controller to execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsAction {
    /// Validate, persist, and apply all settings live, then close on success.
    Save,
    /// Dismiss the Settings dialog without persisting unsaved form edits.
    Close,
    ResetDefaults,
    ImportTheme,
    ExportTheme,
}

impl SettingsDialog {
    #[must_use]
    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            appearance: Appearance::new(config.ui.clone()),
            custom_themes: config.custom_themes.clone(),
            pending_imports: Vec::new(),
            peek_batch: config.ui.peek_batch.to_string(),
            confirm_delete_typed_name: config.ui.confirm_delete_typed_name,
            retry_count: config.retry.count.to_string(),
            retry_backoff_ms: config.retry.backoff_ms.to_string(),
            error: None,
        }
    }

    /// Populate all form fields with default values from [`AppConfig::default`].
    pub fn reset_defaults(&mut self) {
        let defaults = AppConfig::default();
        self.peek_batch = defaults.ui.peek_batch.to_string();
        self.confirm_delete_typed_name = defaults.ui.confirm_delete_typed_name;
        self.appearance.reset_defaults();
        self.retry_count = defaults.retry.count.to_string();
        self.retry_backoff_ms = defaults.retry.backoff_ms.to_string();
        self.error = None;
    }

    pub fn stage_import(&mut self, theme: CustomTheme) -> Result<(), ThemeError> {
        let report = audit_palette(&theme.palette, false);
        if !report.is_passing() {
            return Err(ThemeError::InsufficientContrast(report.summary()));
        }
        upsert_custom_theme(&mut self.custom_themes, theme.clone())?;
        upsert_custom_theme(&mut self.pending_imports, theme.clone())?;
        if self.appearance.choices.theme != ThemePreference::System {
            self.appearance.set_preference(match theme.mode {
                ThemeMode::Dark => ThemePreference::Dark,
                ThemeMode::Light => ThemePreference::Light,
            });
        }
        self.appearance.select(theme.mode, theme.id);
        self.error = None;
        Ok(())
    }

    /// Parse and validate all editable settings bounds.
    pub fn validate(&self) -> Result<ValidatedSettings, String> {
        let peek_batch = self.peek_batch.trim().parse::<u32>().map_err(|_| {
            format!(
                "Default peek batch must be a whole number between {} and {}.",
                UiConfig::MIN_PEEK_BATCH,
                UiConfig::MAX_PEEK_BATCH
            )
        })?;
        let ui = UiConfig {
            peek_batch,
            confirm_delete_typed_name: self.confirm_delete_typed_name,
            ..self.appearance.choices.clone()
        };
        ui.validate()?;

        let retry_count = self.retry_count.trim().parse::<u32>().map_err(|_| {
            format!(
                "Retry count must be a whole number between {} and {}.",
                RetryConfig::MIN_COUNT,
                RetryConfig::MAX_COUNT
            )
        })?;
        let retry_backoff_ms = self.retry_backoff_ms.trim().parse::<u64>().map_err(|_| {
            format!(
                "Retry backoff must be a whole number between {} and {} ms.",
                RetryConfig::MIN_BACKOFF_MS,
                RetryConfig::MAX_BACKOFF_MS
            )
        })?;
        let retry = RetryConfig {
            count: retry_count,
            backoff_ms: retry_backoff_ms,
        };
        retry.validate()?;

        Ok(ValidatedSettings { ui, retry })
    }

    /// Validate the current inputs; updates `self.error` inline on failure.
    pub fn build(&mut self) -> Option<ValidatedSettings> {
        match self.validate() {
            Ok(validated) => {
                self.error = None;
                Some(validated)
            }
            Err(error) => {
                self.error = Some(error);
                None
            }
        }
    }
}

#[allow(clippy::too_many_lines)] // Appearance, safety, retries, and secret-store diagnostics share one compact modal.
pub fn show(
    ctx: &egui::Context,
    dialog: &mut SettingsDialog,
    secret_store: &SecretStoreStatus,
    saved_themes: &[CustomTheme],
) -> Option<SettingsAction> {
    let mut action = None;
    let mut submit_on_enter = false;

    let id = egui::Id::new("settings-dialog");
    let size = egui::vec2(
        (ctx.content_rect().width() - 48.0).clamp(280.0, 560.0),
        (ctx.content_rect().height() - 50.0).max(210.0),
    );
    // Keep the modal's hit region stable while Appearance changes height.
    let modal = egui::Modal::new(id)
        .area(
            egui::Modal::default_area(id)
                .default_size(size)
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 20.0)),
        )
        .show(ctx, |ui| {
        ui.set_width(size.x);
        ui.set_height(size.y);
        ui.heading(format!("{} Settings", icon(Icon::Settings)));
        let dialog_action = ui.horizontal(|ui| {
            let reset = ui.button("Reset defaults").clicked();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let save = ui.button(format!("{} Save", icon(Icon::Save))).clicked();
                let cancel = ui.button("Cancel").clicked();
                if cancel {
                    Some(SettingsAction::Close)
                } else if save {
                    Some(SettingsAction::Save)
                } else if reset {
                    Some(SettingsAction::ResetDefaults)
                } else {
                    None
                }
            }).inner
        }).inner;
        dialog.appearance.show_save_note(ui);
        ui.separator();
        ui.add_space(8.0);

        egui::ScrollArea::vertical()
            .max_height((ui.available_height() - 42.0).max(120.0))
            .show(ui, |ui| {
        dialog.appearance.show(ui, &dialog.custom_themes, saved_themes);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Import theme JSON…").clicked() {
                action = Some(SettingsAction::ImportTheme);
            }
            if ui.button("Export preview JSON…").clicked() {
                action = Some(SettingsAction::ExportTheme);
            }
        });

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);

        // ---- Messages & safety ------------------------------------------
        ui.label(egui::RichText::new("Messages & safety").strong());
        ui.add_space(4.0);
        egui::Grid::new("settings_messages_grid")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                let peek_label = ui.label("Default peek batch");
                ui.horizontal(|ui| {
                    let response = ui
                        .add(
                            egui::TextEdit::singleline(&mut dialog.peek_batch)
                                .desired_width(90.0)
                                .hint_text(UiConfig::default().peek_batch.to_string()),
                        )
                        .labelled_by(peek_label.id);
                    if response.changed() {
                        dialog.error = None;
                    }
                    if response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        submit_on_enter = true;
                    }
                    ui.label(
                        egui::RichText::new(format!(
                            "{}–{} messages per page",
                            UiConfig::MIN_PEEK_BATCH,
                            UiConfig::MAX_PEEK_BATCH
                        ))
                        .small()
                        .weak(),
                    );
                });
                ui.end_row();
            });
        ui.add_space(4.0);
        if ui
            .checkbox(
                &mut dialog.confirm_delete_typed_name,
                "Require typing the entity name to confirm deletes and purges",
            )
            .changed()
        {
            dialog.error = None;
        }
        ui.label(
            egui::RichText::new(
                "Applies to entity delete and message purge confirmations. Production profile guardrails stay active.",
            )
            .small()
            .weak(),
        );

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);

        // ---- Management API retries -------------------------------------
        ui.label(egui::RichText::new("Management API retries").strong());
        ui.add_space(2.0);
        ui.label(
            egui::RichText::new(
                "Applies only to idempotent read-only GET requests. Mutating PUT/DELETE requests and AMQP publishes are never auto-retried.",
            )
            .small()
            .weak(),
        );
        ui.add_space(4.0);
        egui::Grid::new("settings_retry_grid")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                let count_label = ui.label("Retry count");
                ui.horizontal(|ui| {
                    let response = ui
                        .add(
                            egui::TextEdit::singleline(&mut dialog.retry_count)
                                .desired_width(90.0)
                                .hint_text(RetryConfig::default().count.to_string()),
                        )
                        .labelled_by(count_label.id);
                    if response.changed() {
                        dialog.error = None;
                    }
                    if response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        submit_on_enter = true;
                    }
                    ui.label(
                        egui::RichText::new(format!(
                            "{}–{} retries (0 disables)",
                            RetryConfig::MIN_COUNT,
                            RetryConfig::MAX_COUNT
                        ))
                        .small()
                        .weak(),
                    );
                });
                ui.end_row();

                let backoff_label = ui.label("Initial backoff (ms)");
                ui.horizontal(|ui| {
                    let response = ui
                        .add(
                            egui::TextEdit::singleline(&mut dialog.retry_backoff_ms)
                                .desired_width(90.0)
                                .hint_text(RetryConfig::default().backoff_ms.to_string()),
                        )
                        .labelled_by(backoff_label.id);
                    if response.changed() {
                        dialog.error = None;
                    }
                    if response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        submit_on_enter = true;
                    }
                    ui.label(
                        egui::RichText::new(format!(
                            "{}–{} ms (exponential + jitter; honors Retry-After)",
                            RetryConfig::MIN_BACKOFF_MS,
                            RetryConfig::MAX_BACKOFF_MS
                        ))
                        .small()
                        .weak(),
                    );
                });
                ui.end_row();
            });

        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);

        // ---- Secret store (read-only) -----------------------------------
        ui.label(egui::RichText::new("Secret store").strong());
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Active backend:").weak());
            ui.label(secret_store.active_backend());
        });
        ui.add_space(2.0);
        match secret_store {
            SecretStoreStatus::Persistent { .. } => {
                ui.add(
                    egui::Label::new("Persistent across sessions (startup canary probe passed)")
                        .wrap(),
                );
            }
            SecretStoreStatus::SessionFallback {
                attempted_backend,
                reason,
                ..
            } => {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!(
                            "Keyring fallback — {attempted_backend} canary probe failed; secrets are session-only and cleared on exit."
                        ))
                        .color(ui.visuals().warn_fg_color),
                    )
                    .wrap(),
                );
                if !reason.is_empty() {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!("Probe detail: {reason}"))
                                .small()
                                .weak(),
                        )
                        .wrap(),
                    );
                }
            }
            SecretStoreStatus::SessionOnly { .. } => {
                ui.add(
                    egui::Label::new(
                        "Session only — secrets live in memory and are cleared on exit.",
                    )
                    .wrap(),
                );
            }
        }

        });
        if let Some(error) = &dialog.error {
            ui.add_space(8.0);
            super::theme::with_recovery_colors(ui, |ui| {
                ui.colored_label(ui.visuals().error_fg_color, error);
            });
        }

        action = dialog_action.or(if submit_on_enter {
            Some(SettingsAction::Save)
        } else {
            action
        });
    });

    if modal.should_close() && action.is_none() {
        action = Some(SettingsAction::Close);
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insufficient_contrast_import_leaves_the_draft_and_library_intact() {
        let mut dialog = SettingsDialog::from_config(&AppConfig::default());
        let mut palette = sift_core::theme::builtin_theme("sift-dark")
            .unwrap()
            .palette;
        palette.warning = palette.bg_modal;
        let error = dialog
            .stage_import(CustomTheme {
                id: "low-contrast".to_owned(),
                name: "Low contrast".to_owned(),
                mode: ThemeMode::Dark,
                palette,
            })
            .unwrap_err();
        assert!(
            matches!(error, ThemeError::InsufficientContrast(message) if message.contains("warning"))
        );
        assert_eq!(dialog.appearance.choices, UiConfig::default());
        assert_eq!(dialog.custom_themes, []);
        assert_eq!(dialog.pending_imports, []);
    }

    #[test]
    fn validates_bounds_and_rejects_invalid_inputs() {
        let mut dialog = SettingsDialog::from_config(&AppConfig::default());
        let valid = dialog.build().expect("defaults are valid");
        assert_eq!(valid.ui, UiConfig::default());
        assert_eq!(valid.retry, RetryConfig::default());

        // Out-of-bounds peek_batch
        dialog.peek_batch = "0".into();
        assert!(dialog.build().is_none());
        assert!(
            dialog
                .error
                .as_deref()
                .unwrap()
                .contains("Default peek batch")
        );

        dialog.peek_batch = "1001".into();
        assert!(dialog.build().is_none());

        dialog.peek_batch = "abc".into();
        assert!(dialog.build().is_none());

        // Restore valid peek_batch, test retry_count
        dialog.peek_batch = "250".into();
        dialog.retry_count = "11".into();
        assert!(dialog.build().is_none());
        assert!(dialog.error.as_deref().unwrap().contains("Retry count"));

        dialog.retry_count = "0".into();
        assert!(dialog.build().is_some());

        // Out-of-bounds backoff_ms
        dialog.retry_backoff_ms = "10".into();
        assert!(dialog.build().is_none());
        assert!(dialog.error.as_deref().unwrap().contains("Retry backoff"));

        dialog.retry_backoff_ms = "30001".into();
        assert!(dialog.build().is_none());

        dialog.retry_backoff_ms = "750".into();
        dialog.confirm_delete_typed_name = false;
        dialog.appearance.set_preference(ThemePreference::Light);
        let validated = dialog.build().expect("bounded settings succeed");
        assert_eq!(validated.ui.theme, ThemePreference::Light);
        assert_eq!(validated.ui.peek_batch, 250);
        assert!(!validated.ui.confirm_delete_typed_name);
        assert_eq!(validated.retry.count, 0);
        assert_eq!(validated.retry.backoff_ms, 750);
    }

    #[test]
    fn reset_defaults_restores_all_fields() {
        let mut dialog = SettingsDialog::from_config(&AppConfig::default());
        dialog.appearance.set_preference(ThemePreference::Dark);
        dialog.peek_batch = "42".into();
        dialog.confirm_delete_typed_name = false;
        dialog.retry_count = "9".into();
        dialog.retry_backoff_ms = "2000".into();
        dialog.error = Some("stale error".into());
        dialog.reset_defaults();
        assert_eq!(dialog.appearance.choices.theme, ThemePreference::System);
        assert_eq!(dialog.peek_batch, "100");
        assert!(dialog.confirm_delete_typed_name);
        assert_eq!(dialog.retry_count, "3");
        assert_eq!(dialog.retry_backoff_ms, "500");
        assert!(dialog.error.is_none());
    }
}
