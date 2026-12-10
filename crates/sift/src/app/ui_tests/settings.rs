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
fn live_theme_switcher_updates_visuals_and_persists_across_all_three_surfaces() {
    let temp = TempConfigDir::new();
    AppConfig::default()
        .save_to(&temp.path)
        .expect("seed config.toml");

    let mut ui = Desktop::with_options(
        AppConfig::default(),
        Box::<EphemeralStore>::default(),
        Some(temp.path.clone()),
    );
    assert_eq!(ui.app.config.ui.theme, ThemePreference::System);
    assert_eq!(
        ui.ctx.options(|o| o.theme_preference),
        egui::ThemePreference::System
    );

    // 1. Switch to Light live from File -> Settings…
    open_settings_via_file_menu(&mut ui);
    ui.button(&format!(
        "{} Light",
        icon(theme_icon(ThemePreference::Light))
    ));
    assert_eq!(ui.app.config.ui.theme, ThemePreference::Light);
    assert_eq!(
        ui.ctx.options(|o| o.theme_preference),
        egui::ThemePreference::Light
    );
    assert_eq!(ui.ctx.theme(), egui::Theme::Light);
    assert_eq!(
        AppConfig::load_from(&temp.path)
            .expect("reload after Settings switch")
            .ui
            .theme,
        ThemePreference::Light
    );
    ui.button("Close");
    assert!(ui.app.settings_dialog.is_none());

    // 2. Switch to Dark live from View -> Theme submenu
    ui.button("View");
    ui.button("Theme ⏵");
    ui.click(
        Role::RadioButton,
        &format!("{} Dark", icon(theme_icon(ThemePreference::Dark))),
    );
    assert_eq!(ui.app.config.ui.theme, ThemePreference::Dark);
    assert_eq!(
        ui.ctx.options(|o| o.theme_preference),
        egui::ThemePreference::Dark
    );
    assert_eq!(ui.ctx.theme(), egui::Theme::Dark);
    assert_eq!(
        AppConfig::load_from(&temp.path)
            .expect("reload after View -> Theme switch")
            .ui
            .theme,
        ThemePreference::Dark
    );

    // 3. Switch back to System live via Ctrl+K Command Palette
    press_shortcut(&mut ui, COMMAND_PALETTE_SHORTCUT);
    assert!(ui.app.command_palette.is_open());
    ui.frame(vec![InputEvent::Text("theme system".to_owned())]);
    ui.idle();
    press_key(&mut ui, Key::Enter);
    assert!(!ui.app.command_palette.is_open());
    assert_eq!(ui.app.config.ui.theme, ThemePreference::System);
    assert_eq!(
        ui.ctx.options(|o| o.theme_preference),
        egui::ThemePreference::System
    );
    assert_eq!(
        AppConfig::load_from(&temp.path)
            .expect("reload after Ctrl+K theme switch")
            .ui
            .theme,
        ThemePreference::System
    );

    // 4. Reset defaults stays staged until Save: Close discards the reset without changing persisted theme.
    open_settings_via_file_menu(&mut ui);
    ui.button(&format!(
        "{} Light",
        icon(theme_icon(ThemePreference::Light))
    ));
    assert_eq!(ui.app.config.ui.theme, ThemePreference::Light);
    ui.button("Reset defaults");
    ui.button("Close");
    assert_eq!(ui.app.config.ui.theme, ThemePreference::Light);
    assert_eq!(
        AppConfig::load_from(&temp.path)
            .expect("Close keeps persisted Light theme after Reset defaults")
            .ui
            .theme,
        ThemePreference::Light
    );

    // 5. Open Settings via Ctrl+K Command Palette
    press_shortcut(&mut ui, COMMAND_PALETTE_SHORTCUT);
    assert!(ui.app.command_palette.is_open());
    ui.frame(vec![InputEvent::Text("open settings".to_owned())]);
    ui.idle();
    press_key(&mut ui, Key::Enter);
    assert!(ui.app.settings_dialog.is_some());
}
