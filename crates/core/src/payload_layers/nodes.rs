//! Locate nodes by their source offsets, retaining neither a JSON DOM nor formatted text.

use crate::{body::push_jsonpath_key, payload_pages::text_page_at};
use std::fmt::Write as _;

const INVALID: &str = "Invalid or incomplete JSON or XML. Use the raw layer instead.";
const LIMIT: &str = "Structure exceeds 32 levels, 100,000 nodes or 1,024 path bytes.";
const MAX_NODES: u32 = 100_000;
const MAX_HITS: usize = 64;

#[derive(Debug, serde::Serialize)]
pub struct Hit {
    pub path: String,
    pub byte: usize,
    pub page: usize,
    pub context_start: usize,
    pub context: String,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct Matches {
    pub hits: Vec<Hit>,
    pub capped: bool,
}

impl Matches {
    fn record(&mut self, text: &str, path: &str, byte: usize) {
        if self.hits.len() == MAX_HITS {
            self.capped = true;
            return;
        }
        let start = text.ceil_char_boundary(byte.saturating_sub(96));
        let end = text.floor_char_boundary((byte + 256).min(text.len()));
        self.hits.push(Hit {
            path: path.to_owned(),
            byte,
            page: text_page_at(text, byte) + 1,
            context_start: start,
            context: text[start..end].to_owned(),
        });
    }
}

pub(super) fn locate(text: &str, name: &str) -> Result<Matches, &'static str> {
    if name.is_empty() || name.len() > 256 {
        return Err("Enter an exact name of 1 to 256 UTF-8 bytes.");
    }
    let source = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut scan = Scan {
        text,
        name,
        hits: Matches::default(),
        path: String::new(),
        remaining: MAX_NODES,
    };
    if source.trim_start().starts_with('<') {
        if source.contains("<!DOCTYPE") {
            return Err("DTD input is unsupported. Use raw text.");
        }
        check_xml_work(source)?;
        let options = roxmltree::ParsingOptions {
            allow_dtd: false,
            nodes_limit: MAX_NODES,
            ..Default::default()
        };
        let doc = roxmltree::Document::parse_with_options(source, options)
            .map_err(|_| "Invalid XML or parser limit exceeded (100,000 nodes). Use raw text.")?;
        scan.element(doc.root_element(), 1, 1, text.len() - source.len())?;
    } else {
        let mut rest = source;
        scan.path.push('$');
        scan.value(&mut rest, 1)?;
        if !space(rest).is_empty() {
            return Err(INVALID);
        }
    }
    Ok(scan.hits)
}

// Bound attribute processing and depth before building the XML tree.
fn check_xml_work(source: &str) -> Result<(), &'static str> {
    use quick_xml::{Reader, events::Event};
    let mut reader = Reader::from_str(source);
    let mut depth = 0_usize;
    loop {
        let event = reader.read_event().map_err(|_| INVALID)?;
        match &event {
            Event::Start(tag) | Event::Empty(tag) => {
                if tag.len() > 4096 {
                    return Err("XML start tag exceeds 4 KiB.");
                }
                if depth >= 32 {
                    return Err(LIMIT);
                }
                if matches!(event, Event::Start(_)) {
                    depth += 1;
                }
            }
            Event::End(_) => depth = depth.checked_sub(1).ok_or(INVALID)?,
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}

struct Scan<'a> {
    text: &'a str,
    name: &'a str,
    path: String,
    hits: Matches,
    remaining: u32,
}

fn space(text: &str) -> &str {
    text.trim_start_matches([' ', '\t', '\n', '\r'])
}

// Consume one token only. Object/array boundaries are handled below to keep
// duplicate keys, original offsets and strict depth limits even for huge arrays.
fn token<'a, T: serde::Deserialize<'a>>(rest: &mut &'a str) -> Result<T, &'static str> {
    let mut stream = serde_json::Deserializer::from_str(rest).into_iter::<T>();
    let value = stream.next().ok_or(INVALID)?.map_err(|_| INVALID)?;
    *rest = &rest[stream.byte_offset()..];
    Ok(value)
}

impl Scan<'_> {
    fn check(&mut self, depth: usize) -> Result<(), &'static str> {
        self.remaining = self.remaining.checked_sub(1).ok_or(LIMIT)?;
        if depth > 32 || self.path.len() > 1024 {
            return Err(LIMIT);
        }
        Ok(())
    }

    fn element(
        &mut self,
        node: roxmltree::Node<'_, '_>,
        depth: usize,
        index: usize,
        prefix: usize,
    ) -> Result<(), &'static str> {
        let start = self.path.len();
        let name = node.tag_name().name();
        let _ = write!(self.path, "/{name}[{index}]");
        self.check(depth)?;
        if self.name == name {
            self.hits
                .record(self.text, &self.path, prefix + node.range().start);
        }
        for (i, child) in node
            .children()
            .filter(roxmltree::Node::is_element)
            .enumerate()
        {
            self.element(child, depth + 1, i + 1, prefix)?;
        }
        self.path.truncate(start);
        Ok(())
    }

    fn value(&mut self, rest: &mut &str, depth: usize) -> Result<(), &'static str> {
        self.check(depth)?;
        *rest = space(rest);
        let close = match rest.as_bytes().first() {
            Some(b'{') => '}',
            Some(b'[') => ']',
            Some(b'"') => {
                token::<String>(rest)?;
                return Ok(());
            }
            Some(b'-' | b'0'..=b'9' | b't' | b'f' | b'n') => {
                token::<&serde_json::value::RawValue>(rest)?;
                return Ok(());
            }
            _ => return Err(INVALID),
        };
        *rest = space(&rest[1..]);
        if let Some(after) = rest.strip_prefix(close) {
            *rest = after;
            return Ok(());
        }
        let mut index = 0_usize;
        loop {
            let start = self.path.len();
            if close == '}' {
                let key = token::<String>(rest)?;
                if key.len() > 1024 {
                    return Err(LIMIT);
                }
                push_jsonpath_key(&mut self.path, &key);
                *rest = space(space(rest).strip_prefix(':').ok_or(INVALID)?);
                if key == self.name {
                    self.hits
                        .record(self.text, &self.path, self.text.len() - rest.len());
                }
            } else {
                let _ = write!(self.path, "[{index}]");
            }
            self.value(rest, depth + 1)?;
            self.path.truncate(start);
            *rest = space(rest);
            if let Some(after) = rest.strip_prefix(close) {
                *rest = after;
                return Ok(());
            }
            *rest = space(rest.strip_prefix(',').ok_or(INVALID)?);
            index += 1;
        }
    }
}
