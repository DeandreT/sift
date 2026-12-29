//! Explicit inspection of complete Data bytes. Never promote a preview to a source.

mod nodes;

use std::{io::Read as _, sync::Arc};

use crate::body;
pub use nodes::{Hit, Matches};

pub const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_STEPS: usize = 3;
const TOO_LARGE: &str = "Layer exceeds 4 MiB. Use the original Text or Hex view.";

#[derive(Clone, Copy, Debug)]
pub enum Step {
    Base64,
    Gzip,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct Info {
    pub source: &'static str,
    pub kind: &'static str,
    pub bytes: usize,
}

#[derive(Clone)]
struct Layer {
    info: Info,
    data: Arc<Result<String, Vec<u8>>>,
}

impl Layer {
    fn new(source: &'static str, bytes: Vec<u8>) -> Self {
        let size = bytes.len();
        let data = String::from_utf8(bytes).map_err(std::string::FromUtf8Error::into_bytes);
        let kind = match &data {
            Ok(text) => body::text_format(text).label(),
            Err(raw) if body::has_gzip_signature(raw) => "gzip signature",
            Err(_) => "binary",
        };
        Self {
            info: Info {
                source,
                kind,
                bytes: size,
            },
            data: Arc::new(data),
        }
    }
}

#[derive(Clone)]
pub struct Layers(Vec<Layer>);

impl std::fmt::Debug for Layers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.info()).finish()
    }
}

impl Layers {
    pub fn original(bytes: Vec<u8>) -> Result<Self, &'static str> {
        if bytes.len() > MAX_BYTES {
            return Err(TOO_LARGE);
        }
        Ok(Self(vec![Layer::new("Original", bytes)]))
    }

    pub fn info(&self) -> impl Iterator<Item = Info> + '_ {
        self.0.iter().map(|layer| layer.info)
    }

    pub fn bytes(&self) -> &[u8] {
        match self.current().data.as_ref() {
            Ok(text) => text.as_bytes(),
            Err(bytes) => bytes,
        }
    }

    fn current(&self) -> &Layer {
        self.0.last().expect("always retain the original")
    }

    pub fn text(&self) -> Option<&str> {
        self.current().data.as_ref().as_deref().ok()
    }

    pub fn select(&mut self, index: usize) {
        self.0.truncate(index.saturating_add(1));
    }

    pub fn decode(&mut self, step: Step) -> Result<(), &'static str> {
        if self.0.len() > MAX_STEPS {
            return Err("Limit of three decode steps reached.");
        }
        let bytes = self.bytes();
        let layer = match step {
            Step::Base64 => {
                let text = std::str::from_utf8(bytes).map_err(|_| "Base64 requires UTF-8 text.")?;
                Layer::new("Base64", body::base64_bytes(text)?)
            }
            Step::Gzip => {
                let mut out = Vec::new();
                let mut decoder = flate2::bufread::GzDecoder::new(bytes);
                decoder
                    .by_ref()
                    .take(MAX_BYTES as u64 + 1)
                    .read_to_end(&mut out)
                    .map_err(|_| "Invalid or truncated gzip stream.")?;
                if out.len() > MAX_BYTES {
                    return Err(TOO_LARGE);
                }
                if !decoder.get_ref().is_empty() {
                    return Err("Trailing bytes or multiple gzip members are unsupported.");
                }
                Layer::new("Gzip", out)
            }
        };
        self.0.push(layer);
        Ok(())
    }

    pub fn locate(&self, name: &str) -> Result<Matches, &'static str> {
        let text = self.text().ok_or("Not UTF-8. Decode a layer or use Hex.")?;
        nodes::locate(text, name)
    }
}

#[cfg(test)]
mod tests;
