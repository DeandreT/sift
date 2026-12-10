//! Pure-Rust bounded O(N) syntax highlighting with `FrameCache` memoization and
//! composable `Find` match layering.
//!
//! Architecture:
//! - Layer 1 (`structural`): dedicated O(N) byte scanners for structured data
//!   and developer formats (JSON/JSONC, XML/SOAP/HTML, YAML, TOML/INI/.env,
//!   Hex dump, Diff/Patch, Markdown).
//! - Layer 2 (`code`): one shared table-driven O(N) byte scanner for major code
//!   languages (SQL, C#, TypeScript/JavaScript, Python, Java, Rust, Go, Shell,
//!   PowerShell).
//! - Both layers enforce strict byte (`MAX_SYNTAX_BYTES_*`) and token
//!   (`MAX_SYNTAX_TOKENS`) ceilings, degrading cleanly to plain monospace while
//!   keeping `Find` match highlights intact.

mod code;
mod structural;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use egui::Color32;
use egui::cache::{CacheTrait, ComputerMut, FrameCache};
use egui::text::{ByteIndex, LayoutJob};
use sift_core::body::{BodyFormat, MAX_INLINE_TEXT_BYTES};
use sift_core::theme::ThemePalette;

use super::payload_find::{Find, MatchHighlight};
use super::theme::{self, ThemeKey, rgb};

/// Maximum slice highlighted in the read-only Message Inspector (32 KiB).
pub const MAX_SYNTAX_BYTES_INSPECTOR: usize = MAX_INLINE_TEXT_BYTES;

/// Maximum slice highlighted in the editable Send Composer (64 KiB).
pub const MAX_SYNTAX_BYTES_COMPOSER: usize = MAX_INLINE_TEXT_BYTES * 2;

/// Maximum emitted syntax spans before cleanly degrading to plain monospace.
pub const MAX_SYNTAX_TOKENS: usize = 16_384;

/// Maximum prefix inspected during heuristic language sniffing.
const MAX_SNIFF_BYTES: usize = 2048;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SyntaxLanguage {
    Json,
    Xml,
    Yaml,
    TomlIni,
    Sql,
    CSharp,
    TypeScript,
    Python,
    Java,
    Rust,
    Go,
    Shell,
    PowerShell,
    Markdown,
    Diff,
    #[default]
    Plain,
    /// Internal automatic format for Hex view and binary session state dumps.
    HexDump,
}

impl SyntaxLanguage {
    /// Languages exposed in the Message Inspector and Send Composer dropdowns.
    pub const SELECTABLE: [Self; 16] = [
        Self::Json,
        Self::Xml,
        Self::Yaml,
        Self::TomlIni,
        Self::Sql,
        Self::CSharp,
        Self::TypeScript,
        Self::Python,
        Self::Java,
        Self::Rust,
        Self::Go,
        Self::Shell,
        Self::PowerShell,
        Self::Markdown,
        Self::Diff,
        Self::Plain,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Json => "JSON",
            Self::Xml => "XML",
            Self::Yaml => "YAML",
            Self::TomlIni => "TOML/INI",
            Self::Sql => "SQL",
            Self::CSharp => "C#",
            Self::TypeScript => "TS/JS",
            Self::Python => "Python",
            Self::Java => "Java",
            Self::Rust => "Rust",
            Self::Go => "Go",
            Self::Shell => "Shell",
            Self::PowerShell => "PowerShell",
            Self::Markdown => "Markdown",
            Self::Diff => "Diff",
            Self::Plain => "Plain",
            Self::HexDump => "Hex",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LanguageChoice {
    #[default]
    Auto,
    Explicit(SyntaxLanguage),
}

impl LanguageChoice {
    #[must_use]
    pub const fn resolve(self, detected: SyntaxLanguage) -> SyntaxLanguage {
        match self {
            Self::Auto => detected,
            Self::Explicit(lang) => lang,
        }
    }

    #[must_use]
    pub fn selected_label(self, detected: SyntaxLanguage) -> String {
        match self {
            Self::Auto => format!("Auto ({})", detected.label()),
            Self::Explicit(lang) => lang.label().to_owned(),
        }
    }

    /// Compact syntax language dropdown shared by the Message Inspector and
    /// Send Composer toolbars. Returns `true` when the selection changed.
    pub fn picker(
        ui: &mut egui::Ui,
        id_salt: impl Hash + std::fmt::Debug,
        choice: &mut Self,
        detected: SyntaxLanguage,
    ) -> bool {
        let before = *choice;
        egui::ComboBox::from_id_salt(id_salt)
            .selected_text(choice.selected_label(detected))
            .width(102.0)
            .height(380.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(choice, Self::Auto, format!("Auto ({})", detected.label()));
                ui.separator();
                for lang in SyntaxLanguage::SELECTABLE {
                    ui.selectable_value(choice, Self::Explicit(lang), lang.label());
                }
            });
        *choice != before
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TokenKind {
    Plain,
    Key,
    String,
    Number,
    Boolean,
    Null,
    Keyword,
    Type,
    Tag,
    Attribute,
    Comment,
    Directive,
    Punctuation,
    Escape,
    DiffAdded,
    DiffRemoved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

pub(super) struct TokenBuf {
    tokens: Vec<Token>,
    overflowed: bool,
}

impl TokenBuf {
    pub(super) fn with_capacity(cap: usize) -> Self {
        Self {
            tokens: Vec::with_capacity(cap.min(MAX_SYNTAX_TOKENS)),
            overflowed: false,
        }
    }

    #[inline]
    pub(super) fn overflowed(&self) -> bool {
        self.overflowed
    }

    #[inline]
    pub(super) fn push(&mut self, start: usize, end: usize, kind: TokenKind) {
        if self.overflowed || start >= end {
            return;
        }
        if let Some(last) = self.tokens.last_mut()
            && last.end == start
            && last.kind == kind
        {
            last.end = end;
            return;
        }
        if self.tokens.len() >= MAX_SYNTAX_TOKENS {
            self.overflowed = true;
            self.tokens.clear();
            return;
        }
        self.tokens.push(Token { start, end, kind });
    }

    pub(super) fn finish(self) -> Option<Vec<Token>> {
        (!self.overflowed).then_some(self.tokens)
    }
}

/// Colors used by payload layouts, including Find and diff decorations.
#[derive(Clone, Copy, Debug)]
pub struct SyntaxPalette {
    pub plain: Color32,
    pub key: Color32,
    pub string: Color32,
    pub number: Color32,
    pub boolean: Color32,
    pub null: Color32,
    pub keyword: Color32,
    pub ty: Color32,
    pub tag: Color32,
    pub attribute: Color32,
    pub comment: Color32,
    pub directive: Color32,
    pub punctuation: Color32,
    pub escape: Color32,
    pub diff_added: Color32,
    pub diff_removed: Color32,
    pub diff_added_bg: Color32,
    pub diff_removed_bg: Color32,
    pub find_inactive_bg: Color32,
    pub find_inactive_fg: Color32,
    pub find_active_bg: Color32,
    pub find_active_fg: Color32,
}

impl SyntaxPalette {
    pub const fn new(p: &ThemePalette) -> Self {
        Self {
            plain: rgb(p.syntax_plain),
            key: rgb(p.syntax_key),
            string: rgb(p.syntax_string),
            number: rgb(p.syntax_number),
            boolean: rgb(p.syntax_keyword),
            null: rgb(p.syntax_number),
            keyword: rgb(p.syntax_keyword),
            ty: rgb(p.syntax_key),
            tag: rgb(p.syntax_keyword),
            attribute: rgb(p.syntax_key),
            comment: rgb(p.syntax_comment),
            directive: rgb(p.syntax_keyword),
            punctuation: rgb(p.syntax_punctuation),
            escape: rgb(p.syntax_number),
            diff_added: rgb(p.diff_added_fg),
            diff_removed: rgb(p.diff_removed_fg),
            diff_added_bg: rgb(p.diff_added_bg),
            diff_removed_bg: rgb(p.diff_removed_bg),
            find_inactive_bg: rgb(p.find_match_bg),
            find_inactive_fg: rgb(p.find_match_fg),
            find_active_bg: rgb(p.find_active_bg),
            find_active_fg: rgb(p.find_active_fg),
        }
    }

    #[must_use]
    pub const fn color(self, kind: TokenKind) -> Color32 {
        match kind {
            TokenKind::Plain => self.plain,
            TokenKind::Key => self.key,
            TokenKind::String => self.string,
            TokenKind::Number => self.number,
            TokenKind::Boolean => self.boolean,
            TokenKind::Null => self.null,
            TokenKind::Keyword => self.keyword,
            TokenKind::Type => self.ty,
            TokenKind::Tag => self.tag,
            TokenKind::Attribute => self.attribute,
            TokenKind::Comment => self.comment,
            TokenKind::Directive => self.directive,
            TokenKind::Punctuation => self.punctuation,
            TokenKind::Escape => self.escape,
            TokenKind::DiffAdded => self.diff_added,
            TokenKind::DiffRemoved => self.diff_removed,
        }
    }
}

/// Auto-detect syntax language from `Content-Type`, decoded `BodyFormat`,
/// shebang, or bounded payload sniffing (at most 2 KiB inspected).
#[must_use]
pub fn detect_language(
    body_format: Option<BodyFormat>,
    content_type: Option<&str>,
    text: &str,
) -> SyntaxLanguage {
    if let Some(lang) = content_type.and_then(language_from_content_type) {
        return lang;
    }

    let sample = sift_core::body::bounded_text(text, MAX_SNIFF_BYTES);
    let trimmed = sample.trim_start_matches('\u{feff}').trim_start();
    match body_format {
        Some(BodyFormat::Json) => return SyntaxLanguage::Json,
        Some(BodyFormat::Xml) if !trimmed.starts_with("<#") => return SyntaxLanguage::Xml,
        _ => {}
    }

    if trimmed.is_empty() {
        return SyntaxLanguage::Plain;
    }

    if let Some(rest) = trimmed.strip_prefix("#!") {
        let first_line = rest.lines().next().unwrap_or_default().to_ascii_lowercase();
        if first_line.contains("python") {
            return SyntaxLanguage::Python;
        }
        if first_line.contains("pwsh") || first_line.contains("powershell") {
            return SyntaxLanguage::PowerShell;
        }
        if first_line.contains("node")
            || first_line.contains("deno")
            || first_line.contains("bun")
            || first_line.contains("ts-node")
        {
            return SyntaxLanguage::TypeScript;
        }
        if first_line.contains("bash")
            || first_line.contains("/sh")
            || first_line.contains(" sh")
            || first_line.contains("zsh")
            || first_line.contains("dash")
            || first_line.contains("ksh")
        {
            return SyntaxLanguage::Shell;
        }
    }

    sniff_payload(trimmed)
}

fn language_from_content_type(content_type: &str) -> Option<SyntaxLanguage> {
    let media = content_type.split(';').next()?.trim().to_ascii_lowercase();
    if media.is_empty() || media == "text/plain" || media == "application/octet-stream" {
        return None;
    }
    if media == "application/json" || media == "text/json" || media.ends_with("+json") {
        return Some(SyntaxLanguage::Json);
    }
    if media == "application/xml"
        || media == "text/xml"
        || media == "text/html"
        || media.ends_with("+xml")
    {
        return Some(SyntaxLanguage::Xml);
    }
    if media == "application/yaml"
        || media == "text/yaml"
        || media == "application/x-yaml"
        || media == "text/x-yaml"
        || media.ends_with("+yaml")
    {
        return Some(SyntaxLanguage::Yaml);
    }
    if media == "application/toml" || media == "text/toml" || media == "text/x-ini" {
        return Some(SyntaxLanguage::TomlIni);
    }
    if media == "application/sql" || media == "text/sql" || media == "text/x-sql" {
        return Some(SyntaxLanguage::Sql);
    }
    if media == "text/x-csharp" || media == "application/x-csharp" {
        return Some(SyntaxLanguage::CSharp);
    }
    if media == "application/javascript"
        || media == "text/javascript"
        || media == "application/typescript"
        || media == "text/typescript"
        || media == "application/ecmascript"
    {
        return Some(SyntaxLanguage::TypeScript);
    }
    if media == "text/x-python" || media == "application/x-python-code" {
        return Some(SyntaxLanguage::Python);
    }
    if media == "text/x-java-source" || media == "text/x-java" {
        return Some(SyntaxLanguage::Java);
    }
    if media == "text/x-rust" || media == "text/rust" {
        return Some(SyntaxLanguage::Rust);
    }
    if media == "text/x-go" {
        return Some(SyntaxLanguage::Go);
    }
    if media == "application/x-sh" || media == "text/x-shellscript" {
        return Some(SyntaxLanguage::Shell);
    }
    if media == "application/x-powershell" || media == "text/x-powershell" {
        return Some(SyntaxLanguage::PowerShell);
    }
    if media == "text/markdown" || media == "text/x-markdown" {
        return Some(SyntaxLanguage::Markdown);
    }
    if media == "text/x-diff" || media == "text/x-patch" {
        return Some(SyntaxLanguage::Diff);
    }
    None
}

#[allow(clippy::too_many_lines)]
fn sniff_payload(trimmed: &str) -> SyntaxLanguage {
    // JSON / JSONC
    if looks_like_json(trimmed) {
        return SyntaxLanguage::Json;
    }

    // XML / SOAP / HTML
    if trimmed.starts_with("<?xml")
        || trimmed.starts_with("<!DOCTYPE")
        || trimmed.starts_with("<!doctype")
        || looks_like_xml_tag(trimmed)
    {
        return SyntaxLanguage::Xml;
    }

    // Unified / git diff
    if trimmed.starts_with("diff --git ")
        || trimmed.starts_with("@@ -")
        || (trimmed.starts_with("--- ") && trimmed.contains("\n+++ "))
    {
        return SyntaxLanguage::Diff;
    }

    // Rust
    if trimmed.contains("fn main(")
        || trimmed.contains("pub fn ")
        || trimmed.contains("pub struct ")
        || trimmed.contains("use std::")
        || trimmed.contains("#[derive(")
    {
        return SyntaxLanguage::Rust;
    }

    // C#
    if trimmed.contains("using System")
        || trimmed.contains("public record ")
        || trimmed.contains("async Task<")
        || (trimmed.contains("namespace ") && trimmed.contains("public class "))
    {
        return SyntaxLanguage::CSharp;
    }

    // Java
    if trimmed.contains("import java.")
        || (trimmed.starts_with("package ")
            && trimmed.contains(';')
            && (trimmed.contains("public class ") || trimmed.contains("public interface ")))
    {
        return SyntaxLanguage::Java;
    }

    // Go
    if (trimmed.starts_with("package ") || trimmed.contains("\npackage "))
        && trimmed.contains("func ")
    {
        return SyntaxLanguage::Go;
    }

    // PowerShell
    if trimmed.contains("<#")
        || trimmed.contains("Write-Host")
        || trimmed.contains("$env:")
        || trimmed.contains("Get-Az")
        || (trimmed.contains("param(") && trimmed.contains('$'))
    {
        return SyntaxLanguage::PowerShell;
    }

    // TypeScript / JavaScript
    if trimmed.contains("export function ")
        || trimmed.contains("export default ")
        || trimmed.contains("export interface ")
        || trimmed.contains("import {")
        || (trimmed.contains("const ") && trimmed.contains(" => "))
    {
        return SyntaxLanguage::TypeScript;
    }

    // Python
    if (trimmed.starts_with("def ") || trimmed.contains("\ndef ")) && trimmed.contains("):")
        || (trimmed.starts_with("from ") && trimmed.contains(" import "))
    {
        return SyntaxLanguage::Python;
    }

    // SQL (Service Bus SQL-92 + T-SQL)
    if looks_like_sql(trimmed) {
        return SyntaxLanguage::Sql;
    }

    // Shell script without shebang
    if (trimmed.contains("export ") || trimmed.contains("echo "))
        && (trimmed.contains("\nfi") || trimmed.contains("\ndone") || trimmed.contains("$( "))
    {
        return SyntaxLanguage::Shell;
    }

    // TOML / INI / .env
    if looks_like_toml_or_env(trimmed) {
        return SyntaxLanguage::TomlIni;
    }

    // YAML
    if looks_like_yaml(trimmed) {
        return SyntaxLanguage::Yaml;
    }

    // Markdown
    if looks_like_markdown(trimmed) {
        return SyntaxLanguage::Markdown;
    }

    SyntaxLanguage::Plain
}

fn looks_like_json(trimmed: &str) -> bool {
    let mut s = trimmed;
    while let Some(rest) = s.strip_prefix("//") {
        s = rest
            .split_once('\n')
            .map_or("", |(_, tail)| tail)
            .trim_start();
    }
    if let Some(rest) = s.strip_prefix("/*") {
        s = rest
            .split_once("*/")
            .map_or("", |(_, tail)| tail)
            .trim_start();
    }
    if let Some(after_brace) = s.strip_prefix('{') {
        let next = after_brace.trim_start();
        return next.starts_with('"')
            || next.starts_with('}')
            || next.starts_with("//")
            || next.starts_with("/*");
    }
    if let Some(after_bracket) = s.strip_prefix('[') {
        let next = after_bracket.trim_start();
        return next.starts_with('{')
            || next.starts_with('[')
            || next.starts_with('"')
            || next.starts_with(']')
            || next.starts_with("true")
            || next.starts_with("false")
            || next.starts_with("null")
            || next.starts_with(|c: char| c.is_ascii_digit() || c == '-');
    }
    false
}

fn looks_like_xml_tag(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix('<') else {
        return false;
    };
    let mut bytes = rest.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_' || first == b'!') {
        return false;
    }
    rest.contains('>')
}

fn looks_like_sql(trimmed: &str) -> bool {
    let upper = trimmed.to_ascii_uppercase();
    if upper.starts_with("SELECT ") && upper.contains(" FROM ") {
        return true;
    }
    if upper.starts_with("INSERT INTO ")
        || upper.starts_with("DELETE FROM ")
        || upper.starts_with("CREATE TABLE ")
        || upper.starts_with("ALTER TABLE ")
    {
        return true;
    }
    if upper.starts_with("UPDATE ") && upper.contains(" SET ") {
        return true;
    }
    if upper.starts_with("SET ") && trimmed.contains('=') {
        return true;
    }
    (trimmed.contains("sys.") || trimmed.contains("user."))
        && (trimmed.contains('=') || upper.contains(" LIKE ") || upper.contains(" IN "))
}

fn looks_like_toml_or_env(trimmed: &str) -> bool {
    let mut section_headers = 0_usize;
    let mut assignments = 0_usize;
    let mut env_lines = 0_usize;
    for line in trimmed.lines().take(24) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && line.len() > 2 && !line.contains(' ') {
            section_headers += 1;
            continue;
        }
        let candidate = line.strip_prefix("export ").unwrap_or(line);
        if let Some((lhs, _)) = candidate.split_once('=') {
            let key = lhs.trim();
            if !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            {
                assignments += 1;
                if key
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                    && key.len() >= 2
                {
                    env_lines += 1;
                }
            }
        }
    }
    (section_headers >= 1 && assignments >= 1) || env_lines >= 2 || assignments >= 3
}

fn looks_like_yaml(trimmed: &str) -> bool {
    if trimmed.starts_with("---\n") || trimmed.starts_with("---\r\n") {
        return true;
    }
    let mut kv_lines = 0_usize;
    for line in trimmed.lines().take(20) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("- ") {
            continue;
        }
        if line.ends_with(';') || line.ends_with('{') {
            return false;
        }
        if let Some((lhs, rhs)) = line.split_once(':') {
            let key = lhs.trim();
            let valid_key = !key.is_empty()
                && !key.contains(' ')
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
            let valid_sep = rhs.is_empty() || rhs.starts_with(' ') || rhs.starts_with('\t');
            if valid_key && valid_sep {
                kv_lines += 1;
            }
        }
    }
    kv_lines >= 2
}

fn looks_like_markdown(trimmed: &str) -> bool {
    let mut has_heading = false;
    let mut has_md_feature = false;
    for line in trimmed.lines().take(24) {
        if line.starts_with("# ") || line.starts_with("## ") || line.starts_with("### ") {
            has_heading = true;
        }
        if line.starts_with("```")
            || line.starts_with("- ")
            || line.starts_with("> ")
            || (line.contains("](") && line.contains('['))
        {
            has_md_feature = true;
        }
    }
    has_heading && has_md_feature
}

/// Tokenize `text` for `language` within `max_bytes` and `MAX_SYNTAX_TOKENS`.
/// Returns `None` when `language` is `Plain`, `text` exceeds `max_bytes`, or
/// the token ceiling is exceeded — signaling a clean plain-monospace fallback.
#[must_use]
pub fn tokenize(text: &str, language: SyntaxLanguage, max_bytes: usize) -> Option<Vec<Token>> {
    if text.is_empty() || language == SyntaxLanguage::Plain || text.len() > max_bytes {
        return None;
    }
    let mut buf = TokenBuf::with_capacity((text.len() / 6).clamp(16, MAX_SYNTAX_TOKENS));
    match language {
        SyntaxLanguage::Json => structural::lex_json(text, &mut buf),
        SyntaxLanguage::Xml => structural::lex_xml(text, &mut buf),
        SyntaxLanguage::Yaml => structural::lex_yaml(text, &mut buf),
        SyntaxLanguage::TomlIni => structural::lex_toml_ini(text, &mut buf),
        SyntaxLanguage::HexDump => structural::lex_hex_dump(text, &mut buf),
        SyntaxLanguage::Diff => structural::lex_diff(text, &mut buf),
        SyntaxLanguage::Markdown => structural::lex_markdown(text, &mut buf),
        SyntaxLanguage::Sql => code::lex_code(text, &code::SQL_SPEC, &mut buf),
        SyntaxLanguage::CSharp => code::lex_code(text, &code::CSHARP_SPEC, &mut buf),
        SyntaxLanguage::TypeScript => code::lex_code(text, &code::TYPESCRIPT_SPEC, &mut buf),
        SyntaxLanguage::Python => code::lex_code(text, &code::PYTHON_SPEC, &mut buf),
        SyntaxLanguage::Java => code::lex_code(text, &code::JAVA_SPEC, &mut buf),
        SyntaxLanguage::Rust => code::lex_code(text, &code::RUST_SPEC, &mut buf),
        SyntaxLanguage::Go => code::lex_code(text, &code::GO_SPEC, &mut buf),
        SyntaxLanguage::Shell => code::lex_code(text, &code::SHELL_SPEC, &mut buf),
        SyntaxLanguage::PowerShell => code::lex_code(text, &code::POWERSHELL_SPEC, &mut buf),
        SyntaxLanguage::Plain => return None,
    }
    buf.finish()
}

/// Advance `index` by one UTF-8 scalar value in `bytes`.
#[inline]
pub(super) fn next_char_boundary(bytes: &[u8], mut index: usize) -> usize {
    if index < bytes.len() {
        index += 1;
        while index < bytes.len() && (bytes[index] & 0b1100_0000) == 0b1000_0000 {
            index += 1;
        }
    }
    index
}

/// Two-pointer merge of sorted non-overlapping syntax `tokens` and sorted
/// non-overlapping `matches` over `text` into a single `LayoutJob`.
pub(super) fn merge_tokens_and_find(
    text: &str,
    tokens: &[Token],
    matches: &[MatchHighlight],
    font_id: &egui::FontId,
    palette: SyntaxPalette,
    base_bg: Option<Color32>,
    wrap_width: f32,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;
    let len = text.len();
    if len == 0 {
        return job;
    }

    let mut pos = 0_usize;
    let mut tok_idx = 0_usize;
    let mut hit_idx = 0_usize;

    while pos < len {
        while tokens.get(tok_idx).is_some_and(|tok| tok.end <= pos) {
            tok_idx += 1;
        }
        while matches.get(hit_idx).is_some_and(|hit| hit.bytes.end <= pos) {
            hit_idx += 1;
        }

        let (kind, tok_end) = match tokens.get(tok_idx) {
            Some(tok) if tok.start <= pos => (tok.kind, tok.end.min(len)),
            Some(tok) => (TokenKind::Plain, tok.start.min(len)),
            None => (TokenKind::Plain, len),
        };

        let (hit_state, hit_end) = match matches.get(hit_idx) {
            Some(hit) if hit.bytes.start <= pos => (Some(hit.active), hit.bytes.end.min(len)),
            Some(hit) => (None, hit.bytes.start.min(len)),
            None => (None, len),
        };

        let next = tok_end.min(hit_end).max(pos + 1).min(len);
        // Ensure we never split inside a multi-byte UTF-8 character even if an
        // external caller passed unaligned ranges.
        let mut safe_next = next;
        while safe_next < len && !text.is_char_boundary(safe_next) {
            safe_next += 1;
        }

        let mut format = egui::TextFormat::simple(font_id.clone(), palette.color(kind));
        if let Some(bg) = base_bg {
            format.background = bg;
        }
        match hit_state {
            Some(true) => {
                format.color = palette.find_active_fg;
                format.background = palette.find_active_bg;
            }
            Some(false) => {
                format.color = palette.find_inactive_fg;
                format.background = palette.find_inactive_bg;
            }
            None => {}
        }

        append_coalesced(&mut job, &text[pos..safe_next], format);
        pos = safe_next;
    }
    job
}

fn append_coalesced(job: &mut LayoutJob, slice: &str, format: egui::TextFormat) {
    if slice.is_empty() {
        return;
    }
    let start = ByteIndex(job.text.len());
    job.text.push_str(slice);
    let end = ByteIndex(job.text.len());
    if let Some(last) = job.sections.last_mut()
        && last.byte_range.end == start
        && last.format == format
    {
        last.byte_range.end = end;
        return;
    }
    job.sections.push(egui::text::LayoutSection {
        leading_space: 0.0,
        byte_range: start..end,
        format,
    });
}

// ---- FrameCache memoization -------------------------------------------------

#[cfg(test)]
thread_local! {
    static CACHE_COMPUTE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static LEX_COMPUTE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Copy)]
struct LexKey<'a> {
    text: &'a str,
    hash: u64,
    language: SyntaxLanguage,
    max_bytes: usize,
}

impl Hash for LexKey<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.hash.hash(state);
        self.text.len().hash(state);
        self.language.hash(state);
        self.max_bytes.hash(state);
    }
}

/// Lexing is independent of both the palette and the viewport. Egui advances
/// `FrameCache` at the end of every viewport pass, so retain entries until the
/// bounded cache fills rather than evicting between root and detached passes.
#[derive(Default)]
struct LexCache {
    entries: HashMap<u64, Arc<[Token]>>,
    order: VecDeque<(u64, usize)>,
    spans: usize,
}

impl LexCache {
    fn get(&mut self, key: LexKey<'_>) -> Arc<[Token]> {
        const MAX_ENTRIES: usize = 1024;
        const MAX_SPANS: usize = MAX_SYNTAX_TOKENS * 8;
        let hash = egui::util::hash(key);
        if let Some(tokens) = self.entries.get(&hash) {
            return Arc::clone(tokens);
        }
        #[cfg(test)]
        LEX_COMPUTE_COUNT.with(|count| count.set(count.get() + 1));
        let tokens = tokenize(key.text, key.language, key.max_bytes).unwrap_or_default();
        let count = tokens.len();
        while self.entries.len() >= MAX_ENTRIES || self.spans + count > MAX_SPANS {
            let Some((oldest, count)) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
            self.spans -= count;
        }
        let tokens: Arc<[Token]> = tokens.into();
        self.entries.insert(hash, Arc::clone(&tokens));
        self.order.push_back((hash, count));
        self.spans += count;
        tokens
    }
}

impl CacheTrait for LexCache {
    fn update(&mut self) {}

    fn len(&self) -> usize {
        self.entries.len()
    }
}

fn cached_tokens(ctx: &egui::Context, key: LexKey<'_>) -> Arc<[Token]> {
    ctx.memory_mut(|mem| mem.caches.cache::<LexCache>().get(key))
}

#[derive(Clone, Copy)]
struct LayoutCacheKey<'a> {
    font_id: &'a egui::FontId,
    theme_key: ThemeKey,
    palette: SyntaxPalette,
    lex: LexKey<'a>,
    tokens: &'a [Token],
    wrap_width_bits: u32,
    find: Option<&'a Find>,
    find_id: u64,
    find_version: u64,
    region: usize,
    offset: usize,
    base_bg: Option<Color32>,
}

impl Hash for LayoutCacheKey<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.font_id.size.to_bits().hash(state);
        self.font_id.family.hash(state);
        self.theme_key.hash(state);
        self.lex.hash(state);
        self.wrap_width_bits.hash(state);
        self.find_id.hash(state);
        self.find_version.hash(state);
        self.region.hash(state);
        self.offset.hash(state);
        self.base_bg.hash(state);
    }
}

#[derive(Default)]
struct SyntaxLayoutComputer;

impl ComputerMut<LayoutCacheKey<'_>, LayoutJob> for SyntaxLayoutComputer {
    fn compute(&mut self, key: LayoutCacheKey<'_>) -> LayoutJob {
        #[cfg(test)]
        CACHE_COMPUTE_COUNT.with(|count| count.set(count.get() + 1));

        let matches = key
            .find
            .map(|find| find.matches_in_window(key.region, key.offset, key.lex.text.len()))
            .unwrap_or_default();
        merge_tokens_and_find(
            key.lex.text,
            key.tokens,
            &matches,
            key.font_id,
            key.palette,
            key.base_bg,
            f32::from_bits(key.wrap_width_bits),
        )
    }
}

type SyntaxLayoutCache = FrameCache<LayoutJob, SyntaxLayoutComputer>;

/// Retrieve or compute a memoized `LayoutJob` for `text` using `egui`'s
/// `FrameCache`. Idle frames perform zero re-lexing.
#[must_use]
pub(super) fn highlight_job(
    ui: &egui::Ui,
    text: &str,
    language: SyntaxLanguage,
    max_bytes: usize,
    wrap_width: f32,
    find: Option<(&Find, usize, usize)>,
    base_bg: Option<Color32>,
) -> LayoutJob {
    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
    let active = theme::current(ui.ctx());
    let lex = LexKey {
        text,
        hash: egui::util::hash(text),
        language,
        max_bytes,
    };
    let tokens = cached_tokens(ui.ctx(), lex);
    let (find_ref, region, offset, find_id, find_version) = match find {
        Some((find, region, offset)) if find.searching() => {
            (Some(find), region, offset, find.id(), find.version())
        }
        _ => (None, 0, 0, 0, 0),
    };
    let key = LayoutCacheKey {
        font_id: &font_id,
        theme_key: active.key,
        palette: SyntaxPalette::new(active.palette()),
        lex,
        tokens: &tokens,
        wrap_width_bits: wrap_width.to_bits(),
        find: find_ref,
        find_id,
        find_version,
        region,
        offset,
        base_bg,
    };
    ui.ctx()
        .memory_mut(|mem| mem.caches.cache::<SyntaxLayoutCache>().get(key).clone())
}

/// Lay out a memoized syntax-highlighted `Galley` for `egui::TextEdit`
/// layouters.
#[must_use]
pub(super) fn layout_galley(
    ui: &egui::Ui,
    text: &str,
    language: SyntaxLanguage,
    max_bytes: usize,
    wrap_width: f32,
    find: Option<(&Find, usize, usize)>,
    base_bg: Option<Color32>,
) -> Arc<egui::Galley> {
    let job = highlight_job(ui, text, language, max_bytes, wrap_width, find, base_bg);
    ui.fonts_mut(|fonts| fonts.layout_job(job))
}

/// Render pre-typed spans (such as JSON tree rows) composed with `Find`
/// highlights for the sliced window `text[offset..]`.
#[must_use]
pub(super) fn highlight_typed_spans(
    ui: &egui::Ui,
    text: &str,
    spans: &[Token],
    offset: usize,
    find: &Find,
    region: usize,
) -> LayoutJob {
    let visible = &text[offset..];
    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
    let palette = SyntaxPalette::new(theme::current(ui.ctx()).palette());
    let shifted: Vec<Token> = spans
        .iter()
        .filter_map(|tok| {
            if tok.end <= offset || tok.start >= text.len() {
                return None;
            }
            Some(Token {
                start: tok.start.saturating_sub(offset),
                end: tok.end.min(text.len()).saturating_sub(offset),
                kind: tok.kind,
            })
        })
        .collect();
    let matches = find.matches_in_window(region, offset, visible.len());
    merge_tokens_and_find(
        visible,
        &shifted,
        &matches,
        &font_id,
        palette,
        None,
        f32::INFINITY,
    )
}

#[derive(Clone, Copy)]
struct DiffLineCacheKey<'a> {
    font_id: &'a egui::FontId,
    theme_key: ThemeKey,
    palette: SyntaxPalette,
    lex: LexKey<'a>,
    tokens: &'a [Token],
    full_line: &'a str,
    prefix_bytes: usize,
    prefix_kind: TokenKind,
    base_bg: Option<Color32>,
    wrap_width_bits: u32,
    find: Option<&'a Find>,
    find_id: u64,
    find_version: u64,
    region: usize,
}

impl Hash for DiffLineCacheKey<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.font_id.size.to_bits().hash(state);
        self.font_id.family.hash(state);
        self.theme_key.hash(state);
        self.lex.hash(state);
        self.prefix_bytes.hash(state);
        self.prefix_kind.hash(state);
        self.base_bg.hash(state);
        self.wrap_width_bits.hash(state);
        self.find_id.hash(state);
        self.find_version.hash(state);
        self.region.hash(state);
    }
}

#[derive(Default)]
struct DiffLineComputer;

impl ComputerMut<DiffLineCacheKey<'_>, LayoutJob> for DiffLineComputer {
    fn compute(&mut self, key: DiffLineCacheKey<'_>) -> LayoutJob {
        #[cfg(test)]
        CACHE_COMPUTE_COUNT.with(|count| count.set(count.get() + 1));

        let prefix_len = key.prefix_bytes;
        let body = key.lex.text;

        let mut tokens = Vec::new();
        if prefix_len > 0 {
            tokens.push(Token {
                start: 0,
                end: prefix_len,
                kind: key.prefix_kind,
            });
        }
        if body == "…" {
            tokens.push(Token {
                start: prefix_len,
                end: key.full_line.len(),
                kind: TokenKind::Comment,
            });
        } else {
            for tok in key.tokens {
                tokens.push(Token {
                    start: tok.start + prefix_len,
                    end: tok.end + prefix_len,
                    kind: tok.kind,
                });
            }
        }

        let matches = key
            .find
            .map(|find| find.matches_in_window(key.region, 0, key.full_line.len()))
            .unwrap_or_default();
        merge_tokens_and_find(
            key.full_line,
            &tokens,
            &matches,
            key.font_id,
            key.palette,
            key.base_bg,
            f32::from_bits(key.wrap_width_bits),
        )
    }
}

type DiffLineCache = FrameCache<LayoutJob, DiffLineComputer>;

/// Render one Pin/Compare diff line with its gutter marker (`  `, `− `, `+ `),
/// subtle added/removed line background tint, syntax-highlighted body tokens,
/// and composable `Find` match highlights, memoized in `FrameCache`.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub(super) fn highlight_diff_line(
    ui: &egui::Ui,
    full_line: &str,
    prefix_bytes: usize,
    prefix_kind: TokenKind,
    base_bg: Option<Color32>,
    language: SyntaxLanguage,
    find: &Find,
    region: usize,
    wrap_width: f32,
) -> LayoutJob {
    let font_id = egui::TextStyle::Monospace.resolve(ui.style());
    let active = theme::current(ui.ctx());
    let prefix_bytes = prefix_bytes.min(full_line.len());
    let body = &full_line[prefix_bytes..];
    let lex = LexKey {
        text: body,
        hash: egui::util::hash(body),
        language,
        max_bytes: MAX_SYNTAX_BYTES_INSPECTOR,
    };
    let tokens = cached_tokens(ui.ctx(), lex);
    let (find_ref, find_id, find_version) = if find.searching() {
        (Some(find), find.id(), find.version())
    } else {
        (None, 0, 0)
    };
    let key = DiffLineCacheKey {
        font_id: &font_id,
        theme_key: active.key,
        palette: SyntaxPalette::new(active.palette()),
        lex,
        tokens: &tokens,
        full_line,
        prefix_bytes,
        prefix_kind,
        base_bg,
        wrap_width_bits: wrap_width.to_bits(),
        find: find_ref,
        find_id,
        find_version,
        region,
    };
    ui.ctx()
        .memory_mut(|mem| mem.caches.cache::<DiffLineCache>().get(key).clone())
}
