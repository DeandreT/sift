//! Shared Appearance picker and specimen for the desktop app and browser demo.

use egui::Stroke;
use sift_core::config::{ProfileEnvironment, ThemePreference, UiConfig};
use sift_core::theme::{
    CustomTheme, ResolvedTheme, ThemeMode, ThemeResolution, resolve_theme_for_mode, themes_for_mode,
};

use super::{
    entity_view::count_chip,
    environment_badge,
    payload_diff::Diff,
    payload_find::Find,
    syntax::{self, MAX_SYNTAX_BYTES_INSPECTOR, SyntaxLanguage},
    theme::{self, ThemeCache, ThemeKey, UiTheme, rgb},
};
use crate::icons::{Icon, icon};

const SAMPLE: &str = "{\n  \"queue\": \"orders\", \"active\": true,\n  \"retryQueue\": \"orders-dlq\", \"attempt\": 2\n}";

#[derive(Debug)]
pub struct Appearance {
    pub choices: UiConfig,
    saved: UiConfig,
    preview_mode: Option<ThemeMode>,
    find: Find,
    diff: Diff,
    diff_find: Find,
    diagnostic: Option<(ThemeKey, String, bool)>,
}

impl Appearance {
    pub fn new(choices: UiConfig) -> Self {
        Self {
            saved: choices.clone(),
            choices,
            preview_mode: None,
            find: Find::with_query("orders"),
            diff: Diff::appearance_sample(),
            diff_find: Find::default(),
            diagnostic: None,
        }
    }

    pub(crate) fn reset_defaults(&mut self) {
        *self = Self {
            saved: self.saved.clone(),
            ..Self::new(UiConfig::default())
        };
    }

    pub fn set_preference(&mut self, preference: ThemePreference) {
        self.choices.theme = preference;
        self.preview_mode = None;
    }

    /// Edit the appropriate slot. A System draft can preview either slot
    /// without changing what will happen when the operating system switches.
    pub fn select(&mut self, mode: ThemeMode, id: String) {
        self.choices.set_theme_id_for(mode, id);
        self.preview_mode = Some(mode);
    }

    /// Stage a preset from Ctrl+K, retaining System's host-following behavior.
    pub fn preview_preset(&mut self, mode: ThemeMode, id: String) {
        if self.choices.theme != ThemePreference::System {
            self.set_preference(if mode.is_dark() {
                ThemePreference::Dark
            } else {
                ThemePreference::Light
            });
        }
        self.select(mode, id);
    }

    pub fn mode(&self, ctx: &egui::Context) -> ThemeMode {
        self.preview_mode
            .unwrap_or_else(|| self.choices.resolved_mode(theme::host_mode(ctx).is_dark()))
    }

    pub fn sync(
        &self,
        ctx: &egui::Context,
        cache: &mut ThemeCache,
        library: &[CustomTheme],
    ) -> bool {
        cache
            .sync(
                ctx,
                self.choices.theme,
                &self.choices.dark_theme,
                &self.choices.light_theme,
                library,
                self.preview_mode,
            )
            .1
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        library: &[CustomTheme],
        saved_library: &[CustomTheme],
    ) {
        let theme_import_pending = library != saved_library;
        ui.horizontal_wrapped(|ui| {
            ui.strong("Appearance");
            let changed = self.saved.theme != self.choices.theme
                || self.saved.dark_theme != self.choices.dark_theme
                || self.saved.light_theme != self.choices.light_theme
                || theme_import_pending;
            ui.weak(if changed {
                "Unsaved preview"
            } else {
                "Saved preferences"
            });
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Mode");
            for preference in ThemePreference::ALL {
                let label = format!("{} {}", icon(theme_icon(preference)), preference.label());
                if ui
                    .selectable_label(self.choices.theme == preference, label)
                    .clicked()
                {
                    self.set_preference(preference);
                }
            }
        });
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            if self.choices.theme == ThemePreference::System || self.mode(ui.ctx()) == mode {
                self.show_slot(ui, mode, library);
            }
        }
        if self.choices.theme == ThemePreference::System {
            ui.horizontal_wrapped(|ui| {
                let reported = theme::reported_host_mode(ui.ctx());
                let host_label = match reported {
                    Some(host) => format!("Host: {}", host.label()),
                    None => format!(
                        "Host preference unavailable · System fallback: {}",
                        theme::host_mode(ui.ctx()).label(),
                    ),
                };
                ui.label(format!(
                    "{host_label} · Preview: {}",
                    self.mode(ui.ctx()).label()
                ));
                let preview_label = if reported.is_some() {
                    "Preview host mode"
                } else {
                    "Preview System fallback"
                };
                if self.preview_mode.is_some() && ui.button(preview_label).clicked() {
                    self.preview_mode = None;
                }
            });
        }
        self.show_pending_changes(ui, library, saved_library);
        if theme_import_pending {
            ui.weak("Theme imports are not saved yet.");
        }
        ui.small("Swatches: Canvas · Surface · Text · Accent · Syntax");
        ui.weak("Changes are previewed live. Save to keep them, or press Esc to cancel.");
        let active = theme::current(ui.ctx());
        self.show_specimen(ui, &active);
        if active.resolved.is_custom {
            if self
                .diagnostic
                .as_ref()
                .is_none_or(|(key, _, _)| *key != active.key)
            {
                let report = sift_core::theme::audit_palette(
                    active.palette(),
                    active.resolved.high_contrast,
                );
                self.diagnostic = Some((active.key, report.summary(), report.is_passing()));
            }
            if let Some((_, message, passed)) = &self.diagnostic {
                if *passed {
                    ui.colored_label(rgb(active.palette().success), message);
                } else {
                    let mode = active.resolved.mode;
                    let restore = theme::with_recovery_colors(ui, |ui| {
                        ui.colored_label(ui.visuals().warn_fg_color, message);
                        ui.button(format!("Use Sift {}", mode.label())).clicked()
                    });
                    if restore {
                        self.select(mode, mode.default_preset_id().to_owned());
                    }
                }
            }
        }
    }

    fn show_pending_changes(
        &self,
        ui: &mut egui::Ui,
        library: &[CustomTheme],
        saved_library: &[CustomTheme],
    ) {
        if self.saved.theme != self.choices.theme {
            ui.label(format!(
                "Mode — saved: {}; draft: {}",
                self.saved.theme.label(),
                self.choices.theme.label(),
            ));
        }
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            let saved_id = self.saved.theme_id_for(mode);
            let draft_id = self.choices.theme_id_for(mode);
            if saved_id == draft_id && saved_library == library {
                continue;
            }
            let saved = resolve_theme_for_mode(mode, saved_id, saved_library);
            let draft = resolve_theme_for_mode(mode, draft_id, library);
            if saved_id == draft_id
                && saved.theme == draft.theme
                && saved.fallback == draft.fallback
            {
                continue;
            }
            let describe = |id: &str, resolved: ThemeResolution| {
                if resolved.fallback.is_some() {
                    format!("{id} unavailable (using {})", resolved.theme.name)
                } else {
                    resolved.theme.name
                }
            };
            let saved_name = describe(saved_id, saved);
            let draft_name = describe(draft_id, draft);
            let replacement = if saved_id == draft_id {
                " (replacement)"
            } else {
                ""
            };
            ui.label(format!(
                "{} preset — saved: {saved_name}; draft: {draft_name}{replacement}",
                mode.label(),
            ));
        }
    }

    pub fn show_save_note(&self, ui: &mut egui::Ui) {
        if self.choices.theme == ThemePreference::System {
            let note = match theme::reported_host_mode(ui.ctx()) {
                Some(host) => format!("After Save, System follows the host ({})", host.label()),
                None => format!(
                    "After Save, System uses the {} fallback while the host preference is unavailable",
                    theme::host_mode(ui.ctx()).label(),
                ),
            };
            ui.weak(note);
        }
    }

    fn show_slot(&mut self, ui: &mut egui::Ui, mode: ThemeMode, library: &[CustomTheme]) {
        let id = self.choices.theme_id_for(mode);
        let resolved = resolve_theme_for_mode(mode, id, library);
        let active_id = resolved.theme.id.as_str();
        let mut selected = None;
        ui.horizontal_wrapped(|ui| {
            let label = ui.label(format!("{} preset", mode.label()));
            let combo = egui::ComboBox::from_id_salt(("appearance-slot", mode))
                .width(196.0)
                .selected_text(&resolved.theme.name)
                .show_ui(ui, |ui| {
                    for preset in themes_for_mode(mode, library) {
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_label(preset.id == active_id, &preset.name)
                                .clicked()
                            {
                                selected = Some(preset.id.clone());
                                ui.close();
                            }
                            swatches(ui, &preset);
                        });
                    }
                });
            let is_open = combo.inner.is_some();
            let response = combo
                .response
                .labelled_by(label.id)
                .on_hover_text("When focused, use ↑ or ↓ to preview a preset");
            if response.has_focus() && !is_open {
                ui.memory_mut(|memory| {
                    memory.set_focus_lock_filter(
                        response.id,
                        egui::EventFilter {
                            vertical_arrows: true,
                            ..egui::EventFilter::default()
                        },
                    );
                });
                let offset = ui.input_mut(|input| {
                    if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
                        Some(1)
                    } else if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
                        Some(-1)
                    } else {
                        None
                    }
                });
                if let Some(offset) = offset {
                    let themes = themes_for_mode(mode, library);
                    if let Some(current) = themes.iter().position(|preset| preset.id == active_id) {
                        let next = current.saturating_add_signed(offset).min(themes.len() - 1);
                        selected = Some(themes[next].id.clone());
                    }
                }
            }
            swatches(ui, &resolved.theme);
            if self.choices.theme == ThemePreference::System
                && ui
                    .button(format!("Preview {}", mode.label().to_lowercase()))
                    .clicked()
            {
                self.preview_mode = Some(mode);
            }
        });
        if let Some(selected) = selected {
            self.select(mode, selected);
        } else if let Some(fallback) = resolved.fallback {
            ui.colored_label(ui.visuals().warn_fg_color, fallback.to_string());
        }
    }

    fn show_specimen(&mut self, ui: &mut egui::Ui, active: &UiTheme) {
        let p = active.palette();
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong(format!("Preview · {}", active.resolved.name));
                environment_badge::badge(ui, Some(ProfileEnvironment::Prod));
                count_chip(ui, "DLQ", 2, Some(rgb(p.warning)));
            });
            let selection = egui::RichText::new("Selected text")
                .color(rgb(p.selection_fg))
                .background_color(rgb(p.selection_bg));
            ui.horizontal_wrapped(|ui| {
                ui.label(selection);
                ui.weak("Select text in the sample below");
            });
            self.find.controls(ui, |find| find.scan_text(SAMPLE));
            self.find.show_status(ui);
            let mut source = SAMPLE;
            let mut layouter = |ui: &egui::Ui, text: &dyn egui::TextBuffer, width| {
                syntax::layout_galley(
                    ui,
                    text.as_str(),
                    SyntaxLanguage::Json,
                    MAX_SYNTAX_BYTES_INSPECTOR,
                    width,
                    Some((&self.find, 0, 0)),
                    None,
                )
            };
            ui.add(
                egui::TextEdit::multiline(&mut source)
                    .font(egui::TextStyle::Monospace)
                    .desired_rows(4)
                    .desired_width(f32::INFINITY)
                    .layouter(&mut layouter),
            )
            .on_hover_text("Read-only JSON sample");
            self.diff.show_body(ui, &self.diff_find, None, false, None);
        });
    }
}

fn swatches(ui: &mut egui::Ui, theme: &ResolvedTheme) {
    let p = &theme.palette;
    for (label, color) in ["Canvas", "Surface", "Text", "Accent", "Syntax"]
        .into_iter()
        .zip(p.preview_swatches())
    {
        let (rect, response) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
        ui.painter().rect(
            rect,
            2.0,
            rgb(color),
            Stroke::new(1.0, ui.visuals().noninteractive().bg_stroke.color),
            egui::StrokeKind::Inside,
        );
        response.on_hover_text(format!("{label} · {}", color.to_hex()));
    }
}

pub const fn theme_icon(theme: ThemePreference) -> Icon {
    match theme {
        ThemePreference::System => Icon::Monitor,
        ThemePreference::Light => Icon::Sun,
        ThemePreference::Dark => Icon::Moon,
    }
}
