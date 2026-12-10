//! Layer 1: dedicated zero-dependency O(N) byte scanners for structural formats
//! (JSON/JSONC, XML/SOAP/HTML, YAML, TOML/INI/.env, Hex dump, Diff/Patch,
//! Markdown).

use super::{TokenBuf, TokenKind, next_char_boundary};

// ---- 1. JSON / JSONC --------------------------------------------------------

pub(super) fn lex_json(text: &str, out: &mut TokenBuf) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len && !out.overflowed() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' | b'\n' => {
                i += 1;
            }
            b'{' | b'}' | b'[' | b']' | b':' | b',' => {
                out.push(i, i + 1, TokenKind::Punctuation);
                i += 1;
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'/' => {
                let start = i;
                i += 2;
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                out.push(start, i, TokenKind::Comment);
            }
            b'/' if i + 1 < len && bytes[i + 1] == b'*' => {
                let start = i;
                i += 2;
                while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i = next_char_boundary(bytes, i);
                }
                i = if i + 1 < len { i + 2 } else { len };
                out.push(start, i, TokenKind::Comment);
            }
            b'"' => {
                let start = i;
                let end = scan_quoted(bytes, i, b'"', true);
                let mut look = end;
                while look < len && matches!(bytes[look], b' ' | b'\t' | b'\r' | b'\n') {
                    look += 1;
                }
                let is_key = look < len && bytes[look] == b':';
                if is_key {
                    out.push(start, end, TokenKind::Key);
                } else {
                    emit_escaped_string(bytes, start, end, TokenKind::String, out);
                }
                i = end;
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                if b == b'-' {
                    i += 1;
                }
                if i < len && bytes[i].is_ascii_digit() {
                    i = scan_number(bytes, i);
                    out.push(start, i, TokenKind::Number);
                } else {
                    out.push(start, i, TokenKind::Punctuation);
                }
            }
            b't' if bytes[i..].starts_with(b"true") && is_word_boundary(bytes, i + 4) => {
                out.push(i, i + 4, TokenKind::Boolean);
                i += 4;
            }
            b'f' if bytes[i..].starts_with(b"false") && is_word_boundary(bytes, i + 5) => {
                out.push(i, i + 5, TokenKind::Boolean);
                i += 5;
            }
            b'n' if bytes[i..].starts_with(b"null") && is_word_boundary(bytes, i + 4) => {
                out.push(i, i + 4, TokenKind::Null);
                i += 4;
            }
            _ => {
                let start = i;
                i = next_char_boundary(bytes, i);
                out.push(start, i, TokenKind::Plain);
            }
        }
    }
}

// ---- 2. XML / SOAP / HTML ---------------------------------------------------

#[allow(clippy::too_many_lines)]
pub(super) fn lex_xml(text: &str, out: &mut TokenBuf) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len && !out.overflowed() {
        let b = bytes[i];
        if b == b'<' {
            if bytes[i..].starts_with(b"<!--") {
                let start = i;
                i = find_subslice(bytes, i + 4, b"-->").map_or(len, |pos| pos + 3);
                out.push(start, i, TokenKind::Comment);
            } else if bytes[i..].starts_with(b"<![CDATA[") {
                let start = i;
                let content_start = i + 9;
                out.push(start, content_start, TokenKind::Directive);
                if let Some(close) = find_subslice(bytes, content_start, b"]]>") {
                    out.push(content_start, close, TokenKind::String);
                    out.push(close, close + 3, TokenKind::Directive);
                    i = close + 3;
                } else {
                    out.push(content_start, len, TokenKind::String);
                    i = len;
                }
            } else if bytes[i..].starts_with(b"<?") {
                i = lex_xml_pi(bytes, i, out);
            } else if bytes[i..].starts_with(b"<!") {
                let start = i;
                i += 2;
                let mut quote: Option<u8> = None;
                let mut bracket_depth = 0_usize;
                while i < len {
                    let ch = bytes[i];
                    if let Some(q) = quote {
                        if ch == q {
                            quote = None;
                        }
                        i = next_char_boundary(bytes, i);
                    } else if ch == b'"' || ch == b'\'' {
                        quote = Some(ch);
                        i += 1;
                    } else if ch == b'[' {
                        bracket_depth += 1;
                        i += 1;
                    } else if ch == b']' {
                        bracket_depth = bracket_depth.saturating_sub(1);
                        i += 1;
                    } else if ch == b'>' && bracket_depth == 0 {
                        i += 1;
                        break;
                    } else {
                        i = next_char_boundary(bytes, i);
                    }
                }
                out.push(start, i, TokenKind::Directive);
            } else {
                i = lex_xml_tag(bytes, i, out);
            }
        } else if b == b'&' {
            if let Some(end) = scan_xml_entity(bytes, i) {
                out.push(i, end, TokenKind::Escape);
                i = end;
            } else {
                out.push(i, i + 1, TokenKind::Plain);
                i += 1;
            }
        } else {
            let start = i;
            while i < len && bytes[i] != b'<' && bytes[i] != b'&' {
                i = next_char_boundary(bytes, i);
            }
            out.push(start, i, TokenKind::Plain);
        }
    }
}

fn lex_xml_pi(bytes: &[u8], start: usize, out: &mut TokenBuf) -> usize {
    let len = bytes.len();
    out.push(start, start + 2, TokenKind::Directive);
    let mut i = start + 2;
    let name_start = i;
    while i < len && is_xml_name_byte(bytes[i]) {
        i += 1;
    }
    out.push(name_start, i, TokenKind::Directive);

    while i < len && !out.overflowed() {
        if i + 1 < len && bytes[i] == b'?' && bytes[i + 1] == b'>' {
            out.push(i, i + 2, TokenKind::Directive);
            return i + 2;
        }
        i = lex_xml_attr_step(bytes, i, true, out);
    }
    i
}

fn lex_xml_tag(bytes: &[u8], start: usize, out: &mut TokenBuf) -> usize {
    let len = bytes.len();
    let mut i = start + 1;
    if i < len && bytes[i] == b'/' {
        out.push(start, start + 2, TokenKind::Punctuation);
        i += 1;
    } else {
        out.push(start, start + 1, TokenKind::Punctuation);
    }

    let name_start = i;
    while i < len && is_xml_name_byte(bytes[i]) {
        i += 1;
    }
    if i == name_start {
        // Not a valid tag opener (e.g. stray `<` in text).
        return i;
    }
    out.push(name_start, i, TokenKind::Tag);

    while i < len && !out.overflowed() {
        if bytes[i] == b'>' {
            out.push(i, i + 1, TokenKind::Punctuation);
            return i + 1;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'>' {
            out.push(i, i + 2, TokenKind::Punctuation);
            return i + 2;
        }
        if bytes[i] == b'<' {
            // Unclosed tag before next tag; bail out cleanly without swallowing.
            return i;
        }
        i = lex_xml_attr_step(bytes, i, false, out);
    }
    i
}

fn lex_xml_attr_step(bytes: &[u8], mut i: usize, in_pi: bool, out: &mut TokenBuf) -> usize {
    let len = bytes.len();
    match bytes[i] {
        b' ' | b'\t' | b'\r' | b'\n' => i + 1,
        b'=' => {
            out.push(i, i + 1, TokenKind::Punctuation);
            i + 1
        }
        b'"' | b'\'' => {
            let quote = bytes[i];
            let end = scan_quoted(bytes, i, quote, false);
            emit_xml_string_with_entities(bytes, i, end, out);
            end
        }
        b if is_xml_name_byte(b) => {
            let start = i;
            while i < len && is_xml_name_byte(bytes[i]) {
                i += 1;
            }
            out.push(start, i, TokenKind::Attribute);
            i
        }
        _ => {
            let start = i;
            i = next_char_boundary(bytes, i);
            let kind = if in_pi {
                TokenKind::Directive
            } else {
                TokenKind::Punctuation
            };
            out.push(start, i, kind);
            i
        }
    }
}

fn emit_xml_string_with_entities(bytes: &[u8], start: usize, end: usize, out: &mut TokenBuf) {
    let mut seg = start;
    let mut i = start;
    while i < end && !out.overflowed() {
        if bytes[i] == b'&'
            && let Some(ent_end) = scan_xml_entity(&bytes[..end], i)
        {
            out.push(seg, i, TokenKind::String);
            out.push(i, ent_end, TokenKind::Escape);
            i = ent_end;
            seg = ent_end;
            continue;
        }
        i = next_char_boundary(bytes, i);
    }
    out.push(seg, end, TokenKind::String);
}

fn scan_xml_entity(bytes: &[u8], start: usize) -> Option<usize> {
    let len = bytes.len();
    if start + 2 >= len || bytes[start] != b'&' {
        return None;
    }
    let mut i = start + 1;
    let limit = (start + 16).min(len);
    if bytes[i] == b'#' {
        i += 1;
        if i < limit && matches!(bytes[i], b'x' | b'X') {
            i += 1;
            let digits = i;
            while i < limit && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
            if i > digits && i < len && bytes[i] == b';' {
                return Some(i + 1);
            }
        } else {
            let digits = i;
            while i < limit && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i > digits && i < len && bytes[i] == b';' {
                return Some(i + 1);
            }
        }
        return None;
    }
    while i < limit && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'-' | b'.'))
    {
        i += 1;
    }
    if i > start + 1 && i < len && bytes[i] == b';' {
        Some(i + 1)
    } else {
        None
    }
}

#[inline]
fn is_xml_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.')
}

// ---- 3. YAML ----------------------------------------------------------------

#[allow(clippy::too_many_lines)]
pub(super) fn lex_yaml(text: &str, out: &mut TokenBuf) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut line_start = 0;

    while line_start < len && !out.overflowed() {
        let line_end = find_line_end(bytes, line_start);
        let mut i = line_start;
        while i < line_end && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i == line_end {
            line_start = next_line_start(bytes, line_end);
            continue;
        }

        // Document markers `---` and `...`
        let rest = &bytes[i..line_end];
        if (rest == b"---"
            || rest.starts_with(b"--- ")
            || rest == b"..."
            || rest.starts_with(b"... "))
            && i == line_start
        {
            out.push(i, i + 3, TokenKind::Directive);
            i += 3;
            lex_yaml_value(bytes, i, line_end, out);
            line_start = next_line_start(bytes, line_end);
            continue;
        }

        // Comment line
        if bytes[i] == b'#' {
            out.push(i, line_end, TokenKind::Comment);
            line_start = next_line_start(bytes, line_end);
            continue;
        }

        // Leading list dash `- `
        if bytes[i] == b'-' && (i + 1 == line_end || matches!(bytes[i + 1], b' ' | b'\t')) {
            out.push(i, i + 1, TokenKind::Punctuation);
            i += 1;
            while i < line_end && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
        }

        // Check for a YAML mapping key on this line.
        if let Some((key_end, colon_pos)) = find_yaml_key(bytes, i, line_end) {
            out.push(i, key_end, TokenKind::Key);
            out.push(colon_pos, colon_pos + 1, TokenKind::Punctuation);
            lex_yaml_value(bytes, colon_pos + 1, line_end, out);
        } else {
            lex_yaml_value(bytes, i, line_end, out);
        }

        line_start = next_line_start(bytes, line_end);
    }
}

fn find_yaml_key(bytes: &[u8], start: usize, line_end: usize) -> Option<(usize, usize)> {
    if start >= line_end {
        return None;
    }
    if bytes[start] == b'"' || bytes[start] == b'\'' {
        let quote = bytes[start];
        let end = scan_quoted(&bytes[..line_end], start, quote, quote == b'"');
        if end < line_end
            && bytes[end] == b':'
            && (end + 1 == line_end || matches!(bytes[end + 1], b' ' | b'\t'))
        {
            return Some((end, end));
        }
        return None;
    }
    if matches!(bytes[start], b'[' | b'{' | b'&' | b'*' | b'!' | b'#') {
        return None;
    }
    let mut i = start;
    while i < line_end {
        let b = bytes[i];
        if b == b':' && (i + 1 == line_end || matches!(bytes[i + 1], b' ' | b'\t')) {
            let mut key_end = i;
            while key_end > start && matches!(bytes[key_end - 1], b' ' | b'\t') {
                key_end -= 1;
            }
            return (key_end > start).then_some((key_end, i));
        }
        if b == b'#' && i > start && matches!(bytes[i - 1], b' ' | b'\t') {
            return None;
        }
        i = next_char_boundary(bytes, i);
    }
    None
}

fn lex_yaml_value(bytes: &[u8], mut i: usize, line_end: usize, out: &mut TokenBuf) {
    while i < line_end && !out.overflowed() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' => {
                i += 1;
            }
            b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => {
                out.push(i, line_end, TokenKind::Comment);
                return;
            }
            b'"' | b'\'' => {
                let end = scan_quoted(&bytes[..line_end], i, b, b == b'"');
                out.push(i, end, TokenKind::String);
                i = end;
            }
            b'&' | b'*' => {
                let start = i;
                i += 1;
                while i < line_end
                    && !matches!(
                        bytes[i],
                        b' ' | b'\t' | b',' | b'[' | b']' | b'{' | b'}' | b':'
                    )
                {
                    i = next_char_boundary(bytes, i);
                }
                out.push(start, i, TokenKind::Type);
            }
            b'!' => {
                let start = i;
                i += 1;
                while i < line_end && !matches!(bytes[i], b' ' | b'\t') {
                    i = next_char_boundary(bytes, i);
                }
                out.push(start, i, TokenKind::Directive);
            }
            b'|' | b'>' if i + 1 == line_end || matches!(bytes[i + 1], b'-' | b'+' | b' ') => {
                let start = i;
                i += 1;
                if i < line_end && matches!(bytes[i], b'-' | b'+') {
                    i += 1;
                }
                out.push(start, i, TokenKind::Punctuation);
            }
            b'[' | b']' | b'{' | b'}' | b',' | b':' => {
                out.push(i, i + 1, TokenKind::Punctuation);
                i += 1;
            }
            _ => {
                let start = i;
                while i < line_end
                    && !matches!(bytes[i], b',' | b'[' | b']' | b'{' | b'}')
                    && !(bytes[i] == b'#' && i > start && matches!(bytes[i - 1], b' ' | b'\t'))
                {
                    i = next_char_boundary(bytes, i);
                }
                let mut end = i;
                while end > start && matches!(bytes[end - 1], b' ' | b'\t') {
                    end -= 1;
                }
                let slice = &bytes[start..end];
                let kind = classify_yaml_scalar(slice);
                out.push(start, end, kind);
            }
        }
    }
}

fn classify_yaml_scalar(slice: &[u8]) -> TokenKind {
    if slice.eq_ignore_ascii_case(b"true")
        || slice.eq_ignore_ascii_case(b"false")
        || slice.eq_ignore_ascii_case(b"yes")
        || slice.eq_ignore_ascii_case(b"no")
    {
        return TokenKind::Boolean;
    }
    if slice == b"~" || slice.eq_ignore_ascii_case(b"null") {
        return TokenKind::Null;
    }
    if looks_like_scalar_number(slice)
        || slice.eq_ignore_ascii_case(b".inf")
        || slice.eq_ignore_ascii_case(b"-.inf")
        || slice.eq_ignore_ascii_case(b".nan")
    {
        return TokenKind::Number;
    }
    TokenKind::String
}

// ---- 4. TOML / INI / .env ---------------------------------------------------

pub(super) fn lex_toml_ini(text: &str, out: &mut TokenBuf) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut line_start = 0;

    while line_start < len && !out.overflowed() {
        let line_end = find_line_end(bytes, line_start);
        let mut i = line_start;
        while i < line_end && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i == line_end {
            line_start = next_line_start(bytes, line_end);
            continue;
        }

        // Line comment (`#` or INI `;`)
        if bytes[i] == b'#' || bytes[i] == b';' {
            out.push(i, line_end, TokenKind::Comment);
            line_start = next_line_start(bytes, line_end);
            continue;
        }

        // Section header `[section]` or `[[array.of.tables]]`
        if bytes[i] == b'[' {
            let start = i;
            let mut close = None;
            let mut j = i + 1;
            while j < line_end {
                if bytes[j] == b']' {
                    close = Some(if j + 1 < line_end && bytes[j + 1] == b']' {
                        j + 2
                    } else {
                        j + 1
                    });
                    break;
                }
                j = next_char_boundary(bytes, j);
            }
            if let Some(end) = close {
                out.push(start, end, TokenKind::Tag);
                lex_toml_value(bytes, end, line_end, out);
                line_start = next_line_start(bytes, line_end);
                continue;
            }
        }

        // Optional `.env` `export ` prefix
        if bytes[i..line_end].starts_with(b"export ") {
            out.push(i, i + 6, TokenKind::Keyword);
            i += 6;
            while i < line_end && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
        }

        // Key before `=`
        if let Some(eq_pos) = find_unquoted_byte(bytes, i, line_end, b'=') {
            let mut key_end = eq_pos;
            while key_end > i && matches!(bytes[key_end - 1], b' ' | b'\t') {
                key_end -= 1;
            }
            out.push(i, key_end, TokenKind::Key);
            out.push(eq_pos, eq_pos + 1, TokenKind::Punctuation);
            i = eq_pos + 1;
            // Handle TOML multi-line triple-quoted strings across lines cleanly.
            while i < line_end && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            if bytes[i..].starts_with(b"\"\"\"") || bytes[i..].starts_with(b"'''") {
                let delim = &bytes[i..i + 3];
                let end = find_subslice(bytes, i + 3, delim).map_or(len, |pos| pos + 3);
                out.push(i, end, TokenKind::String);
                let after_line_end = find_line_end(bytes, end);
                lex_toml_value(bytes, end, after_line_end, out);
                line_start = next_line_start(bytes, after_line_end);
                continue;
            }
            lex_toml_value(bytes, i, line_end, out);
        } else {
            lex_toml_value(bytes, i, line_end, out);
        }

        line_start = next_line_start(bytes, line_end);
    }
}

fn lex_toml_value(bytes: &[u8], mut i: usize, line_end: usize, out: &mut TokenBuf) {
    while i < line_end && !out.overflowed() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' => i += 1,
            b'#' | b';' => {
                out.push(i, line_end, TokenKind::Comment);
                return;
            }
            b'"' | b'\'' => {
                let end = scan_quoted(&bytes[..line_end], i, b, b == b'"');
                out.push(i, end, TokenKind::String);
                i = end;
            }
            b'[' | b']' | b'{' | b'}' | b',' | b'=' => {
                out.push(i, i + 1, TokenKind::Punctuation);
                i += 1;
            }
            _ => {
                let start = i;
                while i < line_end
                    && !matches!(
                        bytes[i],
                        b' ' | b'\t' | b',' | b']' | b'}' | b'#' | b';' | b'='
                    )
                {
                    i = next_char_boundary(bytes, i);
                }
                let slice = &bytes[start..i];
                let kind = if slice == b"true" || slice == b"false" {
                    TokenKind::Boolean
                } else if looks_like_scalar_number(slice) || looks_like_iso_date(slice) {
                    TokenKind::Number
                } else {
                    TokenKind::String
                };
                out.push(start, i, kind);
            }
        }
    }
}

// ---- 5. Hex Dump ------------------------------------------------------------

pub(super) fn lex_hex_dump(text: &str, out: &mut TokenBuf) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut line_start = 0;

    while line_start < len && !out.overflowed() {
        let line_end = find_line_end(bytes, line_start);
        let line = &bytes[line_start..line_end];

        // Classic Sift hex line: `00000000  48 65 6c ...  Hello.`
        // 8 hex digits + 2 spaces = 10 bytes; 16 byte slots (3*16 + 1 mid-gap + 1 pad = 50 bytes) -> col 60 is ASCII.
        if line.len() >= 10
            && line[..8].iter().all(u8::is_ascii_hexdigit)
            && line[8] == b' '
            && line[9] == b' '
        {
            out.push(line_start, line_start + 8, TokenKind::Comment);
            let mut ascii_col = 60.min(line.len());
            while ascii_col < line.len() && !text.is_char_boundary(line_start + ascii_col) {
                ascii_col += 1;
            }
            let hex_start = line_start + 10;
            let hex_end = line_start + ascii_col;
            if hex_start < hex_end {
                out.push(hex_start, hex_end, TokenKind::Plain);
            }
            if ascii_col < line.len() {
                out.push(line_start + ascii_col, line_end, TokenKind::Key);
            }
        } else if !line.is_empty() {
            // Truncation footer such as `… 32 more bytes`
            out.push(line_start, line_end, TokenKind::Comment);
        }

        line_start = next_line_start(bytes, line_end);
    }
}

// ---- 6. Diff / Patch --------------------------------------------------------

pub(super) fn lex_diff(text: &str, out: &mut TokenBuf) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut line_start = 0;

    while line_start < len && !out.overflowed() {
        let line_end = find_line_end(bytes, line_start);
        let line = &bytes[line_start..line_end];
        if !line.is_empty() {
            let kind = if line.starts_with(b"diff ")
                || line.starts_with(b"index ")
                || line.starts_with(b"--- ")
                || line.starts_with(b"+++ ")
            {
                TokenKind::Directive
            } else if line.starts_with(b"@@") {
                TokenKind::Tag
            } else if line.starts_with(b"+") {
                TokenKind::DiffAdded
            } else if line.starts_with(b"-") || line.starts_with("−".as_bytes()) {
                TokenKind::DiffRemoved
            } else {
                TokenKind::Comment
            };
            out.push(line_start, line_end, kind);
        }
        line_start = next_line_start(bytes, line_end);
    }
}

// ---- 7. Markdown ------------------------------------------------------------

pub(super) fn lex_markdown(text: &str, out: &mut TokenBuf) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut line_start = 0;
    let mut in_fence = false;

    while line_start < len && !out.overflowed() {
        let line_end = find_line_end(bytes, line_start);
        let mut i = line_start;
        while i < line_end && bytes[i] == b' ' {
            i += 1;
        }
        let trimmed = &bytes[i..line_end];

        if trimmed.starts_with(b"```") || trimmed.starts_with(b"~~~") {
            out.push(i, line_end, TokenKind::Directive);
            in_fence = !in_fence;
            line_start = next_line_start(bytes, line_end);
            continue;
        }
        if in_fence {
            out.push(line_start, line_end, TokenKind::String);
            line_start = next_line_start(bytes, line_end);
            continue;
        }

        if trimmed.starts_with(b"#") {
            let hashes = trimmed.iter().take_while(|&&b| b == b'#').count();
            if hashes <= 6 && (hashes == trimmed.len() || trimmed[hashes] == b' ') {
                out.push(i, i + hashes, TokenKind::Keyword);
                out.push(i + hashes, line_end, TokenKind::Tag);
                line_start = next_line_start(bytes, line_end);
                continue;
            }
        }

        if trimmed.starts_with(b">") {
            out.push(i, line_end, TokenKind::Comment);
            line_start = next_line_start(bytes, line_end);
            continue;
        }

        if is_markdown_hr(trimmed) {
            out.push(i, line_end, TokenKind::Punctuation);
            line_start = next_line_start(bytes, line_end);
            continue;
        }

        // List markers (`- `, `* `, `+ `, `1. `)
        if let Some(marker_end) = markdown_list_marker(bytes, i, line_end) {
            out.push(i, marker_end, TokenKind::Punctuation);
            i = marker_end;
        }

        lex_markdown_inline(bytes, i, line_end, out);
        line_start = next_line_start(bytes, line_end);
    }
}

fn lex_markdown_inline(bytes: &[u8], mut i: usize, line_end: usize, out: &mut TokenBuf) {
    // Monotonic per-line markers guarantee O(N) total work even on lines full
    // of unclosed `[` or `](` sequences.
    let mut next_close_bracket = 0_usize;
    let mut no_close_paren_after = line_end;
    while i < line_end && !out.overflowed() {
        match bytes[i] {
            b'`' => {
                let start = i;
                i += 1;
                while i < line_end && bytes[i] != b'`' {
                    i = next_char_boundary(bytes, i);
                }
                if i < line_end {
                    i += 1;
                }
                out.push(start, i, TokenKind::String);
            }
            b'[' => {
                if let Some((close_bracket, close_paren)) = scan_markdown_link(
                    bytes,
                    i,
                    line_end,
                    &mut next_close_bracket,
                    &mut no_close_paren_after,
                ) {
                    out.push(i, close_bracket + 1, TokenKind::Key);
                    out.push(close_bracket + 1, close_paren + 1, TokenKind::Attribute);
                    i = close_paren + 1;
                } else {
                    out.push(i, i + 1, TokenKind::Punctuation);
                    i += 1;
                }
            }
            b'*' if i + 1 < line_end && bytes[i + 1] == b'*' => {
                if let Some(close) = find_subslice(&bytes[..line_end], i + 2, b"**") {
                    out.push(i, close + 2, TokenKind::Keyword);
                    i = close + 2;
                } else {
                    out.push(i, i + 2, TokenKind::Plain);
                    i += 2;
                }
            }
            _ => {
                let start = i;
                i = next_char_boundary(bytes, i);
                while i < line_end && !matches!(bytes[i], b'`' | b'[' | b'*') {
                    i = next_char_boundary(bytes, i);
                }
                out.push(start, i, TokenKind::Plain);
            }
        }
    }
}

fn scan_markdown_link(
    bytes: &[u8],
    start: usize,
    line_end: usize,
    next_close_bracket: &mut usize,
    no_close_paren_after: &mut usize,
) -> Option<(usize, usize)> {
    if *next_close_bracket <= start {
        let mut j = start + 1;
        while j < line_end && bytes[j] != b']' {
            j = next_char_boundary(bytes, j);
        }
        *next_close_bracket = j;
    }
    let close_bracket = *next_close_bracket;
    if close_bracket + 2 >= line_end
        || bytes[close_bracket] != b']'
        || bytes[close_bracket + 1] != b'('
    {
        return None;
    }
    let url_start = close_bracket + 2;
    if url_start >= *no_close_paren_after {
        return None;
    }
    let mut j = url_start;
    while j < line_end && bytes[j] != b')' {
        j = next_char_boundary(bytes, j);
    }
    if j < line_end && bytes[j] == b')' {
        Some((close_bracket, j))
    } else {
        *no_close_paren_after = (*no_close_paren_after).min(url_start);
        None
    }
}

fn is_markdown_hr(trimmed: &[u8]) -> bool {
    let Some(&first) = trimmed.first() else {
        return false;
    };
    if !matches!(first, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0_usize;
    for &b in trimmed {
        if b == first {
            count += 1;
        } else if b != b' ' {
            return false;
        }
    }
    count >= 3
}

fn markdown_list_marker(bytes: &[u8], start: usize, line_end: usize) -> Option<usize> {
    if start + 1 < line_end
        && matches!(bytes[start], b'-' | b'*' | b'+')
        && bytes[start + 1] == b' '
    {
        return Some(start + 1);
    }
    let mut i = start;
    while i < line_end && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > start && i + 1 < line_end && bytes[i] == b'.' && bytes[i + 1] == b' ' {
        return Some(i + 1);
    }
    None
}

// ---- Shared structural helpers ----------------------------------------------

fn scan_quoted(bytes: &[u8], start: usize, quote: u8, allow_backslash: bool) -> usize {
    let len = bytes.len();
    let mut i = start + 1;
    while i < len {
        let b = bytes[i];
        if allow_backslash && b == b'\\' {
            i += 1;
            if i < len {
                i = next_char_boundary(bytes, i);
            }
            continue;
        }
        if b == quote {
            return i + 1;
        }
        i = next_char_boundary(bytes, i);
    }
    len
}

fn emit_escaped_string(
    bytes: &[u8],
    start: usize,
    end: usize,
    kind: TokenKind,
    out: &mut TokenBuf,
) {
    let mut seg = start;
    let mut i = start + 1;
    let body_end = end.saturating_sub(usize::from(end > start + 1 && bytes[end - 1] == b'"'));
    while i < body_end && !out.overflowed() {
        if bytes[i] == b'\\' && i + 1 < body_end {
            out.push(seg, i, kind);
            let esc_end = if bytes[i + 1] == b'u'
                && i + 6 <= body_end
                && bytes[i + 2..i + 6].iter().all(u8::is_ascii_hexdigit)
            {
                i + 6
            } else {
                next_char_boundary(bytes, i + 1)
            };
            out.push(i, esc_end, TokenKind::Escape);
            i = esc_end;
            seg = esc_end;
            continue;
        }
        i = next_char_boundary(bytes, i);
    }
    out.push(seg, end, kind);
}

fn scan_number(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    while i < len && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i < len && bytes[i] == b'.' && i + 1 < len && bytes[i + 1].is_ascii_digit() {
        i += 1;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < len && matches!(bytes[i], b'e' | b'E') {
        let exp = i;
        i += 1;
        if i < len && matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        let digits = i;
        while i < len && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == digits {
            i = exp;
        }
    }
    i
}

fn looks_like_scalar_number(slice: &[u8]) -> bool {
    if slice.is_empty() {
        return false;
    }
    let s = slice
        .strip_prefix(b"-")
        .or_else(|| slice.strip_prefix(b"+"))
        .unwrap_or(slice);
    if s.is_empty() {
        return false;
    }
    if let Some(hex) = s.strip_prefix(b"0x").or_else(|| s.strip_prefix(b"0X")) {
        return !hex.is_empty() && hex.iter().all(|b| b.is_ascii_hexdigit() || *b == b'_');
    }
    if let Some(oct) = s.strip_prefix(b"0o").or_else(|| s.strip_prefix(b"0O")) {
        return !oct.is_empty() && oct.iter().all(|b| (b'0'..=b'7').contains(b) || *b == b'_');
    }
    if let Some(bin) = s.strip_prefix(b"0b").or_else(|| s.strip_prefix(b"0B")) {
        return !bin.is_empty() && bin.iter().all(|b| matches!(b, b'0' | b'1' | b'_'));
    }
    s[0].is_ascii_digit()
        && s.iter()
            .all(|b| b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'e' | b'E' | b'+' | b'-'))
}

fn looks_like_iso_date(slice: &[u8]) -> bool {
    slice.len() >= 10
        && slice[0..4].iter().all(u8::is_ascii_digit)
        && slice[4] == b'-'
        && slice[5..7].iter().all(u8::is_ascii_digit)
        && slice[7] == b'-'
        && slice[8..10].iter().all(u8::is_ascii_digit)
}

#[inline]
fn is_word_boundary(bytes: &[u8], pos: usize) -> bool {
    bytes
        .get(pos)
        .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
}

#[inline]
fn find_line_end(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
        i += 1;
    }
    i
}

#[inline]
fn next_line_start(bytes: &[u8], line_end: usize) -> usize {
    if line_end >= bytes.len() {
        return bytes.len();
    }
    if bytes[line_end] == b'\r' && line_end + 1 < bytes.len() && bytes[line_end + 1] == b'\n' {
        line_end + 2
    } else {
        line_end + 1
    }
}

fn find_subslice(haystack: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || start + needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let mut i = start;
    let limit = haystack.len() - needle.len();
    while i <= limit {
        if haystack[i] == first && &haystack[i..i + needle.len()] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_unquoted_byte(bytes: &[u8], start: usize, end: usize, target: u8) -> Option<usize> {
    let mut i = start;
    while i < end {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            i = scan_quoted(&bytes[..end], i, b, b == b'"');
            continue;
        }
        if b == b'#' || b == b';' {
            return None;
        }
        if b == target {
            return Some(i);
        }
        i = next_char_boundary(bytes, i);
    }
    None
}
