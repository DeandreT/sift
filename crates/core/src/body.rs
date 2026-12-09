//! Message body decoding heuristics: gzip sniff → UTF-8 → JSON/XML detection
//! → binary. Raw bytes are always preserved for save/resubmit fidelity.

use std::{borrow::Cow, io::Read as _};

pub use serde_json::Value as JsonValue;

/// Maximum text passed to an inline editor or highlighted preview at once.
/// The complete payload remains available for paging, copying, and sending.
pub const MAX_INLINE_TEXT_BYTES: usize = 32 * 1024;

const MAX_JSON_DEPTH: usize = 32;
const MAX_JSON_NODES: usize = 2048;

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
    /// Present for text-like formats; small JSON is pretty-printed, while
    /// large JSON retains its source text for bounded display.
    pub text: Option<String>,
    /// The original (pre-gzip-decompression) bytes.
    pub bytes: Vec<u8>,
    /// True when the payload was gzip-compressed and `text` reflects the
    /// decompressed content.
    pub gzipped: bool,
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
        }
    }

    /// Size of the raw payload in bytes.
    #[must_use]
    pub fn size(&self) -> usize {
        self.bytes.len()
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
        let mut bytes = Vec::new();
        flate2::read::GzDecoder::new(self.bytes.as_slice())
            .take((MAX_INLINE_TEXT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| JsonPreviewError::Invalid)?;
        if bytes.len() > MAX_INLINE_TEXT_BYTES {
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
    use base64::Engine as _;

    let trimmed: String = text.split_whitespace().collect();
    if trimmed.is_empty() {
        return Err("nothing to decode".to_owned());
    }
    let engines = [
        base64::engine::general_purpose::STANDARD,
        base64::engine::general_purpose::URL_SAFE,
    ];
    for engine in engines {
        if let Ok(bytes) = engine.decode(trimmed.as_bytes()) {
            return Ok(decode(bytes));
        }
    }
    Err("not valid base64".to_owned())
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

/// Decode raw `Data`-section bytes.
#[must_use]
pub fn decode(bytes: Vec<u8>) -> DecodedBody {
    if bytes.is_empty() {
        return DecodedBody::empty();
    }

    // Gzip magic-number sniff; also covers senders that mark compression via
    // a Content-Encoding application property.
    if bytes.len() > 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        let mut decoder = flate2::read::GzDecoder::new(&bytes[..]).take(MAX_DECOMPRESSED);
        let mut inflated = Vec::new();
        if decoder.read_to_end(&mut inflated).is_ok() {
            let (format, text) = classify(&inflated);
            return DecodedBody {
                format,
                text,
                bytes,
                gzipped: true,
            };
        }
    }

    let (format, text) = classify(&bytes);
    DecodedBody {
        format,
        text,
        bytes,
        gzipped: false,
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
        return (BodyFormat::Xml, Some(text.to_owned()));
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
