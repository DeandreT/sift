//! Shared named color palettes, built-in theme presets, WCAG 2.1 contrast
//! auditing, and versioned JSON custom theme import/export.
//!
//! Deliberately free of GUI dependencies so desktop (`sift`), browser
//! (`sift-web-demo`), and config persistence share one authoritative source of
//! truth.

use std::fmt;
#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
use std::hash::{Hash, Hasher};
#[cfg(not(target_arch = "wasm32"))]
use std::io::{Read as _, Write as _};
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};

/// Default dark preset ID (coherent with Sift's charcoal + teal identity).
pub const DEFAULT_DARK_THEME_ID: &str = "sift-dark";
/// Default light preset ID (coherent with Sift's paper + deep-teal identity).
pub const DEFAULT_LIGHT_THEME_ID: &str = "sift-light";

/// Versioned JSON theme interchange envelope marker.
pub const THEME_FILE_FORMAT: &str = "sift-theme";
/// Supported JSON theme file schema version.
pub const THEME_FILE_VERSION: u32 = 1;
/// Hard limit on imported JSON theme files so malformed or huge files cannot
/// stall or exhaust memory.
pub const MAX_THEME_FILE_BYTES: usize = 64 * 1024;
/// Maximum number of imported custom themes retained in configuration.
pub const MAX_CUSTOM_THEMES: usize = 32;

/// Standard WCAG AA normal-text contrast floor.
pub const MIN_TEXT_CONTRAST: f64 = 4.5;
/// WCAG AAA contrast floor used for High Contrast presets and Prod badge ink.
pub const MIN_HIGH_CONTRAST_TEXT: f64 = 7.0;
/// WCAG AA non-text boundary/UI-component contrast floor.
pub const MIN_BOUNDARY_CONTRAST: f64 = 3.0;
/// Elevated non-text boundary contrast floor for High Contrast presets.
pub const MIN_HIGH_CONTRAST_BOUNDARY: f64 = 4.5;

/// Polarity of a theme palette.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
}

impl ThemeMode {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
        }
    }

    #[must_use]
    pub const fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }

    #[must_use]
    pub const fn default_preset_id(self) -> &'static str {
        match self {
            Self::Dark => DEFAULT_DARK_THEME_ID,
            Self::Light => DEFAULT_LIGHT_THEME_ID,
        }
    }
}

/// An sRGB color stored as 8-bit channels and serialized as `#rrggbb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    #[must_use]
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self(r, g, b)
    }

    /// Parse a strict `#RRGGBB` 6-digit hex color string.
    pub fn from_hex(text: &str) -> Result<Self, ThemeError> {
        let trimmed = text.trim();
        let hex = trimmed
            .strip_prefix('#')
            .ok_or_else(|| ThemeError::InvalidColor(trimmed.to_owned()))?;
        if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ThemeError::InvalidColor(trimmed.to_owned()));
        }
        let r = u8::from_str_radix(&hex[0..2], 16)
            .map_err(|_| ThemeError::InvalidColor(trimmed.to_owned()))?;
        let g = u8::from_str_radix(&hex[2..4], 16)
            .map_err(|_| ThemeError::InvalidColor(trimmed.to_owned()))?;
        let b = u8::from_str_radix(&hex[4..6], 16)
            .map_err(|_| ThemeError::InvalidColor(trimmed.to_owned()))?;
        Ok(Self(r, g, b))
    }

    #[must_use]
    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }
}

impl fmt::Display for Rgb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:02x}{:02x}{:02x}", self.0, self.1, self.2)
    }
}

impl serde::Serialize for Rgb {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> serde::Deserialize<'de> for Rgb {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_hex(&raw).map_err(serde::de::Error::custom)
    }
}

/// Alpha-composite `fg` (with unmultiplied alpha `0..=255`) over opaque `bg` in sRGB space.
#[must_use]
pub fn composite_over(fg: Rgb, alpha: u8, bg: Rgb) -> Rgb {
    let blend = |f: u8, b: u8| -> u8 {
        let a = u32::from(alpha);
        let inv = 255 - a;
        let out = (u32::from(f) * a + u32::from(b) * inv + 127) / 255;
        u8::try_from(out.min(255)).unwrap_or(255)
    };
    Rgb(blend(fg.0, bg.0), blend(fg.1, bg.1), blend(fg.2, bg.2))
}

/// Relative luminance per WCAG 2.1 (IEC 61966-2-1 sRGB linearization).
#[must_use]
pub fn relative_luminance(color: Rgb) -> f64 {
    let channel = |c: u8| -> f64 {
        let s = f64::from(c) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(color.0) + 0.7152 * channel(color.1) + 0.0722 * channel(color.2)
}

/// WCAG 2.1 contrast ratio between two opaque colors (in `1.0..=21.0`).
#[must_use]
pub fn contrast_ratio(a: Rgb, b: Rgb) -> f64 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// WCAG 2.1 contrast ratio of `fg` over a translucent `overlay` composited onto `base`.
#[must_use]
pub fn composited_contrast_ratio(fg: Rgb, overlay: Rgb, overlay_alpha: u8, base: Rgb) -> f64 {
    contrast_ratio(fg, composite_over(overlay, overlay_alpha, base))
}

const fn default_chart_fill_alpha() -> u8 {
    38
}

/// Complete named color palette shared across UI surfaces, dock/tabs, toasts,
/// syntax highlighting, charts, badges, selection, search matches, and diffs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ThemePalette {
    // ---- Surfaces ----
    pub bg_canvas: Rgb,
    pub bg_surface: Rgb,
    pub bg_subtle: Rgb,
    pub bg_input: Rgb,
    pub bg_modal: Rgb,
    pub bg_tab_bar: Rgb,

    // ---- Borders & non-text boundaries ----
    pub border: Rgb,
    pub border_strong: Rgb,
    pub focus_ring: Rgb,

    // ---- Typography & primary accent ----
    pub text_primary: Rgb,
    pub text_secondary: Rgb,
    pub accent: Rgb,

    // ---- Selection (text selection, active table/palette rows) ----
    pub selection_bg: Rgb,
    pub selection_fg: Rgb,
    pub selection_muted: Rgb,
    pub selection_border: Rgb,

    // ---- Semantic status (toasts, logs, counts, notices) ----
    pub info: Rgb,
    pub success: Rgb,
    pub warning: Rgb,
    pub error: Rgb,

    // ---- Environment & stale badges ----
    pub badge_prod_fg: Rgb,
    pub badge_prod_bg: Rgb,
    pub badge_staging_fg: Rgb,
    pub badge_staging_bg: Rgb,
    pub badge_dev_fg: Rgb,
    pub badge_dev_bg: Rgb,
    pub badge_stale_fg: Rgb,
    pub badge_stale_bg: Rgb,

    // ---- Search matches ----
    pub find_match_bg: Rgb,
    pub find_match_fg: Rgb,
    pub find_active_bg: Rgb,
    pub find_active_fg: Rgb,

    // ---- Diffs ----
    pub diff_added_fg: Rgb,
    pub diff_added_bg: Rgb,
    pub diff_removed_fg: Rgb,
    pub diff_removed_bg: Rgb,
    pub diff_context_fg: Rgb,

    // ---- Syntax highlighting ----
    pub syntax_plain: Rgb,
    pub syntax_keyword: Rgb,
    pub syntax_key: Rgb,
    pub syntax_string: Rgb,
    pub syntax_number: Rgb,
    pub syntax_comment: Rgb,
    pub syntax_punctuation: Rgb,

    // ---- Charts & sparklines ----
    pub chart_active_stroke: Rgb,
    #[serde(default = "default_chart_fill_alpha")]
    pub chart_active_fill_alpha: u8,
    pub chart_dlq_stroke: Rgb,
    #[serde(default = "default_chart_fill_alpha")]
    pub chart_dlq_fill_alpha: u8,
    pub chart_neutral_stroke: Rgb,
    pub chart_guide: Rgb,
    pub chart_up_ink: Rgb,
    pub chart_down_ink: Rgb,
    pub chart_dlq_up_ink: Rgb,
}

impl ThemePalette {
    /// Five representative swatch colors for compact preset previews.
    #[must_use]
    pub const fn preview_swatches(&self) -> [Rgb; 5] {
        [
            self.bg_canvas,
            self.bg_surface,
            self.text_primary,
            self.accent,
            self.syntax_keyword,
        ]
    }
}

/// Static definition of one built-in preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltInTheme {
    pub id: &'static str,
    pub name: &'static str,
    pub mode: ThemeMode,
    pub high_contrast: bool,
    pub attribution: Option<&'static str>,
    pub palette: ThemePalette,
}

/// A user-imported custom theme persisted in configuration.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct CustomTheme {
    pub id: String,
    pub name: String,
    pub mode: ThemeMode,
    pub palette: ThemePalette,
}

/// Concrete resolved theme ready for GUI styling and cache fingerprinting.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResolvedTheme {
    pub id: String,
    pub name: String,
    pub mode: ThemeMode,
    pub high_contrast: bool,
    pub is_custom: bool,
    pub palette: ThemePalette,
}

impl ResolvedTheme {
    #[must_use]
    pub fn from_builtin(preset: &BuiltInTheme) -> Self {
        Self {
            id: preset.id.to_owned(),
            name: preset.name.to_owned(),
            mode: preset.mode,
            high_contrast: preset.high_contrast,
            is_custom: false,
            palette: preset.palette,
        }
    }

    #[must_use]
    pub fn from_custom(theme: &CustomTheme) -> Self {
        Self {
            id: theme.id.clone(),
            name: theme.name.clone(),
            mode: theme.mode,
            high_contrast: false,
            is_custom: true,
            palette: theme.palette,
        }
    }

    /// Stable 64-bit content fingerprint that changes on any preset switch,
    /// including switches within the same dark or light polarity.
    #[must_use]
    pub fn fingerprint(&self) -> u64 {
        let mut hasher = Fnv1a64::new();
        self.hash(&mut hasher);
        hasher.finish()
    }
}

struct Fnv1a64(u64);

impl Fnv1a64 {
    const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for Fnv1a64 {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// Explains why a requested preset ID fell back to the default preset for its polarity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThemeFallbackReason {
    UnknownId,
    WrongMode { actual: ThemeMode },
}

/// Diagnostic recorded when a requested theme ID could not be used directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeFallback {
    pub requested_id: String,
    pub mode: ThemeMode,
    pub reason: ThemeFallbackReason,
}

impl fmt::Display for ThemeFallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let fallback_name =
            builtin_theme(self.mode.default_preset_id()).map_or("default", |preset| preset.name);
        match self.reason {
            ThemeFallbackReason::UnknownId => write!(
                f,
                "Unknown {} preset '{}' — using {fallback_name} fallback. Pick a preset or re-import its JSON file to recover.",
                self.mode.label().to_ascii_lowercase(),
                self.requested_id
            ),
            ThemeFallbackReason::WrongMode { actual } => write!(
                f,
                "Preset '{}' is a {} theme and cannot be used for the {} slot — using {fallback_name} fallback.",
                self.requested_id,
                actual.label().to_ascii_lowercase(),
                self.mode.label().to_ascii_lowercase()
            ),
        }
    }
}

/// Result of resolving a theme ID for a given polarity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeResolution {
    pub theme: ResolvedTheme,
    pub fallback: Option<ThemeFallback>,
}

/// One audited contrast pair.
#[derive(Debug, Clone, PartialEq)]
pub struct ContrastCheck {
    pub label: &'static str,
    pub ratio: f64,
    pub minimum: f64,
    pub is_boundary: bool,
}

impl ContrastCheck {
    #[must_use]
    pub fn passed(&self) -> bool {
        self.ratio >= self.minimum
    }
}

/// Full WCAG 2.1 contrast audit for a [`ThemePalette`].
#[derive(Debug, Clone)]
pub struct ContrastReport {
    pub checks: Vec<ContrastCheck>,
    pub min_text_ratio: f64,
    pub prod_badge_ratio: f64,
    pub min_boundary_ratio: f64,
}

impl ContrastReport {
    #[must_use]
    pub fn is_passing(&self) -> bool {
        self.checks.iter().all(ContrastCheck::passed)
    }

    pub fn failures(&self) -> impl Iterator<Item = &ContrastCheck> {
        self.checks.iter().filter(|check| !check.passed())
    }

    #[must_use]
    pub fn failure_count(&self) -> usize {
        self.failures().count()
    }

    /// Concise human-readable diagnostic shown in Settings for imported/custom themes.
    #[must_use]
    pub fn summary(&self) -> String {
        if self.is_passing() {
            return format!(
                "Contrast check passed (min text {:.1}:1, Prod badge {:.1}:1, boundaries {:.1}:1).",
                self.min_text_ratio, self.prod_badge_ratio, self.min_boundary_ratio
            );
        }
        let failures: Vec<String> = self
            .failures()
            .take(3)
            .map(|f| {
                format!(
                    "{} ({:.2}:1 < {:.1}:1)",
                    f.label
                        .replace("bg_", "")
                        .replace("_bg", " background")
                        .replace("_fg", " text")
                        .replace('_', " "),
                    f.ratio,
                    f.minimum
                )
            })
            .collect();
        let total = self.failure_count();
        let extra = total.saturating_sub(failures.len());
        if extra > 0 {
            format!(
                "Contrast warning ({total} pairs below WCAG target): {}, +{extra} more.",
                failures.join(", ")
            )
        } else {
            format!(
                "Contrast warning ({total} pair{} below WCAG target): {}.",
                if total == 1 { "" } else { "s" },
                failures.join(", ")
            )
        }
    }
}

/// Errors produced when validating, importing, or exporting a JSON theme file.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ThemeError {
    #[error("choose a regular .json theme file")]
    InvalidPath,
    #[error("theme file exceeds the {} KiB size limit", MAX_THEME_FILE_BYTES / 1024)]
    FileTooLarge,
    #[error("could not access theme file: {0}")]
    Io(String),
    #[error("invalid JSON theme file: {0}")]
    Parse(String),
    #[error("unsupported theme file format '{0}'; expected '{THEME_FILE_FORMAT}'")]
    UnsupportedFormat(String),
    #[error("unsupported theme schema version {0}; supported version is {THEME_FILE_VERSION}")]
    UnsupportedVersion(u32),
    #[error(
        "theme id must be 1–64 lowercase ASCII letters, digits, or hyphens (e.g. 'my-custom-dark')"
    )]
    InvalidId,
    #[error("theme id '{0}' is reserved for a built-in preset; choose a custom id")]
    ReservedId(String),
    #[error("theme name must be 1–64 visible characters")]
    InvalidName,
    #[error("invalid color '{0}'; expected 6-digit hex like '#1e2428'")]
    InvalidColor(String),
    #[error("Theme was not imported. {0} Adjust the colors in the JSON file and try again.")]
    InsufficientContrast(String),
    #[error("at most {MAX_CUSTOM_THEMES} custom themes can be saved; remove one before importing")]
    TooManyCustomThemes,
}

/// Versioned JSON interchange envelope for custom theme import/export.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ThemeFile {
    pub format: String,
    pub version: u32,
    pub id: String,
    pub name: String,
    pub mode: ThemeMode,
    pub palette: ThemePalette,
}

impl ThemeFile {
    /// Build an exportable JSON file from a resolved theme. Built-in presets
    /// export with a `-custom` ID suffix so edited copies import directly.
    #[must_use]
    pub fn for_export(theme: &ResolvedTheme) -> Self {
        let (id, name) = if theme.is_custom {
            (theme.id.clone(), theme.name.clone())
        } else {
            (
                format!("{}-custom", theme.id),
                format!("{} (Custom)", theme.name),
            )
        };
        Self {
            format: THEME_FILE_FORMAT.to_owned(),
            version: THEME_FILE_VERSION,
            id,
            name,
            mode: theme.mode,
            palette: theme.palette,
        }
    }

    pub fn to_pretty_json(&self) -> Result<String, ThemeError> {
        serde_json::to_string_pretty(self).map_err(|e| ThemeError::Parse(e.to_string()))
    }
}

/// Validate and parse JSON bytes into a [`CustomTheme`].
pub fn parse_custom_theme_json(bytes: &[u8]) -> Result<CustomTheme, ThemeError> {
    if bytes.len() > MAX_THEME_FILE_BYTES {
        return Err(ThemeError::FileTooLarge);
    }
    let file: ThemeFile =
        serde_json::from_slice(bytes).map_err(|e| ThemeError::Parse(e.to_string()))?;
    if file.format != THEME_FILE_FORMAT {
        return Err(ThemeError::UnsupportedFormat(file.format));
    }
    if file.version != THEME_FILE_VERSION {
        return Err(ThemeError::UnsupportedVersion(file.version));
    }
    validate_custom_theme_id(&file.id)?;
    let name = validate_theme_name(&file.name)?;
    Ok(CustomTheme {
        id: file.id,
        name,
        mode: file.mode,
        palette: file.palette,
    })
}

/// Read a native JSON theme file with strict path and bounded-size validation.
#[cfg(not(target_arch = "wasm32"))]
pub fn load_custom_theme_file(path: &Path) -> Result<CustomTheme, ThemeError> {
    validate_json_path(path)?;
    let metadata = std::fs::metadata(path).map_err(|e| ThemeError::Io(e.to_string()))?;
    if !metadata.is_file() {
        return Err(ThemeError::InvalidPath);
    }
    if metadata.len() > MAX_THEME_FILE_BYTES as u64 {
        return Err(ThemeError::FileTooLarge);
    }
    let file = File::open(path).map_err(|e| ThemeError::Io(e.to_string()))?;
    let mut buf = Vec::new();
    file.take((MAX_THEME_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| ThemeError::Io(e.to_string()))?;
    if buf.len() > MAX_THEME_FILE_BYTES {
        return Err(ThemeError::FileTooLarge);
    }
    parse_custom_theme_json(&buf)
}

/// Write a theme export JSON file atomically via temp file in the destination folder.
#[cfg(not(target_arch = "wasm32"))]
pub fn save_theme_export_file(path: &Path, theme: &ResolvedTheme) -> Result<PathBuf, ThemeError> {
    validate_json_path(path)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let json = ThemeFile::for_export(theme).to_pretty_json()?;
    let io_error = |e: std::io::Error| ThemeError::Io(e.to_string());
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
    tmp.write_all(json.as_bytes()).map_err(io_error)?;
    tmp.persist(path).map_err(|e| io_error(e.error))?;
    Ok(path.to_owned())
}

#[cfg(not(target_arch = "wasm32"))]
fn validate_json_path(path: &Path) -> Result<(), ThemeError> {
    if path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
    {
        Ok(())
    } else {
        Err(ThemeError::InvalidPath)
    }
}

pub fn validate_custom_theme_id(id: &str) -> Result<(), ThemeError> {
    if id.is_empty()
        || id.len() > 64
        || id.starts_with('-')
        || id.ends_with('-')
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(ThemeError::InvalidId);
    }
    if builtin_theme(id).is_some() {
        return Err(ThemeError::ReservedId(id.to_owned()));
    }
    Ok(())
}

fn validate_theme_name(raw: &str) -> Result<String, ThemeError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 64 || trimmed.chars().any(char::is_control) {
        return Err(ThemeError::InvalidName);
    }
    Ok(trimmed.to_owned())
}

/// Insert or replace a custom theme in a bounded library.
pub fn upsert_custom_theme(
    library: &mut Vec<CustomTheme>,
    theme: CustomTheme,
) -> Result<(), ThemeError> {
    validate_custom_theme_id(&theme.id)?;
    let name = validate_theme_name(&theme.name)?;
    let normalized = CustomTheme { name, ..theme };
    if let Some(existing) = library.iter_mut().find(|item| item.id == normalized.id) {
        *existing = normalized;
        return Ok(());
    }
    if library.len() >= MAX_CUSTOM_THEMES {
        return Err(ThemeError::TooManyCustomThemes);
    }
    library.push(normalized);
    Ok(())
}

/// Look up a built-in preset by its stable ID.
#[must_use]
pub fn builtin_theme(id: &str) -> Option<&'static BuiltInTheme> {
    BUILTIN_THEMES.iter().find(|preset| preset.id == id)
}

/// Look up any built-in or custom theme by ID regardless of polarity.
#[must_use]
pub fn find_theme(id: &str, custom_themes: &[CustomTheme]) -> Option<ResolvedTheme> {
    if let Some(preset) = builtin_theme(id) {
        return Some(ResolvedTheme::from_builtin(preset));
    }
    custom_themes
        .iter()
        .find(|custom| custom.id == id)
        .map(ResolvedTheme::from_custom)
}

/// Resolve a requested theme ID for a specific polarity (`Dark` or `Light`),
/// falling back safely to `sift-dark` or `sift-light` on unknown ID or polarity mismatch.
#[must_use]
pub fn resolve_theme_for_mode(
    mode: ThemeMode,
    requested_id: &str,
    custom_themes: &[CustomTheme],
) -> ThemeResolution {
    if let Some(found) = find_theme(requested_id, custom_themes) {
        if found.mode == mode {
            return ThemeResolution {
                theme: found,
                fallback: None,
            };
        }
        let fallback_preset =
            builtin_theme(mode.default_preset_id()).expect("default built-in preset always exists");
        return ThemeResolution {
            theme: ResolvedTheme::from_builtin(fallback_preset),
            fallback: Some(ThemeFallback {
                requested_id: requested_id.to_owned(),
                mode,
                reason: ThemeFallbackReason::WrongMode { actual: found.mode },
            }),
        };
    }

    let fallback_preset =
        builtin_theme(mode.default_preset_id()).expect("default built-in preset always exists");
    ThemeResolution {
        theme: ResolvedTheme::from_builtin(fallback_preset),
        fallback: Some(ThemeFallback {
            requested_id: requested_id.to_owned(),
            mode,
            reason: ThemeFallbackReason::UnknownId,
        }),
    }
}

/// List all built-in + custom themes matching `mode`, built-ins first in canonical order.
#[must_use]
pub fn themes_for_mode(mode: ThemeMode, custom_themes: &[CustomTheme]) -> Vec<ResolvedTheme> {
    let mut out: Vec<ResolvedTheme> = BUILTIN_THEMES
        .iter()
        .filter(|preset| preset.mode == mode)
        .map(ResolvedTheme::from_builtin)
        .collect();
    out.extend(
        custom_themes
            .iter()
            .filter(|custom| custom.mode == mode)
            .map(ResolvedTheme::from_custom),
    );
    out
}

/// List every built-in preset followed by all custom themes.
#[must_use]
pub fn all_themes(custom_themes: &[CustomTheme]) -> Vec<ResolvedTheme> {
    let mut out: Vec<ResolvedTheme> = BUILTIN_THEMES
        .iter()
        .map(ResolvedTheme::from_builtin)
        .collect();
    out.extend(custom_themes.iter().map(ResolvedTheme::from_custom));
    out
}

/// Run WCAG 2.1 contrast auditing across every rendered (including alpha-composited)
/// text, selection, status, badge, search, diff, syntax, chart, and boundary pair.
#[must_use]
#[allow(clippy::too_many_lines)] // Comprehensive table of every rendered color contract.
pub fn audit_palette(p: &ThemePalette, high_contrast: bool) -> ContrastReport {
    let text_min = if high_contrast {
        MIN_HIGH_CONTRAST_TEXT
    } else {
        MIN_TEXT_CONTRAST
    };
    let boundary_min = if high_contrast {
        MIN_HIGH_CONTRAST_BOUNDARY
    } else {
        MIN_BOUNDARY_CONTRAST
    };

    let mut checks = Vec::with_capacity(110);
    let push_text =
        |checks: &mut Vec<ContrastCheck>, label: &'static str, fg: Rgb, bg: Rgb, minimum: f64| {
            checks.push(ContrastCheck {
                label,
                ratio: contrast_ratio(fg, bg),
                minimum,
                is_boundary: false,
            });
        };
    let push_boundary = |checks: &mut Vec<ContrastCheck>, label: &'static str, fg: Rgb, bg: Rgb| {
        checks.push(ContrastCheck {
            label,
            ratio: contrast_ratio(fg, bg),
            minimum: boundary_min,
            is_boundary: true,
        });
    };

    // Primary & secondary typography across every UI surface.
    for (label, bg) in [
        ("text_primary on bg_canvas", p.bg_canvas),
        ("text_primary on bg_surface", p.bg_surface),
        ("text_primary on bg_subtle", p.bg_subtle),
        ("text_primary on bg_input", p.bg_input),
        ("text_primary on bg_modal", p.bg_modal),
        ("text_primary on bg_tab_bar", p.bg_tab_bar),
    ] {
        push_text(&mut checks, label, p.text_primary, bg, text_min);
    }
    for (label, bg) in [
        ("text_secondary on bg_canvas", p.bg_canvas),
        ("text_secondary on bg_surface", p.bg_surface),
        ("text_secondary on bg_subtle", p.bg_subtle),
        ("text_secondary on bg_input", p.bg_input),
        ("text_secondary on bg_modal", p.bg_modal),
        ("text_secondary on bg_tab_bar", p.bg_tab_bar),
    ] {
        push_text(&mut checks, label, p.text_secondary, bg, text_min);
    }
    for (label, bg) in [
        ("accent on bg_canvas", p.bg_canvas),
        ("accent on bg_surface", p.bg_surface),
        ("accent on bg_modal", p.bg_modal),
    ] {
        push_text(&mut checks, label, p.accent, bg, text_min);
    }

    // Selection & selected-row text.
    push_text(
        &mut checks,
        "selection_fg on selection_bg",
        p.selection_fg,
        p.selection_bg,
        text_min,
    );
    push_text(
        &mut checks,
        "selection_muted on selection_bg",
        p.selection_muted,
        p.selection_bg,
        text_min,
    );

    // Status & toast / log colors.
    for (c_label, s_label, m_label, fg) in [
        (
            "info on bg_canvas",
            "info on bg_surface",
            "info on bg_modal",
            p.info,
        ),
        (
            "success on bg_canvas",
            "success on bg_surface",
            "success on bg_modal",
            p.success,
        ),
        (
            "warning on bg_canvas",
            "warning on bg_surface",
            "warning on bg_modal",
            p.warning,
        ),
        (
            "error on bg_canvas",
            "error on bg_surface",
            "error on bg_modal",
            p.error,
        ),
    ] {
        push_text(&mut checks, c_label, fg, p.bg_canvas, text_min);
        push_text(&mut checks, s_label, fg, p.bg_surface, text_min);
        push_text(&mut checks, m_label, fg, p.bg_modal, text_min);
    }

    push_text(
        &mut checks,
        "warning on bg_subtle",
        p.warning,
        p.bg_subtle,
        text_min,
    );

    // Badges (Prod badge ALWAYS requires >= 7.0:1).
    let prod_badge_ratio = contrast_ratio(p.badge_prod_fg, p.badge_prod_bg);
    push_text(
        &mut checks,
        "badge_prod_fg on badge_prod_bg",
        p.badge_prod_fg,
        p.badge_prod_bg,
        MIN_HIGH_CONTRAST_TEXT,
    );
    push_text(
        &mut checks,
        "badge_staging_fg on badge_staging_bg",
        p.badge_staging_fg,
        p.badge_staging_bg,
        text_min,
    );
    push_text(
        &mut checks,
        "badge_dev_fg on badge_dev_bg",
        p.badge_dev_fg,
        p.badge_dev_bg,
        text_min,
    );
    push_text(
        &mut checks,
        "badge_stale_fg on badge_stale_bg",
        p.badge_stale_fg,
        p.badge_stale_bg,
        text_min,
    );

    // Find in body highlights.
    push_text(
        &mut checks,
        "find_match_fg on find_match_bg",
        p.find_match_fg,
        p.find_match_bg,
        text_min,
    );
    push_text(
        &mut checks,
        "find_active_fg on find_active_bg",
        p.find_active_fg,
        p.find_active_bg,
        text_min,
    );

    // Diff lines on both plain input bg and tinted diff row fills.
    push_text(
        &mut checks,
        "diff_added_fg on bg_input",
        p.diff_added_fg,
        p.bg_input,
        text_min,
    );
    push_text(
        &mut checks,
        "diff_added_fg on diff_added_bg",
        p.diff_added_fg,
        p.diff_added_bg,
        text_min,
    );
    push_text(
        &mut checks,
        "diff_removed_fg on bg_input",
        p.diff_removed_fg,
        p.bg_input,
        text_min,
    );
    push_text(
        &mut checks,
        "diff_removed_fg on diff_removed_bg",
        p.diff_removed_fg,
        p.diff_removed_bg,
        text_min,
    );
    push_text(
        &mut checks,
        "diff_context_fg on bg_input",
        p.diff_context_fg,
        p.bg_input,
        text_min,
    );

    // Syntax tokens on code editor (`bg_input`) and subtle specimen surface (`bg_subtle`).
    for (name_in, name_sub, name_diff, fg) in [
        (
            "syntax_plain on bg_input",
            "syntax_plain on bg_subtle",
            "syntax_plain on diff backgrounds",
            p.syntax_plain,
        ),
        (
            "syntax_keyword on bg_input",
            "syntax_keyword on bg_subtle",
            "syntax_keyword on diff backgrounds",
            p.syntax_keyword,
        ),
        (
            "syntax_key on bg_input",
            "syntax_key on bg_subtle",
            "syntax_key on diff backgrounds",
            p.syntax_key,
        ),
        (
            "syntax_string on bg_input",
            "syntax_string on bg_subtle",
            "syntax_string on diff backgrounds",
            p.syntax_string,
        ),
        (
            "syntax_number on bg_input",
            "syntax_number on bg_subtle",
            "syntax_number on diff backgrounds",
            p.syntax_number,
        ),
        (
            "syntax_comment on bg_input",
            "syntax_comment on bg_subtle",
            "syntax_comment on diff backgrounds",
            p.syntax_comment,
        ),
        (
            "syntax_punctuation on bg_input",
            "syntax_punctuation on bg_subtle",
            "syntax_punctuation on diff backgrounds",
            p.syntax_punctuation,
        ),
    ] {
        push_text(&mut checks, name_in, fg, p.bg_input, text_min);
        push_text(&mut checks, name_sub, fg, p.bg_subtle, text_min);
        checks.push(ContrastCheck {
            label: name_diff,
            ratio: contrast_ratio(fg, p.diff_added_bg).min(contrast_ratio(fg, p.diff_removed_bg)),
            minimum: text_min,
            is_boundary: false,
        });
    }

    // Charts & sparklines including alpha-composited fills.
    let active_fill_composited = composite_over(
        p.chart_active_stroke,
        p.chart_active_fill_alpha,
        p.bg_surface,
    );
    let dlq_fill_composited =
        composite_over(p.chart_dlq_stroke, p.chart_dlq_fill_alpha, p.bg_surface);

    push_text(
        &mut checks,
        "chart_up_ink on bg_surface",
        p.chart_up_ink,
        p.bg_surface,
        text_min,
    );
    push_text(
        &mut checks,
        "chart_up_ink on bg_canvas",
        p.chart_up_ink,
        p.bg_canvas,
        text_min,
    );
    push_text(
        &mut checks,
        "chart_down_ink on bg_surface",
        p.chart_down_ink,
        p.bg_surface,
        text_min,
    );
    push_text(
        &mut checks,
        "chart_down_ink on bg_canvas",
        p.chart_down_ink,
        p.bg_canvas,
        text_min,
    );
    push_text(
        &mut checks,
        "chart_dlq_up_ink on bg_surface",
        p.chart_dlq_up_ink,
        p.bg_surface,
        text_min,
    );
    push_text(
        &mut checks,
        "chart_dlq_up_ink on bg_canvas",
        p.chart_dlq_up_ink,
        p.bg_canvas,
        text_min,
    );
    push_text(
        &mut checks,
        "text_primary over composited active chart fill",
        p.text_primary,
        active_fill_composited,
        text_min,
    );
    push_text(
        &mut checks,
        "text_primary over composited DLQ chart fill",
        p.text_primary,
        dlq_fill_composited,
        text_min,
    );

    // Non-text important boundaries.
    push_boundary(&mut checks, "border on bg_canvas", p.border, p.bg_canvas);
    push_boundary(&mut checks, "border on bg_surface", p.border, p.bg_surface);
    push_boundary(&mut checks, "border on bg_subtle", p.border, p.bg_subtle);
    push_boundary(&mut checks, "border on bg_input", p.border, p.bg_input);
    push_boundary(&mut checks, "border on bg_modal", p.border, p.bg_modal);
    push_boundary(&mut checks, "border on bg_tab_bar", p.border, p.bg_tab_bar);
    push_boundary(
        &mut checks,
        "border_strong on bg_canvas",
        p.border_strong,
        p.bg_canvas,
    );
    push_boundary(
        &mut checks,
        "border_strong on bg_surface",
        p.border_strong,
        p.bg_surface,
    );
    push_boundary(
        &mut checks,
        "border_strong on bg_tab_bar",
        p.border_strong,
        p.bg_tab_bar,
    );
    push_boundary(
        &mut checks,
        "border_strong on bg_modal",
        p.border_strong,
        p.bg_modal,
    );
    push_boundary(
        &mut checks,
        "focus_ring on bg_canvas",
        p.focus_ring,
        p.bg_canvas,
    );
    push_boundary(
        &mut checks,
        "focus_ring on bg_surface",
        p.focus_ring,
        p.bg_surface,
    );
    push_boundary(
        &mut checks,
        "focus_ring on bg_input",
        p.focus_ring,
        p.bg_input,
    );
    push_boundary(
        &mut checks,
        "focus_ring on bg_modal",
        p.focus_ring,
        p.bg_modal,
    );
    push_boundary(
        &mut checks,
        "focus_ring on bg_tab_bar",
        p.focus_ring,
        p.bg_tab_bar,
    );
    push_boundary(
        &mut checks,
        "selection_fg (TextEdit focus stroke) on bg_input",
        p.selection_fg,
        p.bg_input,
    );
    push_boundary(
        &mut checks,
        "selection_border on bg_canvas",
        p.selection_border,
        p.bg_canvas,
    );
    push_boundary(
        &mut checks,
        "selection_border on bg_surface",
        p.selection_border,
        p.bg_surface,
    );
    push_boundary(
        &mut checks,
        "selection_border on bg_modal",
        p.selection_border,
        p.bg_modal,
    );
    push_boundary(
        &mut checks,
        "selection_border on striped row background",
        p.selection_border,
        p.bg_subtle,
    );
    push_boundary(
        &mut checks,
        "selection_border on selection_bg",
        p.selection_border,
        p.selection_bg,
    );
    push_boundary(
        &mut checks,
        "chart_active_stroke on bg_surface",
        p.chart_active_stroke,
        p.bg_surface,
    );
    push_boundary(
        &mut checks,
        "chart_active_stroke on composited active fill",
        p.chart_active_stroke,
        active_fill_composited,
    );
    push_boundary(
        &mut checks,
        "chart_dlq_stroke on bg_surface",
        p.chart_dlq_stroke,
        p.bg_surface,
    );
    push_boundary(
        &mut checks,
        "chart_dlq_stroke on composited DLQ fill",
        p.chart_dlq_stroke,
        dlq_fill_composited,
    );
    push_boundary(
        &mut checks,
        "chart_neutral_stroke on bg_surface",
        p.chart_neutral_stroke,
        p.bg_surface,
    );

    let min_text_ratio = checks
        .iter()
        .filter(|c| !c.is_boundary)
        .map(|c| c.ratio)
        .fold(f64::INFINITY, f64::min);
    let min_boundary_ratio = checks
        .iter()
        .filter(|c| c.is_boundary)
        .map(|c| c.ratio)
        .fold(f64::INFINITY, f64::min);

    ContrastReport {
        checks,
        min_text_ratio,
        prod_badge_ratio,
        min_boundary_ratio,
    }
}

/// Exactly the 14 built-in appearance presets shipped with Sift.
pub const BUILTIN_THEMES: [BuiltInTheme; 14] = [
    // 1. Sift Dark (default dark; matches Sift charcoal + teal-cyan identity)
    BuiltInTheme {
        id: DEFAULT_DARK_THEME_ID,
        name: "Sift Dark",
        mode: ThemeMode::Dark,
        high_contrast: false,
        attribution: None,
        palette: ThemePalette {
            bg_canvas: Rgb(19, 24, 27),
            bg_surface: Rgb(26, 33, 37),
            bg_subtle: Rgb(31, 39, 44),
            bg_input: Rgb(13, 17, 19),
            bg_modal: Rgb(23, 29, 33),
            bg_tab_bar: Rgb(15, 20, 23),
            border: Rgb(98, 116, 124),
            border_strong: Rgb(118, 140, 150),
            focus_ring: Rgb(110, 231, 242),
            text_primary: Rgb(234, 240, 242),
            text_secondary: Rgb(164, 180, 188),
            accent: Rgb(88, 212, 184),
            selection_bg: Rgb(26, 86, 74),
            selection_fg: Rgb(245, 252, 250),
            selection_muted: Rgb(198, 234, 226),
            selection_border: Rgb(110, 231, 242),
            info: Rgb(110, 212, 245),
            success: Rgb(110, 224, 166),
            warning: Rgb(245, 194, 96),
            error: Rgb(255, 138, 134),
            badge_prod_fg: Rgb(255, 224, 226),
            badge_prod_bg: Rgb(116, 26, 38),
            badge_staging_fg: Rgb(255, 228, 168),
            badge_staging_bg: Rgb(96, 62, 16),
            badge_dev_fg: Rgb(184, 242, 232),
            badge_dev_bg: Rgb(20, 78, 72),
            badge_stale_fg: Rgb(255, 218, 222),
            badge_stale_bg: Rgb(110, 32, 44),
            find_match_bg: Rgb(232, 214, 132),
            find_match_fg: Rgb(18, 20, 22),
            find_active_bg: Rgb(255, 178, 56),
            find_active_fg: Rgb(14, 16, 18),
            diff_added_fg: Rgb(134, 232, 174),
            diff_added_bg: Rgb(20, 56, 38),
            diff_removed_fg: Rgb(255, 152, 148),
            diff_removed_bg: Rgb(74, 26, 30),
            diff_context_fg: Rgb(158, 174, 182),
            syntax_plain: Rgb(228, 236, 240),
            syntax_keyword: Rgb(110, 224, 238),
            syntax_key: Rgb(146, 206, 255),
            syntax_string: Rgb(138, 226, 176),
            syntax_number: Rgb(246, 198, 114),
            syntax_comment: Rgb(152, 170, 178),
            syntax_punctuation: Rgb(178, 194, 202),
            chart_active_stroke: Rgb(104, 214, 232),
            chart_active_fill_alpha: 36,
            chart_dlq_stroke: Rgb(246, 186, 86),
            chart_dlq_fill_alpha: 36,
            chart_neutral_stroke: Rgb(148, 164, 172),
            chart_guide: Rgb(62, 76, 84),
            chart_up_ink: Rgb(126, 222, 238),
            chart_down_ink: Rgb(130, 226, 172),
            chart_dlq_up_ink: Rgb(255, 154, 138),
        },
    },
    // 2. Sift Light (default light; warm paper + deep teal matching site)
    BuiltInTheme {
        id: DEFAULT_LIGHT_THEME_ID,
        name: "Sift Light",
        mode: ThemeMode::Light,
        high_contrast: false,
        attribution: None,
        palette: ThemePalette {
            bg_canvas: Rgb(244, 245, 241),
            bg_surface: Rgb(235, 238, 233),
            bg_subtle: Rgb(227, 232, 226),
            bg_input: Rgb(255, 255, 255),
            bg_modal: Rgb(250, 251, 248),
            bg_tab_bar: Rgb(230, 234, 228),
            border: Rgb(106, 116, 112),
            border_strong: Rgb(80, 92, 88),
            focus_ring: Rgb(6, 108, 120),
            text_primary: Rgb(20, 24, 24),
            text_secondary: Rgb(68, 78, 76),
            accent: Rgb(6, 104, 116),
            selection_bg: Rgb(186, 228, 232),
            selection_fg: Rgb(8, 46, 52),
            selection_muted: Rgb(22, 68, 74),
            selection_border: Rgb(6, 98, 108),
            info: Rgb(12, 92, 148),
            success: Rgb(16, 106, 62),
            warning: Rgb(136, 76, 6),
            error: Rgb(168, 30, 36),
            badge_prod_fg: Rgb(110, 14, 26),
            badge_prod_bg: Rgb(255, 220, 224),
            badge_staging_fg: Rgb(96, 54, 4),
            badge_staging_bg: Rgb(255, 232, 178),
            badge_dev_fg: Rgb(10, 76, 72),
            badge_dev_bg: Rgb(198, 238, 232),
            badge_stale_fg: Rgb(118, 20, 34),
            badge_stale_bg: Rgb(255, 218, 222),
            find_match_bg: Rgb(246, 228, 142),
            find_match_fg: Rgb(20, 22, 22),
            find_active_bg: Rgb(255, 176, 58),
            find_active_fg: Rgb(18, 18, 18),
            diff_added_fg: Rgb(14, 98, 56),
            diff_added_bg: Rgb(218, 244, 226),
            diff_removed_fg: Rgb(156, 26, 34),
            diff_removed_bg: Rgb(252, 224, 226),
            diff_context_fg: Rgb(78, 88, 86),
            syntax_plain: Rgb(24, 30, 30),
            syntax_keyword: Rgb(8, 96, 112),
            syntax_key: Rgb(16, 82, 148),
            syntax_string: Rgb(18, 106, 58),
            syntax_number: Rgb(138, 72, 10),
            syntax_comment: Rgb(78, 88, 86),
            syntax_punctuation: Rgb(62, 74, 72),
            chart_active_stroke: Rgb(10, 112, 134),
            chart_active_fill_alpha: 32,
            chart_dlq_stroke: Rgb(154, 84, 8),
            chart_dlq_fill_alpha: 32,
            chart_neutral_stroke: Rgb(96, 106, 104),
            chart_guide: Rgb(196, 202, 198),
            chart_up_ink: Rgb(8, 96, 120),
            chart_down_ink: Rgb(16, 104, 60),
            chart_dlq_up_ink: Rgb(160, 30, 34),
        },
    },
    // 3. Catppuccin Mocha (MIT — Catppuccin)
    BuiltInTheme {
        id: "catppuccin-mocha",
        name: "Catppuccin Mocha",
        mode: ThemeMode::Dark,
        high_contrast: false,
        attribution: Some("Catppuccin Mocha (MIT)"),
        palette: ThemePalette {
            bg_canvas: Rgb(30, 30, 46),
            bg_surface: Rgb(36, 37, 56),
            bg_subtle: Rgb(44, 46, 66),
            bg_input: Rgb(24, 24, 37),
            bg_modal: Rgb(34, 35, 52),
            bg_tab_bar: Rgb(24, 24, 37),
            border: Rgb(118, 124, 152),
            border_strong: Rgb(146, 154, 186),
            focus_ring: Rgb(180, 190, 254),
            text_primary: Rgb(205, 214, 244),
            text_secondary: Rgb(166, 173, 200),
            accent: Rgb(137, 180, 250),
            selection_bg: Rgb(68, 72, 112),
            selection_fg: Rgb(244, 246, 255),
            selection_muted: Rgb(206, 214, 244),
            selection_border: Rgb(180, 190, 254),
            info: Rgb(137, 220, 235),
            success: Rgb(166, 227, 161),
            warning: Rgb(249, 226, 175),
            error: Rgb(243, 139, 168),
            badge_prod_fg: Rgb(255, 222, 232),
            badge_prod_bg: Rgb(112, 28, 52),
            badge_staging_fg: Rgb(252, 232, 182),
            badge_staging_bg: Rgb(94, 68, 22),
            badge_dev_fg: Rgb(186, 240, 228),
            badge_dev_bg: Rgb(28, 78, 76),
            badge_stale_fg: Rgb(255, 214, 226),
            badge_stale_bg: Rgb(108, 34, 58),
            find_match_bg: Rgb(249, 226, 175),
            find_match_fg: Rgb(24, 24, 37),
            find_active_bg: Rgb(250, 179, 135),
            find_active_fg: Rgb(24, 24, 37),
            diff_added_fg: Rgb(166, 227, 161),
            diff_added_bg: Rgb(34, 62, 48),
            diff_removed_fg: Rgb(245, 148, 176),
            diff_removed_bg: Rgb(78, 34, 52),
            diff_context_fg: Rgb(166, 173, 200),
            syntax_plain: Rgb(205, 214, 244),
            syntax_keyword: Rgb(203, 166, 247),
            syntax_key: Rgb(137, 180, 250),
            syntax_string: Rgb(166, 227, 161),
            syntax_number: Rgb(250, 179, 135),
            syntax_comment: Rgb(166, 173, 200),
            syntax_punctuation: Rgb(186, 194, 222),
            chart_active_stroke: Rgb(137, 220, 235),
            chart_active_fill_alpha: 36,
            chart_dlq_stroke: Rgb(250, 179, 135),
            chart_dlq_fill_alpha: 36,
            chart_neutral_stroke: Rgb(154, 162, 190),
            chart_guide: Rgb(76, 80, 108),
            chart_up_ink: Rgb(137, 220, 235),
            chart_down_ink: Rgb(166, 227, 161),
            chart_dlq_up_ink: Rgb(243, 139, 168),
        },
    },
    // 4. Catppuccin Latte (MIT — Catppuccin)
    BuiltInTheme {
        id: "catppuccin-latte",
        name: "Catppuccin Latte",
        mode: ThemeMode::Light,
        high_contrast: false,
        attribution: Some("Catppuccin Latte (MIT)"),
        palette: ThemePalette {
            bg_canvas: Rgb(239, 241, 245),
            bg_surface: Rgb(230, 233, 239),
            bg_subtle: Rgb(220, 224, 232),
            bg_input: Rgb(250, 251, 253),
            bg_modal: Rgb(245, 247, 250),
            bg_tab_bar: Rgb(224, 228, 236),
            border: Rgb(104, 110, 130),
            border_strong: Rgb(78, 84, 106),
            focus_ring: Rgb(30, 102, 245),
            text_primary: Rgb(56, 60, 84),
            text_secondary: Rgb(76, 80, 106),
            accent: Rgb(30, 96, 214),
            selection_bg: Rgb(196, 214, 248),
            selection_fg: Rgb(18, 38, 86),
            selection_muted: Rgb(34, 56, 108),
            selection_border: Rgb(30, 92, 206),
            info: Rgb(4, 106, 148),
            success: Rgb(34, 112, 34),
            warning: Rgb(142, 80, 12),
            error: Rgb(178, 16, 48),
            badge_prod_fg: Rgb(118, 12, 36),
            badge_prod_bg: Rgb(252, 218, 228),
            badge_staging_fg: Rgb(106, 62, 6),
            badge_staging_bg: Rgb(252, 234, 186),
            badge_dev_fg: Rgb(12, 86, 92),
            badge_dev_bg: Rgb(202, 238, 242),
            badge_stale_fg: Rgb(126, 18, 42),
            badge_stale_bg: Rgb(250, 216, 226),
            find_match_bg: Rgb(248, 228, 146),
            find_match_fg: Rgb(36, 38, 52),
            find_active_bg: Rgb(254, 178, 92),
            find_active_fg: Rgb(30, 32, 46),
            diff_added_fg: Rgb(30, 106, 30),
            diff_added_bg: Rgb(218, 242, 220),
            diff_removed_fg: Rgb(168, 16, 46),
            diff_removed_bg: Rgb(252, 222, 230),
            diff_context_fg: Rgb(84, 88, 114),
            syntax_plain: Rgb(56, 60, 84),
            syntax_keyword: Rgb(122, 42, 204),
            syntax_key: Rgb(26, 92, 206),
            syntax_string: Rgb(32, 112, 34),
            syntax_number: Rgb(154, 62, 4),
            syntax_comment: Rgb(84, 88, 114),
            syntax_punctuation: Rgb(70, 74, 98),
            chart_active_stroke: Rgb(18, 104, 152),
            chart_active_fill_alpha: 30,
            chart_dlq_stroke: Rgb(164, 82, 14),
            chart_dlq_fill_alpha: 30,
            chart_neutral_stroke: Rgb(96, 102, 124),
            chart_guide: Rgb(188, 194, 210),
            chart_up_ink: Rgb(14, 98, 146),
            chart_down_ink: Rgb(30, 108, 32),
            chart_dlq_up_ink: Rgb(174, 18, 48),
        },
    },
    // 5. Tokyo Night (MIT — Enkia)
    BuiltInTheme {
        id: "tokyo-night",
        name: "Tokyo Night",
        mode: ThemeMode::Dark,
        high_contrast: false,
        attribution: Some("Tokyo Night (MIT)"),
        palette: ThemePalette {
            bg_canvas: Rgb(26, 27, 38),
            bg_surface: Rgb(33, 36, 52),
            bg_subtle: Rgb(40, 44, 62),
            bg_input: Rgb(20, 22, 32),
            bg_modal: Rgb(30, 32, 46),
            bg_tab_bar: Rgb(22, 23, 34),
            border: Rgb(114, 122, 154),
            border_strong: Rgb(142, 152, 188),
            focus_ring: Rgb(122, 162, 247),
            text_primary: Rgb(196, 206, 246),
            text_secondary: Rgb(154, 166, 206),
            accent: Rgb(122, 162, 247),
            selection_bg: Rgb(54, 72, 124),
            selection_fg: Rgb(242, 246, 255),
            selection_muted: Rgb(204, 218, 252),
            selection_border: Rgb(125, 207, 255),
            info: Rgb(125, 207, 255),
            success: Rgb(158, 206, 106),
            warning: Rgb(224, 175, 104),
            error: Rgb(247, 118, 142),
            badge_prod_fg: Rgb(255, 222, 230),
            badge_prod_bg: Rgb(116, 24, 46),
            badge_staging_fg: Rgb(250, 222, 168),
            badge_staging_bg: Rgb(92, 64, 20),
            badge_dev_fg: Rgb(178, 238, 232),
            badge_dev_bg: Rgb(22, 74, 80),
            badge_stale_fg: Rgb(255, 214, 224),
            badge_stale_bg: Rgb(112, 30, 50),
            find_match_bg: Rgb(224, 196, 118),
            find_match_fg: Rgb(20, 22, 32),
            find_active_bg: Rgb(255, 158, 100),
            find_active_fg: Rgb(18, 20, 28),
            diff_added_fg: Rgb(158, 206, 106),
            diff_added_bg: Rgb(32, 56, 40),
            diff_removed_fg: Rgb(247, 134, 156),
            diff_removed_bg: Rgb(78, 30, 46),
            diff_context_fg: Rgb(154, 166, 206),
            syntax_plain: Rgb(196, 206, 246),
            syntax_keyword: Rgb(187, 154, 247),
            syntax_key: Rgb(122, 162, 247),
            syntax_string: Rgb(158, 206, 106),
            syntax_number: Rgb(255, 158, 100),
            syntax_comment: Rgb(150, 162, 202),
            syntax_punctuation: Rgb(168, 180, 218),
            chart_active_stroke: Rgb(125, 207, 255),
            chart_active_fill_alpha: 36,
            chart_dlq_stroke: Rgb(255, 158, 100),
            chart_dlq_fill_alpha: 36,
            chart_neutral_stroke: Rgb(146, 158, 194),
            chart_guide: Rgb(66, 72, 102),
            chart_up_ink: Rgb(125, 207, 255),
            chart_down_ink: Rgb(158, 206, 106),
            chart_dlq_up_ink: Rgb(247, 128, 152),
        },
    },
    // 6. Dracula (MIT — Dracula Theme)
    BuiltInTheme {
        id: "dracula",
        name: "Dracula",
        mode: ThemeMode::Dark,
        high_contrast: false,
        attribution: Some("Dracula (MIT)"),
        palette: ThemePalette {
            bg_canvas: Rgb(40, 42, 54),
            bg_surface: Rgb(48, 50, 64),
            bg_subtle: Rgb(56, 58, 74),
            bg_input: Rgb(30, 32, 42),
            bg_modal: Rgb(44, 46, 60),
            bg_tab_bar: Rgb(33, 34, 44),
            border: Rgb(134, 140, 174),
            border_strong: Rgb(162, 168, 206),
            focus_ring: Rgb(189, 147, 249),
            text_primary: Rgb(248, 248, 242),
            text_secondary: Rgb(184, 192, 224),
            accent: Rgb(139, 233, 253),
            selection_bg: Rgb(78, 72, 120),
            selection_fg: Rgb(248, 248, 242),
            selection_muted: Rgb(218, 214, 246),
            selection_border: Rgb(189, 147, 249),
            info: Rgb(139, 233, 253),
            success: Rgb(80, 250, 123),
            warning: Rgb(241, 250, 140),
            error: Rgb(255, 134, 134),
            badge_prod_fg: Rgb(255, 226, 228),
            badge_prod_bg: Rgb(120, 24, 38),
            badge_staging_fg: Rgb(252, 242, 178),
            badge_staging_bg: Rgb(94, 70, 20),
            badge_dev_fg: Rgb(186, 246, 242),
            badge_dev_bg: Rgb(24, 80, 86),
            badge_stale_fg: Rgb(255, 220, 226),
            badge_stale_bg: Rgb(114, 30, 48),
            find_match_bg: Rgb(241, 250, 140),
            find_match_fg: Rgb(30, 32, 42),
            find_active_bg: Rgb(255, 184, 108),
            find_active_fg: Rgb(30, 32, 42),
            diff_added_fg: Rgb(106, 246, 142),
            diff_added_bg: Rgb(34, 68, 48),
            diff_removed_fg: Rgb(255, 148, 148),
            diff_removed_bg: Rgb(86, 34, 44),
            diff_context_fg: Rgb(184, 192, 224),
            syntax_plain: Rgb(248, 248, 242),
            syntax_keyword: Rgb(255, 138, 204),
            syntax_key: Rgb(139, 233, 253),
            syntax_string: Rgb(241, 250, 140),
            syntax_number: Rgb(191, 152, 249),
            syntax_comment: Rgb(174, 184, 218),
            syntax_punctuation: Rgb(204, 210, 234),
            chart_active_stroke: Rgb(139, 233, 253),
            chart_active_fill_alpha: 34,
            chart_dlq_stroke: Rgb(255, 184, 108),
            chart_dlq_fill_alpha: 34,
            chart_neutral_stroke: Rgb(164, 172, 206),
            chart_guide: Rgb(84, 88, 114),
            chart_up_ink: Rgb(139, 233, 253),
            chart_down_ink: Rgb(80, 250, 123),
            chart_dlq_up_ink: Rgb(255, 142, 142),
        },
    },
    // 7. Nord (MIT — Arctic Ice Studio)
    BuiltInTheme {
        id: "nord",
        name: "Nord",
        mode: ThemeMode::Dark,
        high_contrast: false,
        attribution: Some("Nord (MIT)"),
        palette: ThemePalette {
            bg_canvas: Rgb(46, 52, 64),
            bg_surface: Rgb(54, 61, 75),
            bg_subtle: Rgb(62, 70, 86),
            bg_input: Rgb(37, 42, 52),
            bg_modal: Rgb(50, 56, 70),
            bg_tab_bar: Rgb(40, 45, 56),
            border: Rgb(138, 150, 174),
            border_strong: Rgb(164, 178, 204),
            focus_ring: Rgb(136, 192, 208),
            text_primary: Rgb(236, 239, 244),
            text_secondary: Rgb(192, 202, 220),
            accent: Rgb(136, 192, 208),
            selection_bg: Rgb(66, 94, 126),
            selection_fg: Rgb(246, 248, 252),
            selection_muted: Rgb(216, 228, 244),
            selection_border: Rgb(143, 188, 187),
            info: Rgb(136, 192, 208),
            success: Rgb(163, 190, 140),
            warning: Rgb(235, 203, 139),
            error: Rgb(240, 148, 158),
            badge_prod_fg: Rgb(255, 228, 232),
            badge_prod_bg: Rgb(118, 36, 48),
            badge_staging_fg: Rgb(248, 228, 182),
            badge_staging_bg: Rgb(98, 74, 28),
            badge_dev_fg: Rgb(202, 240, 238),
            badge_dev_bg: Rgb(36, 86, 94),
            badge_stale_fg: Rgb(255, 222, 228),
            badge_stale_bg: Rgb(112, 40, 52),
            find_match_bg: Rgb(235, 203, 139),
            find_match_fg: Rgb(36, 40, 50),
            find_active_bg: Rgb(232, 166, 114),
            find_active_fg: Rgb(32, 36, 44),
            diff_added_fg: Rgb(168, 206, 146),
            diff_added_bg: Rgb(44, 68, 56),
            diff_removed_fg: Rgb(244, 156, 166),
            diff_removed_bg: Rgb(86, 44, 54),
            diff_context_fg: Rgb(190, 200, 218),
            syntax_plain: Rgb(236, 239, 244),
            syntax_keyword: Rgb(148, 190, 226),
            syntax_key: Rgb(136, 192, 208),
            syntax_string: Rgb(163, 190, 140),
            syntax_number: Rgb(210, 168, 204),
            syntax_comment: Rgb(186, 196, 214),
            syntax_punctuation: Rgb(208, 216, 230),
            chart_active_stroke: Rgb(136, 192, 208),
            chart_active_fill_alpha: 34,
            chart_dlq_stroke: Rgb(235, 203, 139),
            chart_dlq_fill_alpha: 34,
            chart_neutral_stroke: Rgb(174, 186, 206),
            chart_guide: Rgb(92, 102, 122),
            chart_up_ink: Rgb(146, 202, 218),
            chart_down_ink: Rgb(168, 206, 146),
            chart_dlq_up_ink: Rgb(242, 152, 162),
        },
    },
    // 8. Gruvbox Dark (MIT — Pavel Pertsev)
    BuiltInTheme {
        id: "gruvbox-dark",
        name: "Gruvbox Dark",
        mode: ThemeMode::Dark,
        high_contrast: false,
        attribution: Some("Gruvbox Dark (MIT)"),
        palette: ThemePalette {
            bg_canvas: Rgb(40, 40, 40),
            bg_surface: Rgb(50, 48, 47),
            bg_subtle: Rgb(60, 56, 54),
            bg_input: Rgb(29, 32, 33),
            bg_modal: Rgb(46, 44, 42),
            bg_tab_bar: Rgb(32, 32, 32),
            border: Rgb(148, 138, 124),
            border_strong: Rgb(178, 166, 148),
            focus_ring: Rgb(250, 189, 47),
            text_primary: Rgb(235, 219, 178),
            text_secondary: Rgb(196, 182, 156),
            accent: Rgb(131, 165, 152),
            selection_bg: Rgb(92, 78, 52),
            selection_fg: Rgb(251, 241, 199),
            selection_muted: Rgb(228, 212, 174),
            selection_border: Rgb(250, 189, 47),
            info: Rgb(142, 192, 186),
            success: Rgb(184, 187, 38),
            warning: Rgb(250, 189, 47),
            error: Rgb(251, 132, 114),
            badge_prod_fg: Rgb(255, 228, 222),
            badge_prod_bg: Rgb(124, 28, 24),
            badge_staging_fg: Rgb(254, 232, 176),
            badge_staging_bg: Rgb(102, 68, 14),
            badge_dev_fg: Rgb(206, 238, 204),
            badge_dev_bg: Rgb(42, 82, 54),
            badge_stale_fg: Rgb(255, 220, 214),
            badge_stale_bg: Rgb(116, 34, 28),
            find_match_bg: Rgb(250, 206, 92),
            find_match_fg: Rgb(29, 32, 33),
            find_active_bg: Rgb(254, 154, 62),
            find_active_fg: Rgb(29, 32, 33),
            diff_added_fg: Rgb(184, 208, 72),
            diff_added_bg: Rgb(50, 62, 34),
            diff_removed_fg: Rgb(255, 142, 126),
            diff_removed_bg: Rgb(84, 36, 34),
            diff_context_fg: Rgb(194, 180, 154),
            syntax_plain: Rgb(235, 219, 178),
            syntax_keyword: Rgb(251, 138, 120),
            syntax_key: Rgb(142, 192, 176),
            syntax_string: Rgb(184, 198, 66),
            syntax_number: Rgb(222, 158, 184),
            syntax_comment: Rgb(190, 176, 152),
            syntax_punctuation: Rgb(212, 196, 166),
            chart_active_stroke: Rgb(142, 192, 184),
            chart_active_fill_alpha: 34,
            chart_dlq_stroke: Rgb(250, 189, 47),
            chart_dlq_fill_alpha: 34,
            chart_neutral_stroke: Rgb(178, 166, 148),
            chart_guide: Rgb(96, 88, 80),
            chart_up_ink: Rgb(148, 202, 192),
            chart_down_ink: Rgb(184, 202, 62),
            chart_dlq_up_ink: Rgb(254, 140, 120),
        },
    },
    // 9. Gruvbox Light (MIT — Pavel Pertsev)
    BuiltInTheme {
        id: "gruvbox-light",
        name: "Gruvbox Light",
        mode: ThemeMode::Light,
        high_contrast: false,
        attribution: Some("Gruvbox Light (MIT)"),
        palette: ThemePalette {
            bg_canvas: Rgb(251, 241, 199),
            bg_surface: Rgb(242, 229, 188),
            bg_subtle: Rgb(235, 219, 178),
            bg_input: Rgb(254, 248, 222),
            bg_modal: Rgb(252, 244, 210),
            bg_tab_bar: Rgb(238, 224, 184),
            border: Rgb(118, 104, 86),
            border_strong: Rgb(90, 78, 64),
            focus_ring: Rgb(7, 102, 120),
            text_primary: Rgb(50, 44, 40),
            text_secondary: Rgb(88, 76, 66),
            accent: Rgb(7, 102, 120),
            selection_bg: Rgb(202, 224, 218),
            selection_fg: Rgb(14, 48, 54),
            selection_muted: Rgb(28, 68, 74),
            selection_border: Rgb(7, 96, 112),
            info: Rgb(7, 102, 120),
            success: Rgb(76, 102, 10),
            warning: Rgb(140, 82, 6),
            error: Rgb(157, 0, 6),
            badge_prod_fg: Rgb(114, 6, 12),
            badge_prod_bg: Rgb(252, 220, 216),
            badge_staging_fg: Rgb(98, 56, 4),
            badge_staging_bg: Rgb(252, 230, 168),
            badge_dev_fg: Rgb(14, 80, 68),
            badge_dev_bg: Rgb(208, 236, 218),
            badge_stale_fg: Rgb(122, 12, 18),
            badge_stale_bg: Rgb(250, 216, 212),
            find_match_bg: Rgb(246, 214, 108),
            find_match_fg: Rgb(40, 34, 30),
            find_active_bg: Rgb(246, 160, 56),
            find_active_fg: Rgb(34, 28, 24),
            diff_added_fg: Rgb(66, 94, 8),
            diff_added_bg: Rgb(224, 236, 190),
            diff_removed_fg: Rgb(152, 10, 16),
            diff_removed_bg: Rgb(250, 218, 210),
            diff_context_fg: Rgb(92, 80, 70),
            syntax_plain: Rgb(50, 44, 40),
            syntax_keyword: Rgb(157, 0, 6),
            syntax_key: Rgb(7, 102, 120),
            syntax_string: Rgb(76, 102, 10),
            syntax_number: Rgb(134, 52, 98),
            syntax_comment: Rgb(92, 80, 70),
            syntax_punctuation: Rgb(76, 66, 58),
            chart_active_stroke: Rgb(7, 102, 120),
            chart_active_fill_alpha: 30,
            chart_dlq_stroke: Rgb(156, 74, 8),
            chart_dlq_fill_alpha: 30,
            chart_neutral_stroke: Rgb(106, 94, 78),
            chart_guide: Rgb(198, 184, 148),
            chart_up_ink: Rgb(7, 98, 116),
            chart_down_ink: Rgb(68, 96, 10),
            chart_dlq_up_ink: Rgb(157, 0, 6),
        },
    },
    // 10. One Dark Pro (MIT — Binaryify / Atom One Dark)
    BuiltInTheme {
        id: "one-dark-pro",
        name: "One Dark Pro",
        mode: ThemeMode::Dark,
        high_contrast: false,
        attribution: Some("One Dark Pro (MIT)"),
        palette: ThemePalette {
            bg_canvas: Rgb(40, 44, 52),
            bg_surface: Rgb(48, 53, 63),
            bg_subtle: Rgb(56, 62, 74),
            bg_input: Rgb(33, 37, 43),
            bg_modal: Rgb(44, 49, 58),
            bg_tab_bar: Rgb(33, 37, 43),
            border: Rgb(130, 140, 158),
            border_strong: Rgb(158, 168, 188),
            focus_ring: Rgb(97, 175, 239),
            text_primary: Rgb(220, 226, 236),
            text_secondary: Rgb(176, 186, 202),
            accent: Rgb(97, 175, 239),
            selection_bg: Rgb(52, 88, 132),
            selection_fg: Rgb(246, 250, 255),
            selection_muted: Rgb(212, 228, 248),
            selection_border: Rgb(97, 175, 239),
            info: Rgb(97, 175, 239),
            success: Rgb(152, 195, 121),
            warning: Rgb(229, 192, 123),
            error: Rgb(240, 128, 138),
            badge_prod_fg: Rgb(255, 224, 228),
            badge_prod_bg: Rgb(118, 28, 40),
            badge_staging_fg: Rgb(252, 228, 176),
            badge_staging_bg: Rgb(96, 66, 20),
            badge_dev_fg: Rgb(184, 238, 240),
            badge_dev_bg: Rgb(26, 80, 88),
            badge_stale_fg: Rgb(255, 218, 224),
            badge_stale_bg: Rgb(112, 34, 46),
            find_match_bg: Rgb(229, 202, 126),
            find_match_fg: Rgb(30, 34, 40),
            find_active_bg: Rgb(238, 166, 94),
            find_active_fg: Rgb(28, 32, 38),
            diff_added_fg: Rgb(152, 208, 124),
            diff_added_bg: Rgb(38, 66, 46),
            diff_removed_fg: Rgb(244, 140, 148),
            diff_removed_bg: Rgb(84, 38, 46),
            diff_context_fg: Rgb(176, 186, 202),
            syntax_plain: Rgb(220, 226, 236),
            syntax_keyword: Rgb(212, 144, 238),
            syntax_key: Rgb(248, 146, 156),
            syntax_string: Rgb(152, 195, 121),
            syntax_number: Rgb(224, 166, 108),
            syntax_comment: Rgb(174, 184, 200),
            syntax_punctuation: Rgb(192, 202, 218),
            chart_active_stroke: Rgb(97, 194, 232),
            chart_active_fill_alpha: 34,
            chart_dlq_stroke: Rgb(229, 192, 123),
            chart_dlq_fill_alpha: 34,
            chart_neutral_stroke: Rgb(164, 174, 190),
            chart_guide: Rgb(84, 92, 108),
            chart_up_ink: Rgb(112, 196, 242),
            chart_down_ink: Rgb(152, 204, 122),
            chart_dlq_up_ink: Rgb(244, 136, 146),
        },
    },
    // 11. GitHub Light (MIT — GitHub Primer)
    BuiltInTheme {
        id: "github-light",
        name: "GitHub Light",
        mode: ThemeMode::Light,
        high_contrast: false,
        attribution: Some("GitHub Primer Light (MIT)"),
        palette: ThemePalette {
            bg_canvas: Rgb(255, 255, 255),
            bg_surface: Rgb(246, 248, 250),
            bg_subtle: Rgb(238, 242, 246),
            bg_input: Rgb(255, 255, 255),
            bg_modal: Rgb(255, 255, 255),
            bg_tab_bar: Rgb(240, 243, 246),
            border: Rgb(118, 128, 138),
            border_strong: Rgb(88, 98, 110),
            focus_ring: Rgb(9, 105, 218),
            text_primary: Rgb(31, 35, 40),
            text_secondary: Rgb(82, 92, 102),
            accent: Rgb(9, 105, 218),
            selection_bg: Rgb(204, 228, 255),
            selection_fg: Rgb(8, 42, 92),
            selection_muted: Rgb(22, 62, 116),
            selection_border: Rgb(9, 98, 204),
            info: Rgb(9, 105, 218),
            success: Rgb(26, 116, 52),
            warning: Rgb(144, 82, 0),
            error: Rgb(186, 28, 40),
            badge_prod_fg: Rgb(126, 14, 24),
            badge_prod_bg: Rgb(255, 224, 228),
            badge_staging_fg: Rgb(106, 60, 0),
            badge_staging_bg: Rgb(255, 236, 184),
            badge_dev_fg: Rgb(12, 82, 128),
            badge_dev_bg: Rgb(216, 238, 255),
            badge_stale_fg: Rgb(134, 18, 28),
            badge_stale_bg: Rgb(255, 220, 224),
            find_match_bg: Rgb(255, 232, 144),
            find_match_fg: Rgb(31, 35, 40),
            find_active_bg: Rgb(255, 178, 66),
            find_active_fg: Rgb(24, 28, 32),
            diff_added_fg: Rgb(20, 108, 46),
            diff_added_bg: Rgb(218, 246, 224),
            diff_removed_fg: Rgb(174, 24, 36),
            diff_removed_bg: Rgb(255, 226, 228),
            diff_context_fg: Rgb(84, 94, 104),
            syntax_plain: Rgb(31, 35, 40),
            syntax_keyword: Rgb(184, 32, 46),
            syntax_key: Rgb(5, 80, 174),
            syntax_string: Rgb(10, 48, 105),
            syntax_number: Rgb(130, 68, 0),
            syntax_comment: Rgb(84, 94, 104),
            syntax_punctuation: Rgb(68, 78, 88),
            chart_active_stroke: Rgb(9, 105, 218),
            chart_active_fill_alpha: 28,
            chart_dlq_stroke: Rgb(154, 86, 0),
            chart_dlq_fill_alpha: 28,
            chart_neutral_stroke: Rgb(104, 114, 126),
            chart_guide: Rgb(208, 215, 222),
            chart_up_ink: Rgb(9, 105, 218),
            chart_down_ink: Rgb(26, 116, 52),
            chart_dlq_up_ink: Rgb(186, 28, 40),
        },
    },
    // 12. Solarized Light (MIT — Ethan Schoonover)
    BuiltInTheme {
        id: "solarized-light",
        name: "Solarized Light",
        mode: ThemeMode::Light,
        high_contrast: false,
        attribution: Some("Solarized Light (MIT)"),
        palette: ThemePalette {
            bg_canvas: Rgb(253, 246, 227),
            bg_surface: Rgb(238, 232, 213),
            bg_subtle: Rgb(230, 224, 204),
            bg_input: Rgb(255, 250, 236),
            bg_modal: Rgb(249, 243, 224),
            bg_tab_bar: Rgb(234, 228, 208),
            border: Rgb(104, 118, 120),
            border_strong: Rgb(76, 94, 100),
            focus_ring: Rgb(30, 104, 168),
            text_primary: Rgb(24, 54, 62),
            text_secondary: Rgb(68, 92, 98),
            accent: Rgb(24, 100, 162),
            selection_bg: Rgb(198, 224, 240),
            selection_fg: Rgb(10, 44, 72),
            selection_muted: Rgb(24, 66, 98),
            selection_border: Rgb(22, 94, 152),
            info: Rgb(24, 100, 162),
            success: Rgb(84, 104, 0),
            warning: Rgb(138, 86, 0),
            error: Rgb(178, 34, 32),
            badge_prod_fg: Rgb(126, 14, 16),
            badge_prod_bg: Rgb(254, 222, 218),
            badge_staging_fg: Rgb(98, 60, 0),
            badge_staging_bg: Rgb(252, 234, 174),
            badge_dev_fg: Rgb(12, 86, 80),
            badge_dev_bg: Rgb(206, 238, 230),
            badge_stale_fg: Rgb(132, 20, 22),
            badge_stale_bg: Rgb(252, 218, 214),
            find_match_bg: Rgb(244, 218, 118),
            find_match_fg: Rgb(20, 44, 50),
            find_active_bg: Rgb(242, 164, 62),
            find_active_fg: Rgb(18, 38, 44),
            diff_added_fg: Rgb(74, 96, 0),
            diff_added_bg: Rgb(224, 236, 194),
            diff_removed_fg: Rgb(166, 28, 26),
            diff_removed_bg: Rgb(252, 220, 216),
            diff_context_fg: Rgb(74, 98, 104),
            syntax_plain: Rgb(24, 54, 62),
            syntax_keyword: Rgb(84, 104, 0),
            syntax_key: Rgb(24, 100, 162),
            syntax_string: Rgb(18, 108, 100),
            syntax_number: Rgb(164, 42, 104),
            syntax_comment: Rgb(74, 98, 104),
            syntax_punctuation: Rgb(56, 82, 88),
            chart_active_stroke: Rgb(24, 108, 152),
            chart_active_fill_alpha: 30,
            chart_dlq_stroke: Rgb(154, 78, 12),
            chart_dlq_fill_alpha: 30,
            chart_neutral_stroke: Rgb(88, 108, 114),
            chart_guide: Rgb(196, 192, 172),
            chart_up_ink: Rgb(22, 98, 154),
            chart_down_ink: Rgb(78, 100, 0),
            chart_dlq_up_ink: Rgb(174, 32, 30),
        },
    },
    // 13. High Contrast Dark (WCAG AAA >= 7:1 text, >= 4.5:1 boundaries)
    BuiltInTheme {
        id: "high-contrast-dark",
        name: "High Contrast Dark",
        mode: ThemeMode::Dark,
        high_contrast: true,
        attribution: None,
        palette: ThemePalette {
            bg_canvas: Rgb(0, 0, 0),
            bg_surface: Rgb(14, 16, 20),
            bg_subtle: Rgb(22, 25, 30),
            bg_input: Rgb(0, 0, 0),
            bg_modal: Rgb(10, 12, 16),
            bg_tab_bar: Rgb(8, 10, 14),
            border: Rgb(170, 184, 198),
            border_strong: Rgb(232, 240, 248),
            focus_ring: Rgb(255, 224, 64),
            text_primary: Rgb(255, 255, 255),
            text_secondary: Rgb(212, 222, 232),
            accent: Rgb(118, 232, 255),
            selection_bg: Rgb(16, 78, 138),
            selection_fg: Rgb(255, 255, 255),
            selection_muted: Rgb(232, 244, 255),
            selection_border: Rgb(255, 224, 64),
            info: Rgb(126, 228, 255),
            success: Rgb(122, 244, 164),
            warning: Rgb(255, 220, 88),
            error: Rgb(255, 168, 168),
            badge_prod_fg: Rgb(255, 242, 244),
            badge_prod_bg: Rgb(134, 10, 28),
            badge_staging_fg: Rgb(255, 244, 200),
            badge_staging_bg: Rgb(92, 54, 0),
            badge_dev_fg: Rgb(218, 255, 248),
            badge_dev_bg: Rgb(8, 72, 72),
            badge_stale_fg: Rgb(255, 240, 242),
            badge_stale_bg: Rgb(126, 12, 32),
            find_match_bg: Rgb(255, 236, 120),
            find_match_fg: Rgb(0, 0, 0),
            find_active_bg: Rgb(255, 178, 36),
            find_active_fg: Rgb(0, 0, 0),
            diff_added_fg: Rgb(148, 255, 182),
            diff_added_bg: Rgb(8, 52, 24),
            diff_removed_fg: Rgb(255, 188, 188),
            diff_removed_bg: Rgb(78, 12, 20),
            diff_context_fg: Rgb(214, 224, 234),
            syntax_plain: Rgb(255, 255, 255),
            syntax_keyword: Rgb(128, 234, 255),
            syntax_key: Rgb(174, 214, 255),
            syntax_string: Rgb(142, 250, 174),
            syntax_number: Rgb(255, 218, 112),
            syntax_comment: Rgb(204, 216, 228),
            syntax_punctuation: Rgb(232, 240, 248),
            chart_active_stroke: Rgb(118, 232, 255),
            chart_active_fill_alpha: 32,
            chart_dlq_stroke: Rgb(255, 212, 74),
            chart_dlq_fill_alpha: 32,
            chart_neutral_stroke: Rgb(204, 216, 228),
            chart_guide: Rgb(110, 122, 134),
            chart_up_ink: Rgb(134, 236, 255),
            chart_down_ink: Rgb(138, 248, 176),
            chart_dlq_up_ink: Rgb(255, 178, 178),
        },
    },
    // 14. High Contrast Light (WCAG AAA >= 7:1 text, >= 4.5:1 boundaries)
    BuiltInTheme {
        id: "high-contrast-light",
        name: "High Contrast Light",
        mode: ThemeMode::Light,
        high_contrast: true,
        attribution: None,
        palette: ThemePalette {
            bg_canvas: Rgb(255, 255, 255),
            bg_surface: Rgb(246, 248, 250),
            bg_subtle: Rgb(238, 242, 246),
            bg_input: Rgb(255, 255, 255),
            bg_modal: Rgb(255, 255, 255),
            bg_tab_bar: Rgb(240, 244, 248),
            border: Rgb(56, 64, 74),
            border_strong: Rgb(20, 24, 30),
            focus_ring: Rgb(0, 68, 170),
            text_primary: Rgb(0, 0, 0),
            text_secondary: Rgb(36, 44, 52),
            accent: Rgb(0, 68, 168),
            selection_bg: Rgb(206, 228, 255),
            selection_fg: Rgb(0, 26, 72),
            selection_muted: Rgb(0, 38, 96),
            selection_border: Rgb(0, 56, 144),
            info: Rgb(0, 66, 152),
            success: Rgb(0, 82, 34),
            warning: Rgb(106, 54, 0),
            error: Rgb(146, 0, 16),
            badge_prod_fg: Rgb(104, 0, 14),
            badge_prod_bg: Rgb(255, 224, 228),
            badge_staging_fg: Rgb(80, 42, 0),
            badge_staging_bg: Rgb(255, 238, 184),
            badge_dev_fg: Rgb(0, 62, 66),
            badge_dev_bg: Rgb(212, 246, 244),
            badge_stale_fg: Rgb(110, 0, 18),
            badge_stale_bg: Rgb(255, 222, 226),
            find_match_bg: Rgb(255, 236, 120),
            find_match_fg: Rgb(0, 0, 0),
            find_active_bg: Rgb(255, 178, 36),
            find_active_fg: Rgb(0, 0, 0),
            diff_added_fg: Rgb(0, 76, 30),
            diff_added_bg: Rgb(224, 248, 230),
            diff_removed_fg: Rgb(134, 0, 16),
            diff_removed_bg: Rgb(255, 228, 230),
            diff_context_fg: Rgb(38, 46, 54),
            syntax_plain: Rgb(0, 0, 0),
            syntax_keyword: Rgb(104, 0, 134),
            syntax_key: Rgb(0, 62, 152),
            syntax_string: Rgb(0, 78, 30),
            syntax_number: Rgb(110, 50, 0),
            syntax_comment: Rgb(42, 50, 58),
            syntax_punctuation: Rgb(28, 34, 42),
            chart_active_stroke: Rgb(0, 72, 148),
            chart_active_fill_alpha: 24,
            chart_dlq_stroke: Rgb(118, 56, 0),
            chart_dlq_fill_alpha: 24,
            chart_neutral_stroke: Rgb(56, 64, 74),
            chart_guide: Rgb(150, 158, 168),
            chart_up_ink: Rgb(0, 66, 148),
            chart_down_ink: Rgb(0, 80, 32),
            chart_dlq_up_ink: Rgb(144, 0, 16),
        },
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_fourteen_planned_presets_exist_with_unique_ids() {
        let ids: Vec<&str> = BUILTIN_THEMES.iter().map(|t| t.id).collect();
        assert_eq!(
            ids,
            vec![
                "sift-dark",
                "sift-light",
                "catppuccin-mocha",
                "catppuccin-latte",
                "tokyo-night",
                "dracula",
                "nord",
                "gruvbox-dark",
                "gruvbox-light",
                "one-dark-pro",
                "github-light",
                "solarized-light",
                "high-contrast-dark",
                "high-contrast-light",
            ]
        );
    }

    #[test]
    fn every_builtin_preset_meets_wcag_contrast_including_composited_backgrounds() {
        let mut all_failures = Vec::new();
        for preset in &BUILTIN_THEMES {
            let report = audit_palette(&preset.palette, preset.high_contrast);
            for f in report.failures() {
                all_failures.push(format!(
                    "{}: {} ({:.2}:1 < {:.1}:1)",
                    preset.name, f.label, f.ratio, f.minimum
                ));
            }
            assert!(
                report.prod_badge_ratio >= MIN_HIGH_CONTRAST_TEXT,
                "Preset '{}' Prod badge contrast {:.2}:1 < 7.0:1",
                preset.name,
                report.prod_badge_ratio
            );
            assert!(
                report.min_boundary_ratio >= MIN_BOUNDARY_CONTRAST,
                "Preset '{}' boundary contrast {:.2}:1 < 3.0:1",
                preset.name,
                report.min_boundary_ratio
            );
            if preset.high_contrast {
                assert!(
                    report.min_text_ratio >= MIN_HIGH_CONTRAST_TEXT,
                    "High contrast preset '{}' min text {:.2}:1 < 7.0:1",
                    preset.name,
                    report.min_text_ratio
                );
            }
        }
        assert!(
            all_failures.is_empty(),
            "WCAG contrast failures:\n  {}",
            all_failures.join("\n  ")
        );
    }

    #[test]
    fn unknown_and_wrong_mode_ids_fall_back_safely_with_diagnostics() {
        let unknown = resolve_theme_for_mode(ThemeMode::Dark, "missing-preset", &[]);
        assert_eq!(unknown.theme.id, DEFAULT_DARK_THEME_ID);
        assert!(matches!(
            unknown.fallback,
            Some(ThemeFallback {
                reason: ThemeFallbackReason::UnknownId,
                ..
            })
        ));

        let wrong_mode = resolve_theme_for_mode(ThemeMode::Dark, "github-light", &[]);
        assert_eq!(wrong_mode.theme.id, DEFAULT_DARK_THEME_ID);
        assert!(matches!(
            wrong_mode.fallback,
            Some(ThemeFallback {
                reason: ThemeFallbackReason::WrongMode {
                    actual: ThemeMode::Light
                },
                ..
            })
        ));
    }

    #[test]
    fn custom_theme_json_round_trips_validates_bounds_and_reports_low_contrast() {
        let source = ResolvedTheme::from_builtin(builtin_theme("tokyo-night").unwrap());
        let json = ThemeFile::for_export(&source).to_pretty_json().unwrap();
        let parsed = parse_custom_theme_json(json.as_bytes()).unwrap();
        assert_eq!(parsed.id, "tokyo-night-custom");
        assert_eq!(parsed.mode, ThemeMode::Dark);
        assert_eq!(parsed.palette, source.palette);
        assert!(audit_palette(&parsed.palette, false).is_passing());

        // Reject reserved built-in ID.
        let mut reserved = ThemeFile::for_export(&source);
        reserved.id = "dracula".into();
        assert_eq!(
            parse_custom_theme_json(reserved.to_pretty_json().unwrap().as_bytes()),
            Err(ThemeError::ReservedId("dracula".into()))
        );

        // Reject malformed color.
        let bad_color = json.replace("#1a1b26", "not-a-color");
        assert!(matches!(
            parse_custom_theme_json(bad_color.as_bytes()),
            Err(ThemeError::Parse(_))
        ));

        // Reject oversized input.
        let huge = vec![b' '; MAX_THEME_FILE_BYTES + 1];
        assert_eq!(
            parse_custom_theme_json(&huge),
            Err(ThemeError::FileTooLarge)
        );

        // Reject non-regular file path (directory).
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            load_custom_theme_file(dir.path()),
            Err(ThemeError::InvalidPath)
        );

        // Low-contrast custom palette yields clear contrast warning diagnostic.
        let mut low = source.palette;
        low.text_primary = low.bg_canvas;
        let report = audit_palette(&low, false);
        assert!(!report.is_passing());
        assert!(report.summary().contains("Contrast warning"));
    }

    #[test]
    fn same_polarity_presets_have_distinct_fingerprints() {
        let a = ResolvedTheme::from_builtin(builtin_theme("sift-dark").unwrap());
        let b = ResolvedTheme::from_builtin(builtin_theme("dracula").unwrap());
        let c = ResolvedTheme::from_builtin(builtin_theme("tokyo-night").unwrap());
        assert_ne!(a.fingerprint(), b.fingerprint());
        assert_ne!(b.fingerprint(), c.fingerprint());
        assert_ne!(a.fingerprint(), c.fingerprint());
    }

    #[test]
    fn native_export_can_be_reimported_and_rejects_invalid_paths_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("theme.json");
        let theme = ResolvedTheme::from_builtin(builtin_theme("nord").unwrap());
        std::fs::write(&path, vec![b' '; MAX_THEME_FILE_BYTES + 1]).unwrap();
        assert_eq!(load_custom_theme_file(&path), Err(ThemeError::FileTooLarge));
        assert_eq!(save_theme_export_file(&path, &theme).unwrap(), path);
        assert_eq!(
            load_custom_theme_file(&path).unwrap().palette,
            theme.palette
        );
        assert_eq!(
            save_theme_export_file(&dir.path().join("theme.toml"), &theme),
            Err(ThemeError::InvalidPath),
        );
        let subdir = dir.path().join("directory.json");
        std::fs::create_dir(&subdir).unwrap();
        assert_eq!(
            load_custom_theme_file(&subdir),
            Err(ThemeError::InvalidPath)
        );
    }
}
