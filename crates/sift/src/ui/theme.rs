//! Shared GUI theme runtime: translates `sift_core::theme::ThemePalette` into
//! cached `egui::Visuals`, `egui_dock::Style`, themed toasts, and a stable
//! `ThemeKey` so repeated idle frames do zero redundant work while same-polarity
//! preset switches immediately invalidate downstream syntax/diff caches.

use std::sync::{Arc, OnceLock};

use egui::{Color32, Stroke};
use sift_core::config::ThemePreference;
use sift_core::theme::{
    CustomTheme, DEFAULT_DARK_THEME_ID, DEFAULT_LIGHT_THEME_ID, ResolvedTheme, Rgb, ThemeMode,
    builtin_theme, resolve_theme_for_mode,
};

/// Stable content key for the currently resolved theme palette.
/// Changes on any preset or custom palette change, including switches within
/// the same dark or light polarity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ThemeKey(u64);

impl ThemeKey {
    #[must_use]
    pub fn of(theme: &ResolvedTheme) -> Self {
        Self(theme.fingerprint())
    }
}

/// Convert a core [`Rgb`] color to an opaque [`egui::Color32`].
#[must_use]
pub const fn rgb(c: Rgb) -> Color32 {
    Color32::from_rgb(c.0, c.1, c.2)
}

/// Convert a core [`Rgb`] color + unmultiplied alpha to [`egui::Color32`].
#[must_use]
pub fn rgba(c: Rgb, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.0, c.1, c.2, alpha)
}

/// Complete pre-built GUI theme bundle cached per [`ThemeKey`].
#[derive(Debug, Clone)]
pub struct UiTheme {
    pub key: ThemeKey,
    pub resolved: ResolvedTheme,
    pub visuals: egui::Visuals,
    pub dock_style: egui_dock::Style,
}

impl UiTheme {
    #[must_use]
    pub fn from_resolved(resolved: ResolvedTheme) -> Self {
        let key = ThemeKey::of(&resolved);
        let visuals = build_visuals(&resolved);
        let dock_style = build_dock_style(&resolved, &visuals);
        Self {
            key,
            resolved,
            visuals,
            dock_style,
        }
    }

    #[must_use]
    pub const fn palette(&self) -> &sift_core::theme::ThemePalette {
        &self.resolved.palette
    }

    #[must_use]
    pub const fn is_dark(&self) -> bool {
        self.resolved.mode.is_dark()
    }
}

const THEME_DATA_KEY: &str = "sift_active_ui_theme";

fn theme_data_id() -> egui::Id {
    egui::Id::new(THEME_DATA_KEY)
}

fn default_dark_ui_theme() -> Arc<UiTheme> {
    static DARK: OnceLock<Arc<UiTheme>> = OnceLock::new();
    Arc::clone(DARK.get_or_init(|| {
        let preset = builtin_theme(DEFAULT_DARK_THEME_ID).expect("default dark preset exists");
        Arc::new(UiTheme::from_resolved(ResolvedTheme::from_builtin(preset)))
    }))
}

fn default_light_ui_theme() -> Arc<UiTheme> {
    static LIGHT: OnceLock<Arc<UiTheme>> = OnceLock::new();
    Arc::clone(LIGHT.get_or_init(|| {
        let preset = builtin_theme(DEFAULT_LIGHT_THEME_ID).expect("default light preset exists");
        Arc::new(UiTheme::from_resolved(ResolvedTheme::from_builtin(preset)))
    }))
}

/// Fetch the active [`UiTheme`] stored in `ctx` (O(1) Arc clone), falling back
/// cleanly to Sift Dark/Light matching `ctx.theme()` in standalone widget tests.
#[must_use]
pub fn current(ctx: &egui::Context) -> Arc<UiTheme> {
    if let Some(theme) = ctx.data(|data| data.get_temp::<Arc<UiTheme>>(theme_data_id())) {
        return theme;
    }
    if ctx.theme() == egui::Theme::Dark {
        default_dark_ui_theme()
    } else {
        default_light_ui_theme()
    }
}

/// Diagnostics and their recovery actions must remain readable even if a hand-edited
/// theme makes its own colors indistinguishable.
pub(super) fn with_recovery_colors<R>(
    ui: &mut egui::Ui,
    content: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let default = if ui.visuals().dark_mode {
        default_dark_ui_theme()
    } else {
        default_light_ui_theme()
    };
    egui::Frame::NONE
        .fill(default.visuals.window_fill())
        .inner_margin(egui::Margin::same(6))
        .show(ui, |ui| {
            *ui.visuals_mut() = default.visuals.clone();
            content(ui)
        })
        .inner
}

/// Per-controller cache that avoids rebuilding `Visuals` / `egui_dock::Style`
/// or touching `egui::Context` on idle frames when nothing changed.
#[derive(Debug, Default)]
pub struct ThemeCache {
    dark: Option<ThemeSlot>,
    light: Option<ThemeSlot>,
    active_key: Option<ThemeKey>,
    #[cfg(test)]
    apply_count: u64,
}

#[derive(Debug)]
struct ThemeSlot {
    id: String,
    custom: Option<CustomTheme>,
    theme: Arc<UiTheme>,
}

fn sync_slot(
    ctx: &egui::Context,
    slot: &mut Option<ThemeSlot>,
    mode: ThemeMode,
    id: &str,
    custom_themes: &[CustomTheme],
) -> Arc<UiTheme> {
    let custom = if builtin_theme(id).is_some() {
        None
    } else {
        custom_themes.iter().find(|theme| theme.id == id)
    };
    if let Some(slot) = slot
        .as_ref()
        .filter(|s| s.id == id && s.custom.as_ref() == custom)
    {
        return Arc::clone(&slot.theme);
    }
    let theme = Arc::new(UiTheme::from_resolved(
        resolve_theme_for_mode(mode, id, custom_themes).theme,
    ));
    ctx.set_visuals_of(
        if mode.is_dark() {
            egui::Theme::Dark
        } else {
            egui::Theme::Light
        },
        theme.visuals.clone(),
    );
    *slot = Some(ThemeSlot {
        id: id.to_owned(),
        custom: custom.cloned(),
        theme: Arc::clone(&theme),
    });
    theme
}

impl ThemeCache {
    /// Synchronize egui's dark/light styles, preference, and active `UiTheme`
    /// with the given configuration (or live reversible Settings preview).
    ///
    /// Returns `(active_theme, changed)` where `changed` is `true` only when a
    /// theme change was applied this frame (so callers can wake detached windows).
    pub fn sync(
        &mut self,
        ctx: &egui::Context,
        preference: ThemePreference,
        dark_id: &str,
        light_id: &str,
        custom_themes: &[CustomTheme],
        preview_mode_override: Option<ThemeMode>,
    ) -> (Arc<UiTheme>, bool) {
        let dark = sync_slot(ctx, &mut self.dark, ThemeMode::Dark, dark_id, custom_themes);
        let light = sync_slot(
            ctx,
            &mut self.light,
            ThemeMode::Light,
            light_id,
            custom_themes,
        );
        let mode = preview_mode_override.unwrap_or_else(|| match preference {
            ThemePreference::System => host_mode(ctx),
            ThemePreference::Dark => ThemeMode::Dark,
            ThemePreference::Light => ThemeMode::Light,
        });
        // Resolve System from root input; detached viewports can have a
        // different or missing host theme when they begin an immediate pass.
        let (pref, active) = if mode.is_dark() {
            (egui::ThemePreference::Dark, dark)
        } else {
            (egui::ThemePreference::Light, light)
        };

        if ctx.options(|opt| opt.theme_preference) != pref {
            ctx.set_theme(pref);
        }
        if self.active_key == Some(active.key) {
            return (active, false);
        }
        ctx.data_mut(|data| data.insert_temp(theme_data_id(), Arc::clone(&active)));
        self.active_key = Some(active.key);
        #[cfg(test)]
        {
            self.apply_count += 1;
        }
        ctx.request_repaint();
        (active, true)
    }

    #[cfg(test)]
    #[must_use]
    pub const fn apply_count(&self) -> u64 {
        self.apply_count
    }
}

pub fn host_mode(ctx: &egui::Context) -> ThemeMode {
    reported_host_mode(ctx).unwrap_or_else(|| mode_from_egui(ctx.options(|o| o.fallback_theme)))
}

pub(crate) fn reported_host_mode(ctx: &egui::Context) -> Option<ThemeMode> {
    ctx.input_for(egui::ViewportId::ROOT, |input| input.raw.system_theme)
        .map(mode_from_egui)
}

fn mode_from_egui(host: egui::Theme) -> ThemeMode {
    if host == egui::Theme::Dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    }
}

/// Build an [`egui::Visuals`] populated entirely from the shared [`sift_core::theme::ThemePalette`].
#[must_use]
pub fn build_visuals(theme: &ResolvedTheme) -> egui::Visuals {
    let p = &theme.palette;
    let mut visuals = if theme.mode.is_dark() {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };

    let border_w = if theme.high_contrast { 1.5 } else { 1.0 };

    visuals.dark_mode = theme.mode.is_dark();
    visuals.override_text_color = Some(rgb(p.text_primary));
    visuals.weak_text_color = Some(rgb(p.text_secondary));
    visuals.panel_fill = rgb(p.bg_canvas);
    visuals.window_fill = rgb(p.bg_modal);
    visuals.window_stroke = Stroke::new(border_w, rgb(p.border_strong));
    visuals.extreme_bg_color = rgb(p.bg_input);
    visuals.faint_bg_color = rgb(p.bg_subtle);
    visuals.code_bg_color = rgb(p.bg_subtle);
    visuals.hyperlink_color = rgb(p.accent);
    visuals.warn_fg_color = rgb(p.warning);
    visuals.error_fg_color = rgb(p.error);

    // Note: egui uses `selection.stroke.color` for BOTH selected text glyphs
    // over `selection.bg_fill` AND focused `TextEdit` outlines over `bg_input`.
    visuals.selection = egui::style::Selection {
        bg_fill: rgb(p.selection_bg),
        stroke: Stroke::new(
            if theme.high_contrast { 1.5 } else { 1.0 },
            rgb(p.selection_fg),
        ),
    };
    visuals.text_cursor.stroke = Stroke::new(2.0, rgb(p.focus_ring));

    // Noninteractive chrome (labels, separators, frames).
    visuals.widgets.noninteractive.bg_fill = rgb(p.bg_surface);
    visuals.widgets.noninteractive.weak_bg_fill = rgb(p.bg_surface);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(border_w, rgb(p.border));
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, rgb(p.text_primary));

    // Inactive interactive controls (buttons, inputs, checkboxes).
    visuals.widgets.inactive.bg_fill = rgb(p.bg_surface);
    visuals.widgets.inactive.weak_bg_fill = rgb(p.bg_surface);
    visuals.widgets.inactive.bg_stroke = Stroke::new(border_w, rgb(p.border));
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, rgb(p.text_primary));

    // Hovered interactive controls.
    visuals.widgets.hovered.bg_fill = rgb(p.bg_subtle);
    visuals.widgets.hovered.weak_bg_fill = rgb(p.bg_subtle);
    visuals.widgets.hovered.bg_stroke = Stroke::new(border_w.max(1.0), rgb(p.border_strong));
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.5, rgb(p.text_primary));

    // Active / pressed controls.
    visuals.widgets.active.bg_fill = rgb(p.bg_subtle);
    visuals.widgets.active.weak_bg_fill = rgb(p.bg_subtle);
    visuals.widgets.active.bg_stroke = Stroke::new(1.5, rgb(p.focus_ring));
    visuals.widgets.active.fg_stroke = Stroke::new(1.5, rgb(p.text_primary));

    // Open menu / combo popup trigger.
    visuals.widgets.open.bg_fill = rgb(p.bg_subtle);
    visuals.widgets.open.weak_bg_fill = rgb(p.bg_subtle);
    visuals.widgets.open.bg_stroke = Stroke::new(border_w, rgb(p.border_strong));
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, rgb(p.text_primary));

    visuals
}

/// Build an [`egui_dock::Style`] derived from the shared theme palette.
#[must_use]
pub fn build_dock_style(theme: &ResolvedTheme, visuals: &egui::Visuals) -> egui_dock::Style {
    let p = &theme.palette;
    let base_style = egui::Style {
        visuals: visuals.clone(),
        ..Default::default()
    };
    let mut dock = egui_dock::Style::from_egui(&base_style);
    let border_w = if theme.high_contrast { 1.5 } else { 1.0 };

    dock.main_surface_border_stroke = Stroke::new(border_w, rgb(p.border));

    dock.tab_bar.bg_fill = rgb(p.bg_tab_bar);
    dock.tab_bar.hline_color = rgb(p.border);

    dock.tab.tab_body.bg_fill = rgb(p.bg_canvas);
    dock.tab.tab_body.stroke = Stroke::new(border_w, rgb(p.border));

    dock.tab.active.bg_fill = rgb(p.bg_canvas);
    dock.tab.active.text_color = rgb(p.text_primary);
    dock.tab.active.outline_color = rgb(p.border_strong);

    dock.tab.focused.bg_fill = rgb(p.bg_canvas);
    dock.tab.focused.text_color = rgb(p.text_primary);
    dock.tab.focused.outline_color = rgb(p.border_strong);

    dock.tab.inactive.bg_fill = rgb(p.bg_tab_bar);
    dock.tab.inactive.text_color = rgb(p.text_secondary);
    dock.tab.inactive.outline_color = rgb(p.border);

    dock.tab.hovered.bg_fill = rgb(p.bg_subtle);
    dock.tab.hovered.text_color = rgb(p.text_primary);
    dock.tab.hovered.outline_color = rgb(p.border_strong);

    dock.tab.active_with_kb_focus = dock.tab.active.clone();
    dock.tab.active_with_kb_focus.outline_color = rgb(p.focus_ring);
    dock.tab.focused_with_kb_focus = dock.tab.focused.clone();
    dock.tab.focused_with_kb_focus.outline_color = rgb(p.focus_ring);
    dock.tab.inactive_with_kb_focus = dock.tab.inactive.clone();
    dock.tab.inactive_with_kb_focus.outline_color = rgb(p.focus_ring);

    dock.separator.color_idle = rgb(p.border);
    dock.separator.color_hovered = rgb(p.border_strong);
    dock.separator.color_dragged = rgb(p.focus_ring);

    dock.buttons.close_tab_color = rgb(p.text_secondary);
    dock.buttons.close_tab_active_color = rgb(p.text_primary);
    dock.buttons.close_tab_bg_fill = rgb(p.bg_subtle);
    dock.buttons.add_tab_color = rgb(p.text_secondary);
    dock.buttons.add_tab_active_color = rgb(p.text_primary);
    dock.buttons.add_tab_bg_fill = rgb(p.bg_subtle);
    dock.buttons.add_tab_border_color = rgb(p.border);

    dock.overlay.selection_color = rgba(p.accent, 64);
    dock.overlay.button_color = rgb(p.text_primary);
    dock.overlay.button_border_stroke = Stroke::new(border_w, rgb(p.border_strong));

    dock
}

/// Configure `egui-toast` so every toast kind renders with our shared semantic
/// theme colors (and live-updates even while already on screen).
#[cfg(not(target_arch = "wasm32"))]
#[must_use]
pub fn configure_toasts(toasts: egui_toast::Toasts) -> egui_toast::Toasts {
    use egui_toast::ToastKind;

    toasts
        .custom_contents(ToastKind::Info, render_themed_toast)
        .custom_contents(ToastKind::Success, render_themed_toast)
        .custom_contents(ToastKind::Warning, render_themed_toast)
        .custom_contents(ToastKind::Error, render_themed_toast)
}

#[cfg(not(target_arch = "wasm32"))]
fn render_themed_toast(ui: &mut egui::Ui, toast: &mut egui_toast::Toast) -> egui::Response {
    use crate::icons::{Icon, icon};
    use egui_toast::ToastKind;

    let ui_theme = current(ui.ctx());
    let p = ui_theme.palette();
    let (status_color, glyph, kind_label) = match toast.kind {
        ToastKind::Success => (rgb(p.success), icon(Icon::Check), "Success"),
        ToastKind::Warning => (rgb(p.warning), icon(Icon::AlertTriangle), "Warning"),
        ToastKind::Error => (rgb(p.error), icon(Icon::AlertCircle), "Error"),
        ToastKind::Info | ToastKind::Custom(_) => (rgb(p.info), icon(Icon::Info), "Info"),
    };

    let border_w = if ui_theme.resolved.high_contrast {
        1.5
    } else {
        1.0
    };
    egui::Frame::NONE
        .fill(rgb(p.bg_modal))
        .stroke(Stroke::new(border_w, rgb(p.border_strong)))
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_max_width(420.0);
            ui.horizontal(|ui| {
                if toast.options.show_icon {
                    ui.label(
                        egui::RichText::new(format!("{glyph} {kind_label}")).color(status_color),
                    );
                }
                ui.label(
                    egui::RichText::new(toast.text.text().to_owned()).color(rgb(p.text_primary)),
                );
                if ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new(icon(Icon::X)).color(rgb(p.text_secondary)),
                        )
                        .frame(false),
                    )
                    .on_hover_text("Dismiss")
                    .clicked()
                {
                    toast.close();
                }
            });
            if toast.options.show_progress {
                let progress = toast.options.progress().clamp(0.0, 1.0);
                let (rect, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 2.5),
                    egui::Sense::hover(),
                );
                ui.painter().rect_filled(rect, 1.0, rgb(p.bg_subtle));
                #[allow(clippy::cast_possible_truncation)]
                let width = rect.width() * progress as f32;
                let fill_rect =
                    egui::Rect::from_min_size(rect.min, egui::vec2(width, rect.height()));
                ui.painter().rect_filled(fill_rect, 1.0, status_color);
            }
        })
        .response
}

#[cfg(test)]
mod tests {
    use super::*;
    use sift_core::theme::BUILTIN_THEMES;

    #[test]
    fn selected_text_and_prod_badge_use_the_audited_colors_in_painted_meshes() {
        use egui::epaint::Primitive;
        use egui::text::CCursor;
        use egui::text_selection::CCursorRange;
        use sift_core::config::ProfileEnvironment;
        use sift_core::theme::contrast_ratio;

        for preset in &BUILTIN_THEMES {
            let ctx = egui::Context::default();
            let mut cache = ThemeCache::default();
            cache.sync(
                &ctx,
                ThemePreference::System,
                if preset.mode.is_dark() {
                    preset.id
                } else {
                    DEFAULT_DARK_THEME_ID
                },
                if preset.mode.is_dark() {
                    DEFAULT_LIGHT_THEME_ID
                } else {
                    preset.id
                },
                &[],
                Some(preset.mode),
            );
            let id = egui::Id::new("selection-contrast");
            let mut state = egui::widgets::text_edit::TextEditState::default();
            state
                .cursor
                .set_char_range(Some(CCursorRange::two(CCursor::new(0), CCursor::new(6))));
            state.store(&ctx, id);
            ctx.memory_mut(|memory| memory.request_focus(id));
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let mut text = "Select";
                ui.add(egui::TextEdit::singleline(&mut text).id(id));
                super::super::environment_badge::badge(ui, Some(ProfileEnvironment::Prod));
            });
            let meshes = ctx.tessellate(output.shapes, output.pixels_per_point);
            let contains = |color| {
                meshes.iter().any(|primitive| match &primitive.primitive {
                    Primitive::Mesh(mesh) => mesh.vertices.iter().any(|v| v.color == rgb(color)),
                    Primitive::Callback(_) => false,
                })
            };
            let p = preset.palette;
            assert!(
                contains(p.selection_fg) && contains(p.selection_bg),
                "{} selection",
                preset.name
            );
            assert!(
                contains(p.badge_prod_fg) && contains(p.badge_prod_bg),
                "{} Prod badge",
                preset.name
            );
            assert!(contrast_ratio(p.badge_prod_fg, p.badge_prod_bg) >= 7.0);
            assert!(
                contrast_ratio(p.selection_fg, p.selection_bg)
                    >= if preset.high_contrast { 7.0 } else { 4.5 }
            );
        }
    }

    #[test]
    fn theme_cache_does_zero_redundant_work_on_repeated_idle_frames_and_invalidates_same_polarity()
    {
        let ctx = egui::Context::default();
        let mut cache = ThemeCache::default();

        // First sync applies Sift Dark.
        let (first, changed) = cache.sync(
            &ctx,
            ThemePreference::Dark,
            "sift-dark",
            "sift-light",
            &[],
            None,
        );
        assert!(changed);
        assert_eq!(first.resolved.id, "sift-dark");
        assert_eq!(cache.apply_count(), 1);

        // Repeated idle frames with identical settings do zero re-applies.
        for _ in 0..10 {
            let (again, changed) = cache.sync(
                &ctx,
                ThemePreference::Dark,
                "sift-dark",
                "sift-light",
                &[],
                None,
            );
            assert!(!changed);
            assert_eq!(again.key, first.key);
        }
        assert_eq!(cache.apply_count(), 1);

        // Switching to another DARK preset (same polarity!) immediately changes ThemeKey and applies.
        let (dracula, changed) = cache.sync(
            &ctx,
            ThemePreference::Dark,
            "dracula",
            "sift-light",
            &[],
            None,
        );
        assert!(changed);
        assert_eq!(dracula.resolved.id, "dracula");
        assert!(dracula.is_dark());
        assert_ne!(dracula.key, first.key);
        assert_eq!(cache.apply_count(), 2);
        assert_eq!(current(&ctx).key, dracula.key);
        assert_eq!(
            ctx.style_of(egui::Theme::Dark).visuals.panel_fill,
            rgb(dracula.palette().bg_canvas)
        );
    }

    #[test]
    fn all_fourteen_presets_build_coherent_visuals_and_dock_styles() {
        for preset in &BUILTIN_THEMES {
            let ui_theme = UiTheme::from_resolved(ResolvedTheme::from_builtin(preset));
            assert_eq!(ui_theme.visuals.dark_mode, preset.mode.is_dark());
            assert_eq!(ui_theme.visuals.panel_fill, rgb(preset.palette.bg_canvas));
            assert_eq!(
                ui_theme.visuals.weak_text_color,
                Some(rgb(preset.palette.text_secondary))
            );
            assert_eq!(
                ui_theme.dock_style.tab_bar.bg_fill,
                rgb(preset.palette.bg_tab_bar)
            );
            assert_eq!(
                ui_theme.dock_style.tab.active.text_color,
                rgb(preset.palette.text_primary)
            );
            assert_eq!(
                ui_theme.dock_style.tab.focused_with_kb_focus.outline_color,
                rgb(preset.palette.focus_ring)
            );
        }
    }
}
