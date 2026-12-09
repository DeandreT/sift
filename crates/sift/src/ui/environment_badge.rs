//! Shared environment marker that remains legible in both egui palettes.

use egui::{Color32, TextFormat, WidgetText, text::LayoutJob};
use sift_core::config::ProfileEnvironment;

pub(super) fn badge(ui: &mut egui::Ui, environment: Option<ProfileEnvironment>) {
    if let Some(environment) = environment {
        ui.label(with_badge("", environment, ui.visuals().dark_mode));
    }
}

/// Prefix a title so narrow trees and tab strips keep the marker visible.
pub(super) fn with_badge(
    title: &str,
    environment: ProfileEnvironment,
    dark_mode: bool,
) -> WidgetText {
    let (ink, fill) = match (dark_mode, environment) {
        (true, ProfileEnvironment::Prod) => ([255, 199, 201], [102, 39, 48]),
        (false, ProfileEnvironment::Prod) => ([122, 24, 37], [255, 218, 221]),
        (true, ProfileEnvironment::Staging) => ([255, 221, 153], [94, 64, 26]),
        (false, ProfileEnvironment::Staging) => ([105, 62, 11], [255, 233, 181]),
        (true, ProfileEnvironment::Dev) => ([166, 229, 220], [26, 78, 75]),
        (false, ProfileEnvironment::Dev) => ([14, 86, 80], [200, 239, 232]),
    };
    let mut text = LayoutJob::default();
    text.append(
        &format!(" {} ", environment.label()),
        0.0,
        TextFormat {
            color: Color32::from_rgb(ink[0], ink[1], ink[2]),
            background: Color32::from_rgb(fill[0], fill[1], fill[2]),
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
