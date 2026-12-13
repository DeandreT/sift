use super::*;
use crate::ui::settings_dialog::{SETTINGS_SHORTCUT, theme_icon};
use sift_core::config::RetryConfig;
use sift_core::secrets::KeyringStore;

pub(super) struct TempConfigDir {
    dir: PathBuf,
    pub(super) path: PathBuf,
}

impl TempConfigDir {
    pub(super) fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("sift-ui-settings-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp config dir");
        let path = dir.join("config.toml");
        Self { dir, path }
    }
}

impl Drop for TempConfigDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn press_shortcut(ui: &mut Desktop, shortcut: egui::KeyboardShortcut) {
    for pressed in [true, false] {
        ui.frame(vec![InputEvent::Key {
            key: shortcut.logical_key,
            physical_key: Some(shortcut.logical_key),
            pressed,
            repeat: false,
            modifiers: shortcut.modifiers,
        }]);
    }
    ui.idle();
}

fn press_key(ui: &mut Desktop, key: Key) {
    for pressed in [true, false] {
        ui.frame(vec![InputEvent::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        }]);
    }
    ui.idle();
}

fn open_settings_via_file_menu(ui: &mut Desktop) {
    let shortcut = ui.ctx.format_shortcut(&SETTINGS_SHORTCUT);
    ui.button("File");
    ui.button(&format!("Settings… {shortcut}"));
}

#[test]
fn settings_dialog_validates_persists_to_config_and_applies_live() {
    let temp = TempConfigDir::new();
    let mut initial = AppConfig::default();
    let saved_profile = NamespaceProfile::new_connection_string("prod-orders".into());
    initial.upsert_profile(saved_profile.clone());
    initial.save_to(&temp.path).expect("seed config.toml");

    let fallback_store = Box::new(EphemeralStore::with_fallback(
        "Secret Service",
        "D-Bus session unavailable",
    ));
    let mut ui = Desktop::with_options(initial, fallback_store, Some(temp.path.clone()));

    // Customize West's fetch_count so we can prove saving default peek_batch
    // updates untouched East while preserving explicit per-tab overrides.
    ui.app.tab_state(&scoped_queue(SECOND)).main.fetch_count = 37;
    assert_eq!(ui.app.tab_state(&scoped_queue(FIRST)).main.fetch_count, 100);

    // Open File -> Settings… and inspect read-only secret store fallback diagnostics.
    open_settings_via_file_menu(&mut ui);
    assert!(ui.app.settings_dialog.is_some());
    assert!(ui.node(Role::Label, "in-memory (session only)").is_some());
    assert!(ui.nodes.iter().any(|node| {
        node.role() == Role::Label
            && node
                .value()
                .is_some_and(|v| v.contains("Keyring fallback") && v.contains("Secret Service"))
    }));
    assert!(ui.nodes.iter().any(|node| {
        node.role() == Role::Label
            && node
                .value()
                .is_some_and(|v| v.contains("D-Bus session unavailable"))
    }));

    // Ctrl+K must not open over the blocking Settings modal.
    press_shortcut(&mut ui, COMMAND_PALETTE_SHORTCUT);
    assert!(!ui.app.command_palette.is_open());
    assert!(ui.app.settings_dialog.is_some());

    // Out-of-bounds peek_batch fails inline without writing config.toml.
    let save_label = format!("{} Save", icon(Icon::Save));
    ui.type_confirmation("100", "0");
    ui.button(&save_label);
    assert!(ui.app.settings_dialog.is_some());
    assert!(ui.nodes.iter().any(|node| {
        node.role() == Role::Label
            && node
                .value()
                .is_some_and(|v| v.contains("Default peek batch must be between"))
    }));
    assert_eq!(
        AppConfig::load_from(&temp.path)
            .expect("config untouched")
            .ui
            .peek_batch,
        100
    );
    ui.assert_no_commands();

    // Out-of-bounds retry backoff fails inline too.
    ui.type_confirmation("100", "250");
    ui.type_confirmation("3", "5");
    ui.type_confirmation("500", "10");
    ui.button(&save_label);
    assert!(ui.app.settings_dialog.is_some());
    assert!(ui.nodes.iter().any(|node| {
        node.role() == Role::Label
            && node
                .value()
                .is_some_and(|v| v.contains("Retry backoff must be between"))
    }));
    ui.assert_no_commands();

    // Enter valid retry backoff, disable typed-name delete confirmation, and save.
    ui.type_confirmation("500", "750");
    ui.click(
        Role::CheckBox,
        "Require typing the entity name to confirm deletes and purges",
    );
    ui.button(&save_label);
    assert!(ui.app.settings_dialog.is_none());

    // Verify immediate disk persistence (preserving saved profiles).
    let persisted = AppConfig::load_from(&temp.path).expect("reload saved config");
    assert_eq!(persisted.ui.peek_batch, 250);
    assert!(!persisted.ui.confirm_delete_typed_name);
    assert_eq!(
        persisted.retry,
        RetryConfig {
            count: 5,
            backoff_ms: 750,
        }
    );
    assert_eq!(persisted.profiles, vec![saved_profile]);

    // Verify live backend retry update command was dispatched.
    assert!(matches!(
        ui.one_command(),
        Command::UpdateRetryConfig(RetryConfig {
            count: 5,
            backoff_ms: 750
        })
    ));

    // Verify live peek_batch update: untouched East moved to 250; customized West stayed at 37.
    assert_eq!(ui.app.tab_state(&scoped_queue(FIRST)).main.fetch_count, 250);
    assert_eq!(ui.app.tab_state(&scoped_queue(SECOND)).main.fetch_count, 37);

    // Verify confirm_delete_typed_name took effect live without restarting:
    // Purge button in confirmation modal is immediately enabled without typing queue name.
    ui.button("Messages");
    ui.button(&format!("{} Purge", icon(Icon::Trash2)));
    assert!(ui.app.confirm.is_some());
    ui.assert_confirm_enabled(true);
}

#[test]
fn settings_dialog_displays_persistent_keyring_backend_status() {
    let mut ui = Desktop::with_options(AppConfig::default(), Box::new(KeyringStore), None);
    press_shortcut(&mut ui, SETTINGS_SHORTCUT);
    assert!(ui.app.settings_dialog.is_some());
    assert!(ui.node(Role::Label, KeyringStore.backend_name()).is_some());
    assert!(ui.nodes.iter().any(|node| {
        node.role() == Role::Label
            && node
                .value()
                .is_some_and(|v| v.contains("Persistent across sessions"))
    }));
}

#[test]
fn appearance_preview_is_reversible_and_only_save_commits_the_system_pair() {
    let temp = TempConfigDir::new();
    AppConfig::default()
        .save_to(&temp.path)
        .expect("seed config.toml");

    let mut ui = Desktop::with_options(
        AppConfig::default(),
        Box::<EphemeralStore>::default(),
        Some(temp.path.clone()),
    );
    let active = |ui: &Desktop| theme::current(&ui.ctx).resolved.id.clone();
    let persisted = || AppConfig::load_from(&temp.path).unwrap().ui;
    assert_eq!(active(&ui), "sift-dark");
    open_settings_via_file_menu(&mut ui);
    assert!(
        ui.node(
            Role::Label,
            "Host preference unavailable · System fallback: Dark · Preview: Dark",
        )
        .is_some()
    );
    ui.button(&format!(
        "{} Light",
        icon(theme_icon(ThemePreference::Light))
    ));
    assert_eq!(active(&ui), "sift-light");
    assert_eq!(persisted().theme, ThemePreference::System);
    ui.button("Cancel");
    assert!(ui.app.settings_dialog.is_none());
    assert_eq!(active(&ui), "sift-dark");

    ui.button("View");
    ui.button("Theme ⏵");
    ui.click(
        Role::RadioButton,
        &format!("{} Light", icon(theme_icon(ThemePreference::Light))),
    );
    assert_eq!(active(&ui), "sift-light");
    press_key(&mut ui, Key::Escape);
    assert_eq!(active(&ui), "sift-dark");

    // The preset is discoverable by keyboard without changing System.
    press_shortcut(&mut ui, COMMAND_PALETTE_SHORTCUT);
    assert!(
        ui.nodes
            .iter()
            .all(|n| !control_text(n).is_some_and(|label| label.starts_with("Theme:")))
    );
    ui.frame(vec![InputEvent::Text("theme dracula".to_owned())]);
    ui.idle();
    press_key(&mut ui, Key::Enter);
    assert!(!ui.app.command_palette.is_open());
    assert_eq!(active(&ui), "dracula");
    assert_eq!(persisted().dark_theme, "sift-dark");
    let save = format!("{} Save", icon(Icon::Save));
    ui.button(&save);
    assert_eq!(persisted().dark_theme, "dracula");

    ui.system_theme = Some(egui::Theme::Dark);
    ui.idle();
    let saved_pair = std::fs::read(&temp.path).unwrap();
    let preview_light = |ui: &mut Desktop| {
        press_shortcut(ui, COMMAND_PALETTE_SHORTCUT);
        ui.frame(vec![InputEvent::Text("theme catppuccin latte".to_owned())]);
        ui.idle();
        press_key(ui, Key::Enter);
        assert_eq!(active(ui), "catppuccin-latte");
        assert!(
            ui.node(Role::Label, "Host: Dark · Preview: Light")
                .is_some()
        );
        assert!(
            ui.node(
                Role::Label,
                "Light preset — saved: Sift Light; draft: Catppuccin Latte",
            )
            .is_some()
        );
        assert_eq!(std::fs::read(&temp.path).unwrap(), saved_pair);
    };
    preview_light(&mut ui);
    ui.button("Cancel");
    assert_eq!(active(&ui), "dracula");
    assert_eq!(std::fs::read(&temp.path).unwrap(), saved_pair);
    preview_light(&mut ui);
    ui.button(&save);
    assert_eq!(active(&ui), "dracula");
    assert_eq!(persisted().theme, ThemePreference::System);
    assert_eq!(persisted().dark_theme, "dracula");
    assert_eq!(persisted().light_theme, "catppuccin-latte");
    ui.system_theme = Some(egui::Theme::Light);
    ui.idle();
    assert_eq!(active(&ui), "catppuccin-latte");
    ui.system_theme = Some(egui::Theme::Dark);
    ui.idle();
    assert_eq!(active(&ui), "dracula");

    open_settings_via_file_menu(&mut ui);
    ui.button("Reset defaults");
    assert_eq!(active(&ui), "sift-dark");
    ui.button("Cancel");
    assert_eq!(active(&ui), "dracula");
    let restarted = Desktop::with_options(
        AppConfig::load_from(&temp.path).unwrap(),
        Box::<EphemeralStore>::default(),
        Some(temp.path.clone()),
    );
    assert_eq!(active(&restarted), "dracula");
}

#[test]
fn system_preview_labels_pending_slot_and_preserves_a_saved_custom_theme() {
    use sift_core::theme::{CustomTheme, ThemeMode, builtin_theme};

    let temp = TempConfigDir::new();
    let custom = CustomTheme {
        id: "legacy-day".to_owned(),
        name: "Legacy Day".to_owned(),
        mode: ThemeMode::Light,
        palette: builtin_theme("sift-light").unwrap().palette,
    };
    let mut initial = AppConfig::default();
    initial.ui.light_theme.clone_from(&custom.id);
    initial.custom_themes.push(custom);
    initial.save_to(&temp.path).unwrap();
    let original = std::fs::read(&temp.path).unwrap();
    let mut ui = Desktop::with_options(
        AppConfig::load_from(&temp.path).unwrap(),
        Box::<EphemeralStore>::default(),
        Some(temp.path.clone()),
    );
    ui.system_theme = Some(egui::Theme::Light);
    ui.idle();
    assert_eq!(theme::current(&ui.ctx).resolved.id, "legacy-day");

    let preview_dark = |ui: &mut Desktop| {
        press_shortcut(ui, COMMAND_PALETTE_SHORTCUT);
        ui.frame(vec![InputEvent::Text("theme dracula".to_owned())]);
        ui.idle();
        press_key(ui, Key::Enter);
    };
    preview_dark(&mut ui);
    assert_eq!(theme::current(&ui.ctx).resolved.id, "dracula");
    assert!(ui.node(Role::Label, "Unsaved preview").is_some());
    assert!(
        ui.node(Role::Label, "Host: Light · Preview: Dark")
            .is_some()
    );
    let change = "Dark preset — saved: Sift Dark; draft: Dracula";
    assert!(ui.node(Role::Label, change).is_some());
    assert!(!ui.nodes.iter().any(|node| {
        node.role() == Role::Label
            && node
                .value()
                .is_some_and(|value| value.starts_with("Light preset — saved:"))
    }));
    ui.button("Preview host mode");
    assert!(
        ui.node(Role::Label, "Host: Light · Preview: Light")
            .is_some()
    );
    assert!(ui.node(Role::Label, change).is_some());
    assert_eq!(theme::current(&ui.ctx).resolved.id, "legacy-day");
    press_key(&mut ui, Key::Escape);
    assert!(ui.app.settings_dialog.is_none());
    assert_eq!(std::fs::read(&temp.path).unwrap(), original);

    preview_dark(&mut ui);
    ui.button(&format!("{} Save", icon(Icon::Save)));
    let saved = AppConfig::load_from(&temp.path).unwrap();
    assert_eq!(saved.ui.theme, ThemePreference::System);
    assert_eq!(saved.ui.dark_theme, "dracula");
    assert_eq!(saved.ui.light_theme, "legacy-day");
    assert_eq!(saved.custom_themes, initial.custom_themes);
    assert_eq!(theme::current(&ui.ctx).resolved.id, "legacy-day");
    ui.system_theme = Some(egui::Theme::Dark);
    ui.idle();
    assert_eq!(theme::current(&ui.ctx).resolved.id, "dracula");

    open_settings_via_file_menu(&mut ui);
    let revised = CustomTheme {
        name: "Revised Night".to_owned(),
        mode: ThemeMode::Dark,
        palette: builtin_theme("sift-dark").unwrap().palette,
        ..saved.custom_themes[0].clone()
    };
    ui.app
        .settings_dialog
        .as_mut()
        .unwrap()
        .stage_import(revised)
        .unwrap();
    ui.idle();
    assert!(
        ui.node(
            Role::Label,
            "Light preset — saved: Legacy Day; draft: legacy-day unavailable (using Sift Light) (replacement)",
        )
        .is_some()
    );
    assert_eq!(
        AppConfig::load_from(&temp.path).unwrap().custom_themes,
        saved.custom_themes
    );
    ui.button("Cancel");
    assert_eq!(
        AppConfig::load_from(&temp.path).unwrap().custom_themes,
        saved.custom_themes
    );
}

#[test]
fn resetting_an_unavailable_saved_preset_names_the_retained_id() {
    let mut config = AppConfig::default();
    config.ui.dark_theme = "retired-dark".to_owned();
    let mut ui = Desktop::with_options(config, Box::<EphemeralStore>::default(), None);
    ui.system_theme = Some(egui::Theme::Dark);
    ui.idle();
    open_settings_via_file_menu(&mut ui);
    let reset = ui
        .node(Role::Button, "Reset defaults")
        .unwrap()
        .bounds()
        .unwrap();
    assert!(
        reset.y1 <= 900.0,
        "Reset must be fully on screen: {reset:?}"
    );
    ui.button("Reset defaults");
    assert_eq!(
        ui.app
            .settings_dialog
            .as_ref()
            .unwrap()
            .appearance
            .choices
            .dark_theme,
        "sift-dark",
    );
    let labels: Vec<_> = ui
        .nodes
        .iter()
        .filter(|node| node.role() == Role::Label)
        .filter_map(control_text)
        .filter(|label| label.starts_with("Dark preset"))
        .collect();
    assert!(
        labels.contains(
            &"Dark preset — saved: retired-dark unavailable (using Sift Dark); draft: Sift Dark"
        ),
        "rendered preset labels: {labels:?}",
    );
    ui.button("Cancel");
    assert_eq!(ui.app.config.ui.dark_theme, "retired-dark");
}

#[test]
fn detached_entity_repaints_its_canvas_during_preview_and_cancel() {
    let mut ui = Desktop::new();
    let scoped = scoped_queue(FIRST);
    ui.button(&format!("{} Pop out", icon(Icon::ExternalLink)));
    assert!(ui.app.popped_out.contains(&scoped));

    let detached = SiftApp::entity_viewport_id(&scoped);
    let backgrounds = Arc::new(std::sync::Mutex::new(Vec::new()));
    let painted = Arc::clone(&backgrounds);
    ui.ctx.set_embed_viewports(false);
    egui::Context::set_immediate_viewport_renderer(move |ctx, mut viewport| {
        let size = egui::vec2(900.0, 640.0);
        let mut input = egui::RawInput {
            viewport_id: viewport.ids.this,
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, size)),
            ..egui::RawInput::default()
        };
        input.viewports.insert(
            viewport.ids.this,
            egui::ViewportInfo {
                parent: Some(viewport.ids.parent),
                ..egui::ViewportInfo::default()
            },
        );
        let output = ctx.run_ui(input, |ui| (viewport.viewport_ui_cb)(ui));
        for shape in output.shapes {
            if let egui::Shape::Rect(rect) = shape.shape
                && rect.rect.size() == size
            {
                painted.lock().unwrap().push(rect.fill);
            }
        }
    });
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    ui.ctx.set_request_repaint_callback(move |info| {
        captured.lock().unwrap().push(info.viewport_id);
    });
    press_shortcut(&mut ui, COMMAND_PALETTE_SHORTCUT);
    ui.frame(vec![InputEvent::Text(
        "theme high contrast light".to_owned(),
    )]);
    ui.idle();
    press_key(&mut ui, Key::Enter);
    let preview = theme::current(&ui.ctx);
    assert_eq!(preview.resolved.id, "high-contrast-light");
    assert_eq!(
        backgrounds.lock().unwrap().last(),
        Some(&preview.visuals.panel_fill)
    );
    assert!(ui.app.popped_out.contains(&scoped));
    assert!(requests.lock().unwrap().contains(&detached));
    press_key(&mut ui, Key::Escape);
    let restored = theme::current(&ui.ctx);
    assert_eq!(restored.resolved.id, "sift-dark");
    assert_eq!(
        backgrounds.lock().unwrap().last(),
        Some(&restored.visuals.panel_fill)
    );
}
