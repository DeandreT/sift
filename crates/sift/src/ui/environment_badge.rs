//! Shared environment marker sourced from the active theme palette so
//! Prod (>=7:1), Staging, and Dev badges stay legible across every preset.

use egui::{Color32, TextFormat, WidgetText, text::LayoutJob};
use sift_core::config::ProfileEnvironment;
use sift_core::theme::ThemePalette;

use crate::ui::theme::{self, UiTheme, rgb};

pub(super) fn badge(ui: &mut egui::Ui, environment: Option<ProfileEnvironment>) {
    if let Some(environment) = environment {
        let active = theme::current(ui.ctx());
        ui.label(with_badge_for_theme("", environment, &active));
    }
}

/// Prefix a title with the environment badge using an explicit [`UiTheme`].
pub(super) fn with_badge_for_theme(
    title: &str,
    environment: ProfileEnvironment,
    ui_theme: &UiTheme,
) -> WidgetText {
    with_badge_for_palette(title, environment, ui_theme.palette())
}

/// Prefix a title with the environment badge using an explicit [`ThemePalette`].
pub(super) fn with_badge_for_palette(
    title: &str,
    environment: ProfileEnvironment,
    palette: &ThemePalette,
) -> WidgetText {
    let (ink, fill) = match environment {
        ProfileEnvironment::Prod => (palette.badge_prod_fg, palette.badge_prod_bg),
        ProfileEnvironment::Staging => (palette.badge_staging_fg, palette.badge_staging_bg),
        ProfileEnvironment::Dev => (palette.badge_dev_fg, palette.badge_dev_bg),
    };
    let mut text = LayoutJob::default();
    text.append(
        &format!(" {} ", environment.label()),
        0.0,
        TextFormat {
            color: rgb(ink),
            background: rgb(fill),
            ..TextFormat::default()
        },
    );
    if !title.is_empty() {
        text.append(
            title,
            5.0,
            TextFormat {
                color: Color32::PLACEHOLDER,
                ..TextFormat::default()
            },
        );
    }
    text.into()
}
