//! Offline payload commands. Structured stdout always goes through the CLI envelope.

mod compare;
mod input;
mod tree;

use std::borrow::Cow;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use serde_json::{Value, json};
use sift_core::{
    body::{self, BodyFormat, DecodedBody, MAX_INLINE_TEXT_BYTES},
    payload_pages::{
        hex_page_count, hex_page_range, text_page_at, text_page_count, text_page_range,
    },
};

use crate::output::{ErrorKind, Failure};

use input::{Input, InputFormat};

const MAX_MATCHES: usize = 4096;

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    /// Read one page of a local body, or select one node in its JSON tree.
    Inspect {
        #[command(flatten)]
        input: LocalInput,
        #[command(flatten)]
        view: ViewOptions,
        /// 1-based page number.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        page: u32,
        /// Concrete path copied from Sift's Tree view (requires --view tree).
        #[arg(long)]
        json_path: Option<String>,
        #[command(flatten)]
        layers: LayerOptions,
    },
    /// Find case-sensitive literal matches across the selected representation.
    Find {
        #[command(flatten)]
        input: LocalInput,
        #[command(flatten)]
        view: ViewOptions,
        /// Literal query, up to 256 characters.
        query: String,
    },
    /// Compare two local sources; a large change shows only first-difference context.
    Diff {
        /// File to compare from; use '-' to read stdin once.
        before: PathBuf,
        /// File to compare to; use '-' to read stdin once.
        after: PathBuf,
        #[arg(long, value_enum, default_value = "body")]
        before_format: InputFormat,
        #[arg(long, value_enum, default_value = "body")]
        after_format: InputFormat,
    },
    /// Write full original Data bytes or a reusable single-message template.
    Export {
        #[command(flatten)]
        input: LocalInput,
        /// New output file. Existing files are never overwritten.
        #[arg(long)]
        destination: PathBuf,
        #[arg(long, value_enum, default_value = "body")]
        kind: ExportKind,
    },
}

#[derive(Debug, Args)]
pub(crate) struct LayerOptions {
    /// Read exact bytes: original, or up to three steps such as base64,gzip (4 MiB per layer).
    #[arg(long)]
    layers: Option<String>,
    /// Show paths and locations for an exact JSON key or XML local name (first 64).
    #[arg(long)]
    node: Option<String>,
    /// Include surrounding payload text with node matches.
    #[arg(long, requires = "node")]
    context: bool,
}

impl LayerOptions {
    fn inspect(&self, bytes: Vec<u8>, view: View, page: usize) -> Result<Value, Failure> {
        use sift_core::payload_layers::{Layers, Step};
        let mut stack = Layers::original(bytes).map_err(unsupported)?;
        if let Some(chain) = self.layers.as_deref().filter(|value| *value != "original") {
            for name in chain.split(',') {
                let step = match name {
                    "base64" => Step::Base64,
                    "gzip" => Step::Gzip,
                    _ => {
                        return Err(invalid(
                            "Use original or comma-separated base64,gzip steps.",
                        ));
                    }
                };
                stack.decode(step).map_err(unsupported)?;
            }
        }
        let mut result = if let Some(name) = &self.node {
            if page != 1 || view != View::Text {
                return Err(invalid("Node search uses all text pages."));
            }
            let matches = stack.locate(name).map_err(unsupported)?;
            let hits: Vec<_> = matches
                .hits
                .iter()
                .map(|hit| {
                    if self.context {
                        json!(hit)
                    } else {
                        json!({"path": hit.path, "page": hit.page, "byte": hit.byte})
                    }
                })
                .collect();
            json!({"view": "nodes", "hits": hits, "capped": matches.capped})
        } else if view == View::Hex {
            Representation::Hex(stack.bytes()).inspect(page, None)?
        } else {
            let text = std::str::from_utf8(stack.bytes())
                .map_err(|_| unsupported("Not UTF-8. Use --view hex."))?;
            Representation::Text {
                text: Cow::Borrowed(text),
                language: "plain",
                raw: true,
                partial: false,
            }
            .inspect(page, None)?
        };
        result["layers"] = json!(stack.info().collect::<Vec<_>>());
        Ok(result)
    }
}

#[derive(Debug, Args)]
pub(crate) struct LocalInput {
    /// Input file, or '-' for stdin.
    input: PathBuf,
    /// Read raw body bytes, a Sift template, or one versioned Peek capture item.
    #[arg(long, value_enum, default_value = "body")]
    input_format: InputFormat,
}

#[derive(Debug, Args)]
pub(crate) struct ViewOptions {
    #[arg(long, value_enum, default_value = "text")]
    view: View,
    /// Text formatting: use automatic detection, unformatted source, JSON, or XML.
    #[arg(long, value_enum)]
    language: Option<Language>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum View {
    Text,
    Raw,
    Tree,
    Hex,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Language {
    Auto,
    Plain,
    Json,
    Xml,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum ExportKind {
    Body,
    Template,
}

impl Command {
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Inspect { .. } => "payload.inspect",
            Self::Find { .. } => "payload.find",
            Self::Diff { .. } => "payload.diff",
            Self::Export { .. } => "payload.export",
        }
    }
}

pub fn run(command: Command) -> Result<Vec<Value>, Failure> {
    let result = match command {
        Command::Inspect {
            input,
            view,
            page,
            json_path,
            layers,
        } => {
            if layers.layers.is_some() || layers.node.is_some() {
                if json_path.is_some() || view.language.is_some() || view.view == View::Tree {
                    return Err(invalid(
                        "Layer inspection requires unformatted text or hex.",
                    ));
                }
                let bytes = Input::read(&input.input, input.input_format)?.bytes;
                return Ok(vec![layers.inspect(bytes, view.view, page as usize)?]);
            }
            if json_path.is_some() && (view.view != View::Tree || page != 1) {
                return Err(invalid(
                    "--json-path requires Tree view and does not take a page.",
                ));
            }
            let body = body::decode(Input::read(&input.input, input.input_format)?.bytes);
            view.prepare(&body)?
                .inspect(page as usize, json_path.as_deref())?
        }
        Command::Find { input, view, query } => {
            if query.is_empty() || query.chars().take(257).count() > 256 {
                return Err(invalid(
                    "Find needs a literal query of 1 to 256 characters.",
                ));
            }
            let body = body::decode(Input::read(&input.input, input.input_format)?.bytes);
            view.prepare(&body)?.find(&query)
        }
        Command::Diff {
            before,
            after,
            before_format,
            after_format,
        } => {
            if before == Path::new("-") && after == Path::new("-") {
                return Err(invalid("Only one comparison input can come from stdin."));
            }
            let before = Input::read(&before, before_format)?;
            let after = Input::read(&after, after_format)?;
            compare::diff(before, after)
        }
        Command::Export {
            input,
            destination,
            kind,
        } => {
            let input = Input::read(&input.input, input.input_format)?;
            export(input, &destination, kind)?
        }
    };
    Ok(vec![result])
}

enum Representation<'a> {
    Text {
        text: Cow<'a, str>,
        language: &'static str,
        raw: bool,
        partial: bool,
    },
    Hex(&'a [u8]),
    Tree(Value),
}

impl ViewOptions {
    fn prepare<'a>(&self, body: &'a DecodedBody) -> Result<Representation<'a>, Failure> {
        if self.view != View::Text && self.language.is_some() {
            return Err(invalid("--language applies only to Text view."));
        }
        if body.gzip_source_incomplete()
            && (self.view == View::Tree
                || matches!(self.language, Some(Language::Json | Language::Xml)))
        {
            return Err(unsupported(
                "Structured views require a complete gzip source.",
            ));
        }
        match self.view {
            View::Hex => Ok(Representation::Hex(&body.bytes)),
            View::Tree => {
                let source = body
                    .bounded_source_text()
                    .map_err(|error| unsupported(error.label()))?
                    .ok_or_else(|| unsupported("Tree view requires JSON text."))?;
                let tree =
                    body::bounded_json(&source).map_err(|error| unsupported(error.label()))?;
                Ok(Representation::Tree(tree))
            }
            View::Raw
                if !matches!(body.format, BodyFormat::Json | BodyFormat::Xml)
                    || body.gzipped
                    || !(1..=MAX_INLINE_TEXT_BYTES).contains(&body.size()) =>
            {
                Err(unsupported(
                    "Raw view is available for uncompressed JSON or XML up to 32 KiB.",
                ))
            }
            View::Raw => Ok(Representation::Text {
                text: Cow::Borrowed(body.raw_text().unwrap_or_default()),
                language: body_language(body),
                raw: true,
                partial: false,
            }),
            View::Text => self.text(body),
        }
    }

    fn text<'a>(&self, body: &'a DecodedBody) -> Result<Representation<'a>, Failure> {
        let (text, language) = match self.language.unwrap_or(Language::Auto) {
            Language::Auto => {
                let text = body
                    .text
                    .as_deref()
                    .or_else(|| (body.format == BodyFormat::Empty).then_some(""))
                    .ok_or_else(|| unsupported("Body is binary; use Hex view."))?;
                (Cow::Borrowed(text), body_language(body))
            }
            Language::Plain => {
                let text = body
                    .complete_source_text()
                    .map_err(|_| unsupported("The source text could not be fully decoded."))?
                    .or_else(|| (body.format == BodyFormat::Empty).then_some(Cow::Borrowed("")))
                    .ok_or_else(|| unsupported("Body is binary; use Hex view."))?;
                (text, "plain")
            }
            choice => {
                let source = body
                    .bounded_source_text()
                    .map_err(|error| unsupported(error.label()))?
                    .ok_or_else(|| unsupported("The selected language requires readable text."))?;
                match choice {
                    Language::Json => (
                        Cow::Owned(
                            body::pretty_json(&source)
                                .map_err(|error| unsupported(error.label()))?,
                        ),
                        "json",
                    ),
                    Language::Xml => (
                        Cow::Owned(
                            body::pretty_xml(&source)
                                .map_err(|error| unsupported(error.label()))?,
                        ),
                        "xml",
                    ),
                    _ => unreachable!("explicit formatter"),
                }
            }
        };
        Ok(Representation::Text {
            text,
            language,
            raw: false,
            partial: body.gzip_source_incomplete(),
        })
    }
}

fn body_language(body: &DecodedBody) -> &'static str {
    match body.format {
        BodyFormat::Json => "json",
        BodyFormat::Xml => "xml",
        _ => "plain",
    }
}

impl Representation<'_> {
    fn inspect(&self, page: usize, path: Option<&str>) -> Result<Value, Failure> {
        match self {
            Self::Text {
                text,
                language,
                raw,
                partial,
            } => {
                let pages = text_page_count(text.len());
                if page > pages {
                    return Err(missing_page());
                }
                let range = text_page_range(text, page - 1);
                Ok(json!({
                    "view": if *raw { "raw" } else { "text" }, "language": language,
                    "page": page, "pages": pages, "start_byte": range.start, "end_byte": range.end,
                    "representation_bytes": text.len(), "partial": partial, "text": &text[range]
                }))
            }
            Self::Hex(bytes) => {
                let pages = hex_page_count(bytes.len());
                if page > pages {
                    return Err(missing_page());
                }
                let range = hex_page_range(bytes.len(), page - 1);
                let text = body::hex_lines(&bytes[range.clone()], range.start);
                Ok(json!({
                    "view": "hex", "page": page, "pages": pages, "start_byte": range.start,
                    "end_byte": range.end, "representation_bytes": bytes.len(), "text": text,
                }))
            }
            Self::Tree(value) => {
                if let Some(path) = path {
                    let selected = tree::select(value, path)?;
                    Ok(json!({"view": "tree", "path": path, "value": selected}))
                } else {
                    let mut result = tree::page(value, page)?;
                    result["view"] = json!("tree");
                    Ok(result)
                }
            }
        }
    }

    fn find(&self, query: &str) -> Value {
        let mut matches = Matches::default();
        let scope = match self {
            Self::Text {
                text, raw, partial, ..
            } => {
                matches.in_region(
                    text,
                    query,
                    |offset| json!({"page": text_page_at(text, offset) + 1}),
                );
                if *partial {
                    "text_preview"
                } else if *raw {
                    "raw"
                } else {
                    "text"
                }
            }
            Self::Hex(bytes) => {
                for page in 0..hex_page_count(bytes.len()) {
                    let range = hex_page_range(bytes.len(), page);
                    let text = body::hex_lines(&bytes[range.clone()], range.start);
                    if !matches.in_region(&text, query, |_| json!({"page": page + 1})) {
                        break;
                    }
                }
                "hex_page_text"
            }
            Self::Tree(value) => {
                tree::visit(value, |index, _, label| {
                    matches.in_region(
                        label,
                        query,
                        |_| json!({"page": tree::node_page(index), "node": index + 1}),
                    )
                });
                "tree_labels"
            }
        };
        json!({"scope": scope, "capped": matches.capped, "matches": matches.items})
    }
}

#[derive(Default)]
struct Matches {
    items: Vec<Value>,
    capped: bool,
}

impl Matches {
    fn in_region(&mut self, text: &str, query: &str, location: impl Fn(usize) -> Value) -> bool {
        for (start, hit) in text.match_indices(query) {
            if self.items.len() == MAX_MATCHES {
                self.capped = true;
                return false;
            }
            let mut item = location(start);
            item["start_byte"] = json!(start);
            item["end_byte"] = json!(start + hit.len());
            self.items.push(item);
        }
        true
    }
}

fn export(input: Input, destination: &Path, kind: ExportKind) -> Result<Value, Failure> {
    if destination == Path::new("-") {
        return Err(invalid(
            "Export takes a file path; stdout is reserved for its result.",
        ));
    }
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|_| export_failed())?;
    let kind = match kind {
        ExportKind::Body => {
            file.write_all(&input.bytes).map_err(|_| export_failed())?;
            "body"
        }
        ExportKind::Template => {
            serde_json::to_writer_pretty(&mut file, &input.into_template())
                .map_err(|_| export_failed())?;
            file.write_all(b"\n").map_err(|_| export_failed())?;
            "template"
        }
    };
    file.flush().map_err(|_| export_failed())?;
    let bytes = file
        .as_file()
        .metadata()
        .map_err(|_| export_failed())?
        .len();
    file.persist_noclobber(destination)
        .map_err(|_| export_failed())?;
    Ok(json!({"kind": kind, "bytes_written": bytes.to_string()}))
}

const fn invalid(message: &'static str) -> Failure {
    Failure::new(ErrorKind::InvalidInput, message)
}

const fn unsupported(message: &'static str) -> Failure {
    Failure::new(ErrorKind::Unsupported, message)
}

const fn missing_page() -> Failure {
    Failure::new(
        ErrorKind::NotFound,
        "That page does not exist in the selected view.",
    )
}

const fn export_failed() -> Failure {
    Failure::new(
        ErrorKind::Failed,
        "Could not write a new payload export file.",
    )
}
