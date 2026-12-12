use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sift_core::AppConfig;
use sift_core::config::{ConfigError, RetryConfig, ThemePreference, UiConfig};
use sift_core::theme::{
    CustomTheme, MAX_THEME_FILE_BYTES, ThemeFile, ThemeMode, audit_palette, find_theme,
    parse_custom_theme_json, resolve_theme_for_mode, upsert_custom_theme,
};

use crate::output::{ErrorKind, Failure};

const SETTINGS_FORMAT: &str = "sift-settings";
const SETTINGS_VERSION: u32 = 1;
const SETTINGS_FILE_LIMIT: usize = 256 * 1024;

#[derive(Debug, Subcommand)]
pub enum Settings {
    /// Show the saved Settings and Appearance preferences.
    Get,
    /// Preview or apply specific preference changes.
    Set(Set),
    /// Preview or import a settings document or a desktop theme JSON file.
    Import {
        /// Input file, or '-' to read from stdin.
        #[arg(long)]
        file: PathBuf,
        /// Read the desktop's single-theme format.
        #[arg(long)]
        theme: bool,
        #[arg(long)]
        apply: bool,
    },
    /// Export preferences, or export an explicit Light or Dark theme slot.
    Export {
        /// Show the document in the result when no path is supplied.
        #[arg(long)]
        file: Option<PathBuf>,
        /// Export the selected slot in the desktop's single-theme format.
        #[arg(long, value_enum)]
        theme: Option<Slot>,
        /// Create the named file. Existing files are never overwritten.
        #[arg(long, requires = "file")]
        apply: bool,
    },
    /// Preview or reset editable settings, retaining installed custom themes.
    Reset {
        #[arg(long)]
        apply: bool,
    },
}

impl Settings {
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Get => "settings.get",
            Self::Set(_) => "settings.set",
            Self::Import { .. } => "settings.import",
            Self::Export { .. } => "settings.export",
            Self::Reset { .. } => "settings.reset",
        }
    }
}

#[derive(Debug, Args)]
pub struct Set {
    #[arg(long)]
    peek_batch: Option<u32>,
    #[arg(long)]
    confirm_delete_typed_name: Option<bool>,
    #[arg(long)]
    retry_count: Option<u32>,
    #[arg(long)]
    retry_backoff_ms: Option<u64>,
    #[arg(long, value_enum)]
    theme: Option<Mode>,
    #[arg(long)]
    dark_theme: Option<String>,
    #[arg(long)]
    light_theme: Option<String>,
    #[arg(long)]
    apply: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Mode {
    System,
    Dark,
    Light,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Slot {
    Dark,
    Light,
}

// Unlike a desktop config, a versioned export is a complete snapshot. Never
// turn a misspelled or omitted preference into an implicit reset on import.
#[derive(Deserialize, Serialize)]
#[serde(remote = "UiConfig", deny_unknown_fields)]
struct UiDocument {
    theme: ThemePreference,
    dark_theme: String,
    light_theme: String,
    peek_batch: u32,
    confirm_delete_typed_name: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(remote = "RetryConfig", deny_unknown_fields)]
struct RetryDocument {
    count: u32,
    backoff_ms: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Document {
    format: String,
    version: u32,
    #[serde(with = "UiDocument")]
    ui: UiConfig,
    #[serde(with = "RetryDocument")]
    retry: RetryConfig,
    custom_themes: Vec<CustomTheme>,
}

impl From<&AppConfig> for Document {
    fn from(config: &AppConfig) -> Self {
        Self {
            format: SETTINGS_FORMAT.to_owned(),
            version: SETTINGS_VERSION,
            ui: config.ui.clone(),
            retry: config.retry,
            custom_themes: config.custom_themes.clone(),
        }
    }
}

pub fn run(command: Settings) -> Result<Vec<Value>, Failure> {
    let item = match command {
        Settings::Get => settings_value(&load()?),
        Settings::Set(set) => edit(set.apply, |config| set.update(config))?,
        Settings::Reset { apply } => edit(apply, |config| {
            config.ui = UiConfig::default();
            config.retry = RetryConfig::default();
            Ok(())
        })?,
        Settings::Import { file, theme, apply } => {
            if theme {
                let bytes = read_input(&file, MAX_THEME_FILE_BYTES)?;
                let theme = parse_custom_theme_json(&bytes).map_err(|_| invalid_theme())?;
                edit(apply, |config| import_theme(config, theme))?
            } else {
                let bytes = read_input(&file, SETTINGS_FILE_LIMIT)?;
                let document = serde_json::from_slice::<Document>(&bytes)
                    .map_err(|_| invalid_settings_document())?;
                edit(apply, |config| import_settings(config, document))?
            }
        }
        Settings::Export { file, theme, apply } => export(file.as_deref(), theme, apply)?,
    };
    Ok(vec![item])
}

fn settings_value(config: &AppConfig) -> Value {
    json!(Document::from(config))
}

impl Set {
    fn update(self, config: &mut AppConfig) -> Result<(), Failure> {
        if self.peek_batch.is_none()
            && self.confirm_delete_typed_name.is_none()
            && self.retry_count.is_none()
            && self.retry_backoff_ms.is_none()
            && self.theme.is_none()
            && self.dark_theme.is_none()
            && self.light_theme.is_none()
        {
            return Err(Failure::new(
                ErrorKind::InvalidInput,
                "Specify at least one setting to change.",
            ));
        }
        if let Some(peek_batch) = self.peek_batch {
            config.ui.peek_batch = peek_batch;
        }
        if let Some(confirm) = self.confirm_delete_typed_name {
            config.ui.confirm_delete_typed_name = confirm;
        }
        if let Some(count) = self.retry_count {
            config.retry.count = count;
        }
        if let Some(backoff_ms) = self.retry_backoff_ms {
            config.retry.backoff_ms = backoff_ms;
        }
        if let Some(mode) = self.theme {
            config.ui.theme = match mode {
                Mode::System => ThemePreference::System,
                Mode::Dark => ThemePreference::Dark,
                Mode::Light => ThemePreference::Light,
            };
        }
        if let Some(id) = self.dark_theme {
            set_slot(config, ThemeMode::Dark, id)?;
        }
        if let Some(id) = self.light_theme {
            set_slot(config, ThemeMode::Light, id)?;
        }
        Ok(())
    }
}

fn set_slot(config: &mut AppConfig, mode: ThemeMode, id: String) -> Result<(), Failure> {
    if !find_theme(&id, &config.custom_themes).is_some_and(|theme| theme.mode == mode) {
        return Err(Failure::new(
            ErrorKind::InvalidInput,
            "Choose an installed theme for the specified Light or Dark slot.",
        ));
    }
    config.ui.set_theme_id_for(mode, id);
    Ok(())
}

fn edit(
    apply: bool,
    change: impl FnOnce(&mut AppConfig) -> Result<(), Failure>,
) -> Result<Value, Failure> {
    let change = |config: &mut AppConfig| {
        let before = settings_value(config);
        change(config)?;
        config.ui.validate().map_err(|_| invalid_preferences())?;
        config.retry.validate().map_err(|_| invalid_preferences())?;
        Ok::<_, Failure>(before)
    };
    let (after, before) = if apply {
        AppConfig::update(|config| change(config).map_err(EditFailure)).map_err(|error| error.0)?
    } else {
        let mut config = load()?;
        let before = change(&mut config)?;
        (config, before)
    };
    Ok(json!({
        "effect": if apply { "confirmed" } else { "preview" },
        "before": before,
        "after": settings_value(&after),
    }))
}

fn install_theme(config: &mut AppConfig, theme: CustomTheme) -> Result<(), Failure> {
    if !audit_palette(&theme.palette, false).is_passing() {
        return Err(invalid_theme());
    }
    upsert_custom_theme(&mut config.custom_themes, theme).map_err(|_| invalid_theme())
}

fn import_theme(config: &mut AppConfig, theme: CustomTheme) -> Result<(), Failure> {
    let mode = theme.mode;
    let id = theme.id.clone();
    install_theme(config, theme)?;
    if config.ui.theme != ThemePreference::System {
        config.ui.theme = match mode {
            ThemeMode::Dark => ThemePreference::Dark,
            ThemeMode::Light => ThemePreference::Light,
        };
    }
    config.ui.set_theme_id_for(mode, id);
    Ok(())
}

fn import_settings(config: &mut AppConfig, document: Document) -> Result<(), Failure> {
    if document.format != SETTINGS_FORMAT || document.version != SETTINGS_VERSION {
        return Err(invalid_settings_document());
    }
    for theme in document.custom_themes {
        install_theme(config, theme)?;
    }
    // A desktop config can retain an unavailable ID and safely use the
    // built-in fallback. Preserve that saved preference on a settings restore.
    config.ui = document.ui;
    config.retry = document.retry;
    Ok(())
}

fn export(file: Option<&Path>, theme: Option<Slot>, apply: bool) -> Result<Value, Failure> {
    let config = load()?;
    let document = match theme {
        None => settings_value(&config),
        Some(slot) => {
            let mode = match slot {
                Slot::Dark => ThemeMode::Dark,
                Slot::Light => ThemeMode::Light,
            };
            let theme =
                resolve_theme_for_mode(mode, config.ui.theme_id_for(mode), &config.custom_themes);
            json!(ThemeFile::for_export(&theme.theme))
        }
    };
    if let Some(file) = file {
        if !file
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            return Err(Failure::new(
                ErrorKind::InvalidInput,
                "Choose a JSON export file.",
            ));
        }
        if apply {
            let data = serde_json::to_vec_pretty(&document).map_err(|_| output_error())?;
            write_new_file(file, &data)?;
        }
    }
    Ok(json!({
        "effect": if apply { "confirmed" } else { "preview" },
        "document": document,
    }))
}

struct EditFailure(Failure);

impl From<ConfigError> for EditFailure {
    fn from(_: ConfigError) -> Self {
        Self(config_failure())
    }
}

fn load() -> Result<AppConfig, Failure> {
    AppConfig::load().map_err(|_| config_failure())
}

const fn config_failure() -> Failure {
    Failure::new(
        ErrorKind::Failed,
        "Could not read or save the configuration.",
    )
}

fn read_input(file: &Path, limit: usize) -> Result<Vec<u8>, Failure> {
    let read = |reader: &mut dyn Read| {
        let mut bytes = Vec::new();
        reader
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| unreadable_input())?;
        if bytes.len() > limit {
            return Err(Failure::new(
                ErrorKind::InvalidInput,
                "The import exceeds the size limit.",
            ));
        }
        Ok(bytes)
    };
    if file == Path::new("-") {
        read(&mut io::stdin().lock())
    } else {
        let metadata = file.metadata().map_err(|_| unreadable_input())?;
        if !metadata.is_file() {
            return Err(unreadable_input());
        }
        read(&mut File::open(file).map_err(|_| unreadable_input())?)
    }
}

pub fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|_| output_error())?;
    tmp.write_all(bytes).map_err(|_| output_error())?;
    tmp.persist_noclobber(path)
        .map(|_| ())
        .map_err(|_| output_error())
}

const fn invalid_preferences() -> Failure {
    Failure::new(
        ErrorKind::InvalidInput,
        "The peek or retry settings are outside the permitted range.",
    )
}

const fn invalid_settings_document() -> Failure {
    Failure::new(
        ErrorKind::InvalidInput,
        "Provide a supported Sift settings document.",
    )
}

const fn invalid_theme() -> Failure {
    Failure::new(
        ErrorKind::InvalidInput,
        "Provide a valid, readable Sift custom theme within the library limit.",
    )
}

const fn unreadable_input() -> Failure {
    Failure::new(
        ErrorKind::InvalidInput,
        "Could not read the specified import.",
    )
}

const fn output_error() -> Failure {
    Failure::new(
        ErrorKind::Failed,
        "Could not create the requested file. Choose an unused output path.",
    )
}
