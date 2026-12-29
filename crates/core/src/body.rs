//! Message body decoding heuristics: gzip sniff → UTF-8 → JSON/XML detection
//! → binary. Raw bytes are always preserved for save/resubmit fidelity.

use std::{borrow::Cow, io::Read as _};

pub use serde_json::Value as JsonValue;

/// Maximum text passed to an inline editor or highlighted preview at once.
/// The complete payload remains available for paging, copying, and sending.
pub const MAX_INLINE_TEXT_BYTES: usize = 32 * 1024;

const MAX_JSON_DEPTH: usize = 32;
const MAX_JSON_NODES: usize = 2048;
const MAX_XML_DEPTH: usize = MAX_JSON_DEPTH;
const MAX_XML_NODES: usize = MAX_JSON_NODES;
const MAX_XML_OUTPUT_BYTES: usize = MAX_INLINE_TEXT_BYTES * 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonPreviewError {
    TooLarge,
    TooComplex,
    Invalid,
}

impl JsonPreviewError {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::TooLarge => "body exceeds 32 KiB",
            Self::TooComplex => "JSON exceeds the nesting or node limit",
            Self::Invalid => "body is not valid JSON",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XmlFormatError {
    TooLarge,
    TooComplex,
    Invalid,
}

impl XmlFormatError {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::TooLarge => "body exceeds 32 KiB",
            Self::TooComplex => "XML exceeds the nesting or node limit",
            Self::Invalid => "body is not valid XML",
        }
    }
}

/// Parse only payloads small enough for interactive navigation. `serde_json`'s
/// recursion guard bounds the initial parse; the tighter limits also bound
/// tree rows and the indentation growth of pretty-printed previews.
pub fn bounded_json(text: &str) -> Result<JsonValue, JsonPreviewError> {
    if text.len() > MAX_INLINE_TEXT_BYTES {
        return Err(JsonPreviewError::TooLarge);
    }
    let value = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(
        |error: serde_json::Error| {
            if error.to_string().starts_with("recursion limit exceeded") {
                JsonPreviewError::TooComplex
            } else {
                JsonPreviewError::Invalid
            }
        },
    )?;
    let mut remaining = MAX_JSON_NODES;
    if fits_tree(&value, 0, &mut remaining) {
        Ok(value)
    } else {
        Err(JsonPreviewError::TooComplex)
    }
}

fn fits_tree(value: &JsonValue, depth: usize, remaining: &mut usize) -> bool {
    if depth > MAX_JSON_DEPTH || *remaining == 0 {
        return false;
    }
    *remaining -= 1;
    match value {
        JsonValue::Array(items) => items
            .iter()
            .all(|child| fits_tree(child, depth + 1, remaining)),
        JsonValue::Object(fields) => fields
            .values()
            .all(|child| fits_tree(child, depth + 1, remaining)),
        _ => true,
    }
}

/// Pretty-print JSON within the same size, depth, and node bounds used for
/// inline inspection.
pub fn pretty_json(text: &str) -> Result<String, JsonPreviewError> {
    let value = bounded_json(text)?;
    serde_json::to_string_pretty(&value).map_err(|_| JsonPreviewError::Invalid)
}

enum XmlItemKind {
    Start {
        end_index: usize,
        has_child_node: bool,
        has_non_ws_text: bool,
        raw_end: usize,
    },
    End,
    Empty,
    Text {
        is_whitespace: bool,
    },
    Inline,
    Standalone,
}

struct XmlItem<'a> {
    raw: &'a str,
    span_start: usize,
    kind: XmlItemKind,
}

/// Pretty-print XML within the same size, nesting, and node bounds used for
/// JSON previews. Preserves verbatim slices for mixed content, CDATA, entities,
/// comments, declarations, and processing instructions; rejects malformed or
/// oversized inputs without modifying them.
#[allow(clippy::too_many_lines)]
pub fn pretty_xml(text: &str) -> Result<String, XmlFormatError> {
    use quick_xml::{Reader, events::Event};

    if text.len() > MAX_INLINE_TEXT_BYTES {
        return Err(XmlFormatError::TooLarge);
    }
    let trimmed = text.trim_start_matches('\u{feff}').trim();
    if !trimmed.starts_with('<') {
        return Err(XmlFormatError::Invalid);
    }

    let mut reader = Reader::from_str(trimmed);
    reader.config_mut().check_end_names = true;
    reader.config_mut().check_comments = true;
    reader.config_mut().trim_text(false);
    reader.config_mut().expand_empty_elements = false;

    let mut items: Vec<XmlItem<'_>> = Vec::new();
    let mut open_stack: Vec<usize> = Vec::new();
    let mut root_elements = 0_usize;

    loop {
        let span_start = usize::try_from(reader.buffer_position()).unwrap_or(trimmed.len());
        let event = reader.read_event().map_err(|_| XmlFormatError::Invalid)?;
        if matches!(event, Event::Eof) {
            break;
        }
        let span_end = usize::try_from(reader.buffer_position()).unwrap_or(trimmed.len());
        let raw = trimmed
            .get(span_start..span_end)
            .ok_or(XmlFormatError::Invalid)?;

        if items.len() >= MAX_XML_NODES {
            return Err(XmlFormatError::TooComplex);
        }

        match event {
            Event::Start(start) => {
                if start.name().as_ref().is_empty() {
                    return Err(XmlFormatError::Invalid);
                }
                for attr in start.attributes() {
                    attr.map_err(|_| XmlFormatError::Invalid)?;
                }
                if let Some(&parent) = open_stack.last() {
                    if let XmlItemKind::Start { has_child_node, .. } = &mut items[parent].kind {
                        *has_child_node = true;
                    }
                } else {
                    root_elements += 1;
                    if root_elements > 1 {
                        return Err(XmlFormatError::Invalid);
                    }
                }
                if open_stack.len() >= MAX_XML_DEPTH {
                    return Err(XmlFormatError::TooComplex);
                }
                let index = items.len();
                items.push(XmlItem {
                    raw,
                    span_start,
                    kind: XmlItemKind::Start {
                        end_index: index,
                        has_child_node: false,
                        has_non_ws_text: false,
                        raw_end: span_end,
                    },
                });
                open_stack.push(index);
            }
            Event::Empty(empty) => {
                if empty.name().as_ref().is_empty() {
                    return Err(XmlFormatError::Invalid);
                }
                for attr in empty.attributes() {
                    attr.map_err(|_| XmlFormatError::Invalid)?;
                }
                if let Some(&parent) = open_stack.last() {
                    if let XmlItemKind::Start { has_child_node, .. } = &mut items[parent].kind {
                        *has_child_node = true;
                    }
                } else {
                    root_elements += 1;
                    if root_elements > 1 {
                        return Err(XmlFormatError::Invalid);
                    }
                }
                items.push(XmlItem {
                    raw,
                    span_start,
                    kind: XmlItemKind::Empty,
                });
            }
            Event::End(_) => {
                let Some(start_index) = open_stack.pop() else {
                    return Err(XmlFormatError::Invalid);
                };
                let end_index = items.len();
                if let XmlItemKind::Start {
                    end_index: slot,
                    raw_end,
                    ..
                } = &mut items[start_index].kind
                {
                    *slot = end_index;
                    *raw_end = span_end;
                }
                items.push(XmlItem {
                    raw,
                    span_start,
                    kind: XmlItemKind::End,
                });
            }
            Event::Text(_) => {
                let is_whitespace = raw
                    .bytes()
                    .all(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'));
                if !is_whitespace {
                    let Some(&parent) = open_stack.last() else {
                        return Err(XmlFormatError::Invalid);
                    };
                    if let XmlItemKind::Start {
                        has_non_ws_text, ..
                    } = &mut items[parent].kind
                    {
                        *has_non_ws_text = true;
                    }
                }
                items.push(XmlItem {
                    raw,
                    span_start,
                    kind: XmlItemKind::Text { is_whitespace },
                });
            }
            Event::GeneralRef(_) | Event::CData(_) => {
                let Some(&parent) = open_stack.last() else {
                    return Err(XmlFormatError::Invalid);
                };
                if let XmlItemKind::Start {
                    has_non_ws_text, ..
                } = &mut items[parent].kind
                {
                    *has_non_ws_text = true;
                }
                items.push(XmlItem {
                    raw,
                    span_start,
                    kind: XmlItemKind::Inline,
                });
            }
            Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_) => {
                if let Some(&parent) = open_stack.last()
                    && let XmlItemKind::Start { has_child_node, .. } = &mut items[parent].kind
                {
                    *has_child_node = true;
                }
                items.push(XmlItem {
                    raw,
                    span_start,
                    kind: XmlItemKind::Standalone,
                });
            }
            Event::Eof => break,
        }
    }

    if !open_stack.is_empty() || root_elements != 1 {
        return Err(XmlFormatError::Invalid);
    }

    let mut out = String::with_capacity(trimmed.len().min(MAX_XML_OUTPUT_BYTES));
    let mut depth = 0_usize;
    let mut index = 0_usize;
    while index < items.len() {
        let item = &items[index];
        match item.kind {
            XmlItemKind::Start {
                end_index,
                has_child_node,
                has_non_ws_text,
                raw_end,
            } => {
                push_xml_line_prefix(&mut out, depth)?;
                if has_child_node && has_non_ws_text {
                    let mixed = trimmed
                        .get(item.span_start..raw_end)
                        .ok_or(XmlFormatError::Invalid)?;
                    push_xml_bounded(&mut out, mixed)?;
                    index = end_index + 1;
                } else if !has_child_node {
                    push_xml_bounded(&mut out, item.raw)?;
                    for child in &items[(index + 1)..end_index] {
                        push_xml_bounded(&mut out, child.raw)?;
                    }
                    push_xml_bounded(&mut out, items[end_index].raw)?;
                    index = end_index + 1;
                } else {
                    push_xml_bounded(&mut out, item.raw)?;
                    depth += 1;
                    index += 1;
                }
            }
            XmlItemKind::End => {
                depth = depth.saturating_sub(1);
                push_xml_line_prefix(&mut out, depth)?;
                push_xml_bounded(&mut out, item.raw)?;
                index += 1;
            }
            XmlItemKind::Empty | XmlItemKind::Standalone => {
                push_xml_line_prefix(&mut out, depth)?;
                push_xml_bounded(&mut out, item.raw)?;
                index += 1;
            }
            XmlItemKind::Text {
                is_whitespace: true,
            } => {
                index += 1;
            }
            XmlItemKind::Text {
                is_whitespace: false,
            }
            | XmlItemKind::Inline => {
                push_xml_bounded(&mut out, item.raw)?;
                index += 1;
            }
        }
    }
    Ok(out)
}

fn push_xml_bounded(out: &mut String, slice: &str) -> Result<(), XmlFormatError> {
    if out.len().saturating_add(slice.len()) > MAX_XML_OUTPUT_BYTES {
        return Err(XmlFormatError::TooComplex);
    }
    out.push_str(slice);
    Ok(())
}

fn push_xml_line_prefix(out: &mut String, depth: usize) -> Result<(), XmlFormatError> {
    let indent = depth.saturating_mul(2);
    let extra = usize::from(!out.is_empty()) + indent;
    if out.len().saturating_add(extra) > MAX_XML_OUTPUT_BYTES {
        return Err(XmlFormatError::TooComplex);
    }
    if !out.is_empty() {
        out.push('\n');
    }
    for _ in 0..indent {
        out.push(' ');
    }
    Ok(())
}

/// Append a single `JSONPath` object member. JSON double-quoted string escaping
/// also applies to double-quoted bracket selectors in `JSONPath`.
pub fn push_jsonpath_key(path: &mut String, key: &str) {
    let mut bytes = key.bytes();
    if bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        path.push('.');
        path.push_str(key);
    } else {
        path.push('[');
        path.push_str(&JsonValue::String(key.to_owned()).to_string());
        path.push(']');
    }
}

/// A borrowed prefix, capped in bytes without splitting a UTF-8 character.
#[must_use]
pub fn bounded_text(text: &str, max_bytes: usize) -> &str {
    let mut end = text.len().min(max_bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Classify text without allocating a JSON tree or a formatted copy.
/// Used when importing text payloads whose exact bytes will be sent.
#[must_use]
pub fn text_format(text: &str) -> BodyFormat {
    if looks_binary(text) {
        return BodyFormat::Binary;
    }
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        let mut decoder = serde_json::Deserializer::from_str(trimmed);
        if <serde::de::IgnoredAny as serde::Deserialize>::deserialize(&mut decoder).is_ok()
            && decoder.end().is_ok()
        {
            return BodyFormat::Json;
        }
    }
    if trimmed.starts_with('<') {
        return BodyFormat::Xml;
    }
    if text.is_empty() {
        BodyFormat::Empty
    } else {
        BodyFormat::Text
    }
}

/// What the decoder concluded about a body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyFormat {
    Json,
    Xml,
    Text,
    Binary,
    Empty,
    /// AMQP value/sequence body (not raw bytes); text is a rendered preview.
    AmqpValue,
}

impl BodyFormat {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Json => "JSON",
            Self::Xml => "XML",
            Self::Text => "text",
            Self::Binary => "binary",
            Self::Empty => "empty",
            Self::AmqpValue => "AMQP value",
        }
    }
}

/// A decoded message body: original bytes plus a textual rendering when the
/// content is text-like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedBody {
    pub format: BodyFormat,
    /// Present for text-like formats; small JSON and XML are pretty-printed,
    /// while large or malformed payloads retain their source text for bounded
    /// display.
    pub text: Option<String>,
    /// The original (pre-gzip-decompression) bytes.
    pub bytes: Vec<u8>,
    /// True for gzip-compressed payloads. If present, `text` reflects
    /// decompressed content.
    pub gzipped: bool,
    gzip_source_len: Result<Option<usize>, JsonPreviewError>,
}

/// Cap for gzip decompression so a malicious payload can't balloon memory.
const MAX_DECOMPRESSED: u64 = 64 * 1024 * 1024;

impl DecodedBody {
    #[must_use]
    pub fn empty() -> Self {
        Self {
            format: BodyFormat::Empty,
            text: None,
            bytes: Vec::new(),
            gzipped: false,
            gzip_source_len: Ok(None),
        }
    }

    /// Wrap a rendered AMQP value/sequence body (no raw bytes available).
    #[must_use]
    pub fn amqp_value(rendered: String) -> Self {
        Self {
            format: BodyFormat::AmqpValue,
            text: Some(rendered),
            bytes: Vec::new(),
            gzipped: false,
            gzip_source_len: Ok(None),
        }
    }

    /// Preserve gzip bytes without inflating them or offering a text view.
    #[must_use]
    pub fn opaque_gzip(bytes: Vec<u8>) -> Self {
        Self {
            format: BodyFormat::Binary,
            text: None,
            bytes,
            gzipped: true,
            gzip_source_len: Ok(None),
        }
    }

    /// Size of the raw payload in bytes.
    #[must_use]
    pub fn size(&self) -> usize {
        self.bytes.len()
    }

    /// Whether gzip decompression yielded only an incomplete source preview.
    #[must_use]
    pub fn gzip_source_incomplete(&self) -> bool {
        self.gzip_source_len.is_err()
    }

    /// Whether the displayed text differs from a small JSON or XML source
    /// after decoding. This only reinflates gzip inputs eligible for formatting.
    #[must_use]
    pub fn text_is_formatted(&self) -> bool {
        if !matches!(self.format, BodyFormat::Json | BodyFormat::Xml) {
            return false;
        }
        let source = match self.gzip_source_len {
            Ok(Some(len)) if len <= MAX_INLINE_TEXT_BYTES + 3 => {
                self.gzip_inline_text(len).ok().flatten()
            }
            Ok(None) if !self.gzipped && self.size() <= MAX_INLINE_TEXT_BYTES + 3 => {
                std::str::from_utf8(&self.bytes).ok().map(Cow::Borrowed)
            }
            _ => None,
        };
        source.is_some_and(|source| {
            let original = source.strip_prefix('\u{feff}').unwrap_or(&source);
            self.text.as_deref() != Some(original)
        })
    }

    /// Original UTF-8 where available. Large uncompressed bodies already
    /// use source text; avoid revalidating those bytes on every viewer frame.
    #[must_use]
    pub fn raw_text(&self) -> Option<&str> {
        let text = self.text.as_deref()?;
        if !self.gzipped && !self.bytes.is_empty() && self.bytes.len() <= MAX_INLINE_TEXT_BYTES {
            std::str::from_utf8(&self.bytes).ok().or(Some(text))
        } else {
            Some(text)
        }
    }

    /// Inspect source text rather than applying the input limit to a
    /// pretty-printed preview. Reinflate gzip only up to the inspection limit.
    pub fn bounded_source_text(&self) -> Result<Option<Cow<'_, str>>, JsonPreviewError> {
        if self.bytes.len() > MAX_INLINE_TEXT_BYTES {
            return Err(JsonPreviewError::TooLarge);
        }
        let Some(text) = self.raw_text() else {
            return Ok(None);
        };
        if !self.gzipped {
            return if text.len() <= MAX_INLINE_TEXT_BYTES {
                Ok(Some(Cow::Borrowed(text)))
            } else {
                Err(JsonPreviewError::TooLarge)
            };
        }
        self.gzip_inline_text(MAX_INLINE_TEXT_BYTES)
    }

    /// Return the complete unformatted source for a comparison. Large readable
    /// bodies already retain source text; a capped gzip prefix is never a full
    /// comparison input.
    pub fn complete_source_text(&self) -> Result<Option<Cow<'_, str>>, JsonPreviewError> {
        let gzip_len = self.gzip_source_len?;
        let Some(text) = self.raw_text() else {
            return Ok(None);
        };
        match gzip_len {
            // Classification strips a three-byte BOM before deciding whether
            // to pretty-print, so recover source text on either side of that boundary.
            Some(len) if len <= MAX_INLINE_TEXT_BYTES + 3 => self.gzip_inline_text(len),
            Some(len) if len != text.len() => {
                // Large decoded text only strips a UTF-8 BOM. Restore it for
                // a byte-exact comparison of the complete source.
                Ok(Some(Cow::Owned(format!("\u{feff}{text}"))))
            }
            None if self.bytes.starts_with(b"\xef\xbb\xbf") => {
                Ok(std::str::from_utf8(&self.bytes).ok().map(Cow::Borrowed))
            }
            _ => Ok(Some(Cow::Borrowed(text))),
        }
    }

    fn gzip_inline_text(&self, limit: usize) -> Result<Option<Cow<'_, str>>, JsonPreviewError> {
        let mut bytes = Vec::new();
        flate2::read::GzDecoder::new(self.bytes.as_slice())
            .take((limit + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| JsonPreviewError::Invalid)?;
        if bytes.len() > limit {
            return Err(JsonPreviewError::TooLarge);
        }
        String::from_utf8(bytes)
            .map(|text| Some(Cow::Owned(text)))
            .map_err(|_| JsonPreviewError::Invalid)
    }
}

/// Interpret `text` as base64 and decode it, then classify the result like
/// any other body (JSON/XML/text/binary). Accepts standard and URL-safe
/// alphabets and ignores surrounding whitespace/newlines.
pub fn decode_base64(text: &str) -> Result<DecodedBody, String> {
    base64_bytes(text).map(decode).map_err(str::to_owned)
}

pub(crate) fn base64_bytes(text: &str) -> Result<Vec<u8>, &'static str> {
    use base64::Engine as _;

    let trimmed: String = text.split_whitespace().collect();
    if trimmed.is_empty() {
        return Err("nothing to decode");
    }
    let engines = [
        base64::engine::general_purpose::STANDARD,
        base64::engine::general_purpose::URL_SAFE,
    ];
    for engine in engines {
        if let Ok(bytes) = engine.decode(trimmed.as_bytes()) {
            return Ok(bytes);
        }
    }
    Err("not valid base64")
}

/// Detect whether `text` is plausibly a base64-wrapped payload and return the
/// decoded body if so. Stricter than [`decode_base64`]: short strings and
/// decodes that yield binary noise are rejected, so ordinary words that
/// happen to be valid base64 don't count.
#[must_use]
pub fn detect_base64(text: &str) -> Option<DecodedBody> {
    let trimmed: String = text.split_whitespace().collect();
    if trimmed.len() < 8 {
        return None;
    }
    decode_base64(&trimmed).ok().filter(|d| d.text.is_some())
}

/// Whether the bytes start with the gzip signature, without validating the stream.
#[must_use]
pub fn has_gzip_signature(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x1f, 0x8b])
}

/// Decode raw `Data`-section bytes.
#[must_use]
pub fn decode(bytes: Vec<u8>) -> DecodedBody {
    if bytes.is_empty() {
        return DecodedBody::empty();
    }

    // Gzip magic-number sniff; also covers senders that mark compression via
    // a Content-Encoding application property.
    if bytes.len() > 2 && has_gzip_signature(&bytes) {
        let mut decoder = flate2::bufread::GzDecoder::new(bytes.as_slice()).take(MAX_DECOMPRESSED);
        let mut inflated = Vec::new();
        if decoder.read_to_end(&mut inflated).is_ok() {
            let tail = if decoder.limit() == 0 {
                // The inspector can still display the capped prefix, but
                // Compare needs to distinguish it from an exact-limit body.
                decoder.get_mut().read(&mut [0; 1])
            } else {
                Ok(0)
            };
            let gzip_source_len = match tail {
                Ok(0) if decoder.get_ref().get_ref().is_empty() => Ok(Some(inflated.len())),
                Ok(0) | Err(_) => Err(JsonPreviewError::Invalid),
                Ok(_) => Err(JsonPreviewError::TooLarge),
            };
            let (format, text) = classify(&inflated);
            return DecodedBody {
                format,
                text,
                bytes,
                gzipped: true,
                gzip_source_len,
            };
        }
    }

    let (format, text) = classify(&bytes);
    DecodedBody {
        format,
        text,
        bytes,
        gzipped: false,
        gzip_source_len: Ok(None),
    }
}

/// Decode only the prefix needed by headless loaded-row search. The caller
/// retains the full wire body separately for exports.
#[must_use]
pub fn decode_search_prefix(bytes: &[u8]) -> DecodedBody {
    use crate::triage::MAX_BODY_SEARCH_BYTES;

    if bytes.is_empty() {
        return DecodedBody::empty();
    }
    let gzipped = bytes.starts_with(b"\x1f\x8b");
    let mut inflated = Vec::new();
    let prefix = if gzipped {
        let result = flate2::read::GzDecoder::new(bytes)
            .take(MAX_BODY_SEARCH_BYTES as u64)
            .read_to_end(&mut inflated);
        if result.is_err() {
            return DecodedBody::empty();
        }
        &inflated[..]
    } else {
        &bytes[..bytes.len().min(MAX_BODY_SEARCH_BYTES)]
    };
    let prefix = match std::str::from_utf8(prefix) {
        Err(error) if error.error_len().is_none() => &prefix[..error.valid_up_to()],
        _ => prefix,
    };
    let (format, text) = classify(prefix);
    DecodedBody {
        format,
        text,
        bytes: if gzipped { Vec::new() } else { prefix.to_vec() },
        gzipped,
        gzip_source_len: Ok(None),
    }
}

/// Classify a byte payload as JSON / XML / plain text / binary.
fn classify(bytes: &[u8]) -> (BodyFormat, Option<String>) {
    let Ok(text) = std::str::from_utf8(strip_bom(bytes)) else {
        return (BodyFormat::Binary, None);
    };
    if looks_binary(text) {
        return (BodyFormat::Binary, None);
    }

    // Large JSON is validated by a streaming visitor and displayed verbatim.
    // Building/pretty-printing a Value can multiply memory and text layout.
    if text.len() > MAX_INLINE_TEXT_BYTES {
        return (text_format(text), Some(text.to_owned()));
    }

    let trimmed = text.trim_start();
    if trimmed.starts_with(['{', '[']) {
        return match bounded_json(trimmed) {
            Ok(value) => {
                let pretty =
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| text.to_owned());
                (BodyFormat::Json, Some(pretty))
            }
            Err(_) => (text_format(text), Some(text.to_owned())),
        };
    }
    if trimmed.starts_with('<') {
        return match pretty_xml(trimmed) {
            Ok(pretty) => (BodyFormat::Xml, Some(pretty)),
            Err(_) => (BodyFormat::Xml, Some(text.to_owned())),
        };
    }
    (BodyFormat::Text, Some(text.to_owned()))
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

/// Valid UTF-8 can still be binary in practice (e.g. WCF binary XML that
/// happens to decode); control-character density is the tiebreaker.
fn looks_binary(text: &str) -> bool {
    let control = text
        .chars()
        .take(512)
        .filter(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        .count();
    control > 2
}

/// Render a classic hex dump (offset, hex bytes, ASCII) for binary bodies.
#[must_use]
pub fn hex_dump(bytes: &[u8], max_bytes: usize) -> String {
    let shown = &bytes[..bytes.len().min(max_bytes)];
    let mut out = hex_lines(shown, 0);
    if bytes.len() > max_bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "… {} more bytes", bytes.len() - max_bytes);
    }
    out
}

/// Render a slice of a hex dump with the original byte offset.
#[must_use]
pub fn hex_lines(shown: &[u8], offset: usize) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(shown.len().div_ceil(16) * 77);
    for (i, chunk) in shown.chunks(16).enumerate() {
        let _ = write!(out, "{:08x}  ", offset + i * 16);
        for j in 0..16 {
            match chunk.get(j) {
                Some(b) => {
                    let _ = write!(out, "{b:02x} ");
                }
                None => out.push_str("   "),
            }
            if j == 7 {
                out.push(' ');
            }
        }
        out.push(' ');
        for b in chunk {
            out.push(if (0x20..0x7f).contains(b) {
                *b as char
            } else {
                '.'
            });
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_body() {
        assert_eq!(decode(Vec::new()).format, BodyFormat::Empty);
    }

    #[test]
    fn json_is_detected_and_pretty_printed() {
        let decoded = decode(br#"{"order":42,"items":["a","b"]}"#.to_vec());
        assert_eq!(decoded.format, BodyFormat::Json);
        let text = decoded.text.unwrap();
        assert!(text.contains("\"order\": 42"));
        assert!(text.contains('\n'));
    }

    #[test]
    fn invalid_json_starting_with_brace_falls_back_to_text() {
        let decoded = decode(b"{not json at all".to_vec());
        assert_eq!(decoded.format, BodyFormat::Text);
    }

    #[test]
    fn xml_is_detected() {
        let decoded = decode(b"<order id=\"42\"><item/></order>".to_vec());
        assert_eq!(decoded.format, BodyFormat::Xml);
    }

    #[test]
    fn bom_is_stripped() {
        let decoded = decode(b"\xef\xbb\xbf{\"a\":1}".to_vec());
        assert_eq!(decoded.format, BodyFormat::Json);
        assert_eq!(decoded.raw_text(), Some("\u{feff}{\"a\":1}"));
    }

    #[test]
    fn binary_is_detected() {
        let decoded = decode(vec![0x00, 0x01, 0x02, 0xff, 0xfe, 0x40]);
        assert_eq!(decoded.format, BodyFormat::Binary);
        assert!(decoded.text.is_none());
    }

    #[test]
    fn gzip_payload_is_inflated_and_classified() {
        use std::io::Write as _;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(br#"{"compressed":true}"#).unwrap();
        let gz = encoder.finish().unwrap();

        let decoded = decode(gz.clone());
        assert!(decoded.gzipped);
        assert_eq!(decoded.format, BodyFormat::Json);
        // Raw bytes stay compressed for fidelity.
        assert_eq!(decoded.bytes, gz);
        assert_eq!(
            decoded.complete_source_text(),
            Ok(Some(Cow::Owned(r#"{"compressed":true}"#.into())))
        );

        let joined = decode([gz.clone(), gz].concat());
        assert_eq!(
            joined.complete_source_text(),
            Err(JsonPreviewError::Invalid)
        );
    }

    #[test]
    fn compressed_json_tree_uses_the_source_size_not_pretty_printed_size() {
        use std::io::Write as _;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let source = format!("{}{}0{}", "[".repeat(24), "0,".repeat(800), "]".repeat(24));
        encoder.write_all(source.as_bytes()).expect("gzip input");
        let body = decode(encoder.finish().expect("gzip finished"));
        assert!(body.text.as_ref().expect("JSON preview").len() > MAX_INLINE_TEXT_BYTES);
        let text = body
            .bounded_source_text()
            .expect("source fits the limit")
            .expect("text");
        assert_eq!(text, source);
        assert!(bounded_json(&text).is_ok());
    }

    #[test]
    fn comparison_source_distinguishes_exact_gzip_limit_from_an_incomplete_prefix() {
        for extra in [0, 1] {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            std::io::copy(
                &mut std::io::repeat(b'a').take(MAX_DECOMPRESSED + extra),
                &mut encoder,
            )
            .expect("synthetic gzip body");
            let body = decode(encoder.finish().expect("gzip trailer"));
            let limit = usize::try_from(MAX_DECOMPRESSED).expect("limit fits usize");
            assert_eq!(body.text.as_ref().map(String::len), Some(limit));

            match body.complete_source_text() {
                Ok(Some(Cow::Borrowed(text))) => {
                    assert_eq!(extra, 0);
                    assert_eq!(text.len(), limit);
                }
                Err(JsonPreviewError::TooLarge) => assert_eq!(extra, 1),
                _ => panic!("expected a borrowed complete body or a size error"),
            }
        }
    }

    #[test]
    fn base64_decodes_and_reclassifies() {
        // base64 of {"a":1}
        let decoded = decode_base64("eyJhIjoxfQ==").unwrap();
        assert_eq!(decoded.format, BodyFormat::Json);
        assert!(decoded.text.unwrap().contains("\"a\": 1"));
    }

    #[test]
    fn base64_tolerates_whitespace_and_rejects_garbage() {
        assert!(decode_base64("eyJhIjox\n  fQ==").is_ok());
        assert!(decode_base64("not base64!!!").is_err());
        assert!(decode_base64("   ").is_err());
    }

    #[test]
    fn detect_base64_finds_wrapped_payloads_only() {
        // base64 of {"a":1} — a real wrapped payload.
        assert!(detect_base64("eyJhIjoxfQ==").is_some());
        // Ordinary text is not flagged.
        assert!(detect_base64("plain text body").is_none());
        // Too short, even though 'test' is valid base64.
        assert!(detect_base64("test").is_none());
        // Valid base64 that decodes to binary noise is not flagged.
        assert!(detect_base64("ABCDEFGHIJKL").is_none());
    }

    #[test]
    fn hex_dump_shape() {
        let dump = hex_dump(&[0x48, 0x65, 0x6c, 0x6c, 0x6f, 0x00], 1024);
        assert!(dump.starts_with("00000000  48 65 6c 6c 6f 00"));
        assert!(dump.contains("Hello."));
    }

    #[test]
    fn hex_dump_truncates() {
        let dump = hex_dump(&[0u8; 64], 32);
        assert!(dump.contains("… 32 more bytes"));
    }

    #[test]
    fn large_json_is_validated_without_expanding_or_changing_its_text() {
        let text = format!("{{\"data\":\"{}\"}}", "x".repeat(1_400_000));
        let decoded = decode(text.clone().into_bytes());
        assert_eq!(decoded.format, BodyFormat::Json);
        assert_eq!(decoded.text.as_deref(), Some(text.as_str()));
        assert_eq!(decoded.bytes, text.as_bytes());
        assert_eq!(text_format(&(text + "trailing garbage")), BodyFormat::Text);
    }

    #[test]
    fn bounded_preview_respects_utf8_boundaries() {
        assert_eq!(bounded_text("a🦀b", 4), "a");
        assert_eq!(bounded_text("a🦀b", 5), "a🦀");
        assert_eq!(bounded_text("a🦀b", 0), "");
    }

    #[test]
    fn json_preview_checks_source_size_depth_and_node_count() {
        assert_eq!(bounded_json("null"), Ok(JsonValue::Null));
        assert_eq!(bounded_json("{\"id\":"), Err(JsonPreviewError::Invalid));
        assert_eq!(
            bounded_json(&" ".repeat(MAX_INLINE_TEXT_BYTES + 1)),
            Err(JsonPreviewError::TooLarge)
        );
        for depth in [MAX_JSON_DEPTH + 1, 150] {
            let nested = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
            assert_eq!(bounded_json(&nested), Err(JsonPreviewError::TooComplex));
            assert_eq!(
                decode(nested.as_bytes().to_vec()).text.as_deref(),
                Some(nested.as_str())
            );
        }
        let wide = format!("[{}0]", "0,".repeat(MAX_JSON_NODES));
        assert_eq!(bounded_json(&wide), Err(JsonPreviewError::TooComplex));
    }

    #[test]
    fn xml_is_detected_and_pretty_printed_while_preserving_raw_bytes() {
        let raw = br#"<?xml version="1.0" encoding="UTF-8"?><soap:Envelope xmlns:soap="http://schemas.xmlsoap.org/soap/envelope/"><soap:Body><!-- order --><Order id="42"><Name>Widget &amp; Co</Name><Note><![CDATA[<raw & text>]]></Note><Mixed>Hello <b>world</b>!</Mixed><Empty/></Order></soap:Body></soap:Envelope>"#;
        let decoded = decode(raw.to_vec());
        assert_eq!(decoded.format, BodyFormat::Xml);
        assert_eq!(decoded.bytes, raw);
        assert_eq!(
            decoded.raw_text(),
            Some(std::str::from_utf8(raw).expect("valid UTF-8"))
        );
        let expected = concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
            "<soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\">\n",
            "  <soap:Body>\n",
            "    <!-- order -->\n",
            "    <Order id=\"42\">\n",
            "      <Name>Widget &amp; Co</Name>\n",
            "      <Note><![CDATA[<raw & text>]]></Note>\n",
            "      <Mixed>Hello <b>world</b>!</Mixed>\n",
            "      <Empty/>\n",
            "    </Order>\n",
            "  </soap:Body>\n",
            "</soap:Envelope>"
        );
        assert_eq!(decoded.text.as_deref(), Some(expected));
    }

    #[test]
    fn xml_pretty_print_enforces_size_depth_node_and_validity_bounds() {
        let large = format!(
            "<root><data>{}</data></root>",
            "x".repeat(MAX_INLINE_TEXT_BYTES)
        );
        assert_eq!(pretty_xml(&large), Err(XmlFormatError::TooLarge));
        let decoded = decode(large.clone().into_bytes());
        assert_eq!(decoded.format, BodyFormat::Xml);
        assert_eq!(decoded.text.as_deref(), Some(large.as_str()));
        assert_eq!(decoded.bytes, large.as_bytes());

        let deep = format!(
            "{}x{}",
            "<a>".repeat(MAX_XML_DEPTH + 1),
            "</a>".repeat(MAX_XML_DEPTH + 1)
        );
        assert_eq!(pretty_xml(&deep), Err(XmlFormatError::TooComplex));
        assert_eq!(
            decode(deep.clone().into_bytes()).text.as_deref(),
            Some(deep.as_str())
        );

        let wide = format!("<r>{}</r>", "<i/>".repeat(MAX_XML_NODES));
        assert_eq!(pretty_xml(&wide), Err(XmlFormatError::TooComplex));

        for invalid in [
            "<order><item></order>",
            "<order bad attr/>",
            "<a/><b/>",
            "<unclosed>",
            "<a/>trailing",
            "plain text",
        ] {
            assert_eq!(
                pretty_xml(invalid),
                Err(XmlFormatError::Invalid),
                "{invalid}"
            );
        }

        // BOM is stripped for pretty preview while raw_text() preserves original bytes.
        let with_bom = b"\xef\xbb\xbf<order><id>1</id></order>";
        let decoded = decode(with_bom.to_vec());
        assert_eq!(decoded.format, BodyFormat::Xml);
        assert_eq!(
            decoded.text.as_deref(),
            Some("<order>\n  <id>1</id>\n</order>")
        );
        assert_eq!(
            decoded.raw_text(),
            Some("\u{feff}<order><id>1</id></order>")
        );
    }

    #[test]
    fn jsonpath_uses_dot_names_and_quoted_bracket_selectors() {
        let mut path = "$".to_owned();
        push_jsonpath_key(&mut path, "order");
        push_jsonpath_key(&mut path, "_items2");
        path.push_str("[0]");
        for key in ["", "2sku", "sku.color", "a\"b\\c\n\t", "🦀"] {
            push_jsonpath_key(&mut path, key);
        }
        assert_eq!(
            path,
            r#"$.order._items2[0][""]["2sku"]["sku.color"]["a\"b\\c\n\t"]["🦀"]"#
        );
    }
}
