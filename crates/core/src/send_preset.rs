//! One local, profile-bound route and its declarative metadata defaults.
//! Resolution consumes a draft and never opens a path or contacts a broker.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

use crate::config::ProfileEnvironment;
use crate::message::{OutboundMessage, PropertyKind, PropertyValue};

/// Require named fields without collecting a JSON map (which loses duplicates).
/// Serde's default struct decoder also accepts positional sequences.
#[derive(Debug)]
pub struct Named<T>(pub T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Named<T> {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        struct Object<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for Object<T> {
            type Value = Named<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object with named fields")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Named)
            }
        }
        decoder.deserialize_map(Object(std::marker::PhantomData))
    }
}

fn objects<'de, D, T>(decoder: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    let values = Vec::<Named<T>>::deserialize(decoder)?;
    Ok(values.into_iter().map(|item| item.0).collect())
}

fn condition<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<Option<Condition>, D::Error> {
    Ok(Option::<Named<Condition>>::deserialize(decoder)?.map(|item| item.0))
}

fn classifier<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<Classifier, D::Error> {
    Ok(Named::<Classifier>::deserialize(decoder)?.0)
}

const MAX_BYTES: usize = 64 * 1024;
pub const MAX_PROPERTIES: usize = 128;
pub const MAX_INPUT: usize = crate::message_batch::MAX_BATCH_FILE_BYTES;
pub const MAX_METADATA: usize = 64 * 1024;
pub const OVER_BUDGET: &str = "Preset limit: 4 MiB input, 128 properties, 64 KiB metadata.";

/// Classify a raw file once, using the same text and gzip rules in both clients.
pub fn payload_draft(bytes: Vec<u8>) -> OutboundMessage {
    use crate::body::{BodyFormat, decode, text_format};

    let mut message = OutboundMessage::default();
    let format = match String::from_utf8(bytes) {
        Ok(text) => {
            let format = text_format(&text);
            if format == BodyFormat::Binary {
                message.raw_bytes = Some(text.into_bytes());
            } else {
                message.body = text;
            }
            format
        }
        Err(error) => {
            let decoded = decode(error.into_bytes());
            message.raw_bytes = Some(decoded.bytes);
            decoded.format
        }
    };
    message.content_type = match format {
        BodyFormat::Json => Some("application/json".into()),
        BodyFormat::Xml => Some("application/xml".into()),
        BodyFormat::Text => Some("text/plain".into()),
        _ => None,
    };
    message
}

pub fn read_input(reader: impl Read) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_INPUT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read preset input.")?;
    if bytes.len() > MAX_INPUT {
        return Err(OVER_BUDGET.into());
    }
    Ok(bytes)
}

/// Empty editor cells are absent. Preserve nonempty values exactly, including
/// surrounding whitespace, so protected comparisons cannot silently trim data.
fn check_budget(message: &mut OutboundMessage) -> Result<(), String> {
    if message.body.len() > MAX_INPUT
        || message
            .raw_bytes
            .as_ref()
            .is_some_and(|b| b.len() > MAX_INPUT)
        || message.application_properties.len() > MAX_PROPERTIES
    {
        return Err(OVER_BUDGET.into());
    }
    let mut remaining = MAX_METADATA;
    for key in BROKER {
        if let Some(slot) = broker(message, key)
            && let Some(text) = slot
        {
            remaining = remaining.checked_sub(text.len()).ok_or(OVER_BUDGET)?;
            if text.is_empty() {
                *slot = None;
            } else if text.trim().is_empty() {
                return Err(format!("Blank broker value for {key}."));
            }
        }
    }
    for (key, value) in &message.application_properties {
        remaining = remaining.checked_sub(key.len()).ok_or(OVER_BUDGET)?;
        if value.stored_len() > remaining {
            return Err(OVER_BUDGET.into());
        }
        remaining = remaining
            .checked_sub(value.text().len())
            .ok_or(OVER_BUDGET)?;
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Preset {
    version: u8,
    alias: String,
    profile_id: Uuid,
    environment: ProfileEnvironment,
    destination: Destination,
    #[serde(deserialize_with = "objects")]
    fields: Vec<Field>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Destination {
    Queue(String),
    Topic(String),
}

impl Destination {
    pub fn scope(&self) -> crate::connection::DataScope {
        use crate::connection::DataScope;
        match self {
            Self::Queue(name) => DataScope::Queue { name: name.clone() },
            Self::Topic(name) => DataScope::Topic { name: name.clone() },
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Field {
    key: String,
    source: Source,
    #[serde(default)]
    kind: Kind,
    #[serde(default)]
    optional: bool,
    #[serde(default)]
    allow_override: bool,
    #[serde(default, deserialize_with = "condition")]
    when: Option<Condition>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Condition {
    pointer: String,
    equals: String,
}

#[derive(Debug, Default, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Kind {
    #[default]
    String,
    Bool,
    Int,
    Long,
    Uuid,
}

impl Kind {
    fn property(&self) -> PropertyKind {
        match self {
            Self::String => PropertyKind::String,
            Self::Bool => PropertyKind::Bool,
            Self::Int => PropertyKind::Int,
            Self::Long => PropertyKind::Long,
            Self::Uuid => PropertyKind::Uuid,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Source {
    Literal(String),
    Pointer(String),
    Classify(#[serde(deserialize_with = "classifier")] Classifier),
    Uuid,
    Ulid,
    Timestamp,
    Filename,
    Extension,
    PayloadType,
    Manual,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Classifier {
    pointer: String,
    #[serde(deserialize_with = "objects")]
    cases: Vec<Case>,
    otherwise: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Case {
    equals: String,
    label: String,
}

#[derive(Debug)]
pub struct Resolution {
    pub destination: Destination,
    pub message: OutboundMessage,
    pub review: Vec<Row>,
}

#[derive(Debug, Serialize)]
pub struct Row {
    pub key: String,
    pub origin: String,
    pub value: Option<PropertyValue>,
}

impl Preset {
    pub fn profile_id(&self) -> Uuid {
        self.profile_id
    }

    pub fn alias(&self) -> &str {
        &self.alias
    }

    pub fn destination(&self) -> &Destination {
        &self.destination
    }

    pub fn read(reader: impl Read) -> Result<Self, String> {
        let mut bytes = Vec::new();
        reader
            .take(MAX_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "Could not read preset.")?;
        if bytes.len() > MAX_BYTES {
            return Err("Preset exceeds 64 KiB.".into());
        }
        let Named(preset) = serde_json::from_slice::<Named<Self>>(&bytes)
            .map_err(|error| format!("Invalid preset at {}:{}.", error.line(), error.column()))?;
        preset.validate()?;
        Ok(preset)
    }

    /// Validate a parsed v1 preset after bounding the original input bytes.
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1 || self.fields.len() > 64 || !label(&self.alias) {
            return Err("Expected preset v1 with an alias and at most 64 fields.".into());
        }
        self.destination
            .scope()
            .validate()
            .map_err(|_| "Invalid preset queue or topic name.")?;
        let mut keys = HashSet::new();
        for field in &self.fields {
            let key = &field.key;
            let valid = match key.strip_prefix("app.") {
                Some(property) => label(property),
                None => BROKER.contains(&key.as_str()) && field.kind == Kind::String,
            };
            if !valid || !keys.insert(key.to_lowercase()) {
                return Err(format!("Invalid or duplicate preset field {key:?}."));
            }
            if let Source::Pointer(path) = &field.source {
                validate_pointer(path)?;
            }
            if let Source::Classify(rule) = &field.source {
                validate_pointer(&rule.pointer)?;
                let mut cases = HashSet::new();
                if rule.cases.is_empty()
                    || rule.cases.len() > 64
                    || rule.cases.iter().any(|case| !cases.insert(&case.equals))
                {
                    return Err("Expected 1 to 64 unique classification cases.".into());
                }
            }
            if let Some(condition) = &field.when {
                validate_pointer(&condition.pointer)?;
            }
        }
        Ok(())
    }

    pub fn check_profile(
        &self,
        id: Uuid,
        environment: Option<ProfileEnvironment>,
    ) -> Result<(), String> {
        if id != self.profile_id || environment != Some(self.environment) {
            return Err("Preset requires a different profile or environment.".into());
        }
        Ok(())
    }

    pub fn resolve(
        &self,
        id: Uuid,
        environment: Option<ProfileEnvironment>,
        filename: Option<&str>,
        message: OutboundMessage,
    ) -> Result<Resolution, String> {
        self.resolve_at(id, environment, filename, message, Generated::fresh())
    }

    /// Reproduce generated metadata when verifying a reviewed bulk job.
    pub fn resolve_at(
        &self,
        id: Uuid,
        environment: Option<ProfileEnvironment>,
        filename: Option<&str>,
        mut message: OutboundMessage,
        generated: Generated,
    ) -> Result<Resolution, String> {
        self.validate()?;
        self.check_profile(id, environment)?;
        check_budget(&mut message)?;
        let inputs = Inputs::new(&message, filename, &self.fields, generated)?;
        let defined: HashSet<_> = self.fields.iter().map(|field| field.key.as_str()).collect();
        let mut review = Vec::new();
        let mut seen = HashSet::new();
        for (key, _) in &message.application_properties {
            if !label(key) || !seen.insert(key.to_lowercase()) {
                return Err(format!("Invalid or duplicate property {key:?}."));
            }
        }
        for field in &self.fields {
            let existing = lookup(&mut message, &field.key)?;
            let row = field.resolve(&inputs, existing.as_ref())?;
            if let Some(value) = &row.value {
                if let Some(key) = row.key.strip_prefix("app.") {
                    if seen.insert(key.to_lowercase()) {
                        message
                            .application_properties
                            .push((key.into(), value.clone()));
                    }
                } else if let Some(slot) = broker(&mut message, &row.key) {
                    *slot = Some(value.text().into_owned());
                }
            }
            review.push(row);
        }
        check_budget(&mut message)?;
        for key in BROKER {
            if let Some(value) = lookup(&mut message, key)? {
                if matches!(*key, "session_id" | "message_id" | "correlation_id")
                    && value.text().len() > 128
                {
                    return Err(format!("{key} exceeds 128 bytes."));
                }
                if !defined.contains(key) {
                    add_draft(&mut review, key, &value);
                }
            }
        }
        for (key, value) in &message.application_properties {
            let name = format!("app.{key}");
            if !defined.contains(name.as_str()) {
                add_draft(&mut review, &name, value);
            }
        }
        message.validate_properties_for_send()?;
        Ok(Resolution {
            destination: self.destination.clone(),
            message,
            review,
        })
    }
}

fn label(text: &str) -> bool {
    !text.is_empty() && text.len() <= 128 && text.trim() == text && !text.contains(char::is_control)
}

fn validate_pointer(path: &str) -> Result<(), String> {
    if (!path.is_empty() && !path.starts_with('/'))
        || path.split('~').skip(1).any(|s| !s.starts_with(['0', '1']))
    {
        return Err("Invalid JSON Pointer.".into());
    }
    Ok(())
}

fn add_draft(rows: &mut Vec<Row>, key: &str, value: &PropertyValue) {
    rows.push(Row {
        key: key.to_owned(),
        origin: "draft".into(),
        value: Some(value.clone()),
    });
}

const BROKER: &[&str] = &[
    "message_id",
    "correlation_id",
    "subject",
    "content_type",
    "session_id",
    "partition_key",
    "reply_to_session_id",
    "reply_to",
    "to",
];

fn broker<'a>(message: &'a mut OutboundMessage, key: &str) -> Option<&'a mut Option<String>> {
    Some(match key {
        "message_id" => &mut message.message_id,
        "correlation_id" => &mut message.correlation_id,
        "subject" => &mut message.subject,
        "content_type" => &mut message.content_type,
        "session_id" => &mut message.session_id,
        "partition_key" => &mut message.partition_key,
        "reply_to_session_id" => &mut message.reply_to_session_id,
        "reply_to" => &mut message.reply_to,
        "to" => &mut message.to,
        _ => return None,
    })
}

fn lookup(message: &mut OutboundMessage, key: &str) -> Result<Option<PropertyValue>, String> {
    if let Some(name) = key.strip_prefix("app.") {
        for (other, value) in &message.application_properties {
            if name == other {
                return Ok(Some(value.clone()));
            }
            if name.to_lowercase() == other.to_lowercase() {
                return Err(format!("Ambiguous spelling of {key:?}."));
            }
        }
    }
    Ok(broker(message, key).and_then(|slot| slot.clone().map(PropertyValue::String)))
}

impl Field {
    fn resolve(&self, inputs: &Inputs, draft: Option<&PropertyValue>) -> Result<Row, String> {
        let key = self.key.clone();
        if let Some(condition) = &self.when
            && inputs.scalar(&condition.pointer)?.as_ref() != Some(&condition.equals)
        {
            if draft.is_some() {
                return Err(format!("Remove {key:?}: condition not met."));
            }
            return Ok(Row {
                key,
                origin: format!("condition not met: {}", condition.pointer),
                value: None,
            });
        }
        let kind = self.kind.property();
        let manual = matches!(self.source, Source::Manual);
        let override_value = draft.filter(|_| manual || self.allow_override);
        let (origin, value) = if let Some(value) = override_value {
            if value.kind() != kind {
                return Err(format!("Expected {} for {key:?}.", kind.label()));
            }
            ("draft override".into(), Some(value.clone()))
        } else {
            let value = inputs
                .get(&self.source)?
                .map(|text| {
                    kind.parse(&text)
                        .ok_or_else(|| format!("Invalid {} for {key:?}.", kind.label()))
                })
                .transpose()?;
            if draft.is_some() && draft != value.as_ref() {
                return Err(format!("Protected field {key:?} conflicts with the draft."));
            }
            let origin = match &self.source {
                Source::Literal(_) => "preset literal".into(),
                Source::Pointer(path) => format!("JSON Pointer {path:?}"),
                Source::Classify(rule) => format!("Classification at {:?}", rule.pointer),
                other => format!("{other:?}"),
            };
            (origin, value)
        };
        if value.is_none() && !self.optional {
            return Err(format!("Missing required {key:?}."));
        }
        if let Some(value) = &value {
            let text = value.text();
            if text.trim().is_empty() || text.len() > 32 * 1024 {
                return Err(format!("Blank or oversized value for {key:?}."));
            }
        }
        Ok(Row { key, origin, value })
    }
}

struct Inputs {
    json: Option<Value>,
    filename: Option<String>,
    payload_type: String,
    uuid: Uuid,
    ulid: String,
    timestamp: String,
}

/// One set of per-message defaults, shared across all field expressions.
#[derive(Clone, Copy, Debug)]
pub struct Generated {
    pub now: OffsetDateTime,
    pub uuid: Uuid,
    pub entropy: [u8; 10],
}

impl Generated {
    fn fresh() -> Self {
        let mut entropy = [0; 10];
        for chunk in entropy.as_chunks_mut::<5>().0 {
            chunk.copy_from_slice(&Uuid::new_v4().as_bytes()[..5]);
        }
        Self {
            now: OffsetDateTime::now_utc(),
            uuid: Uuid::new_v4(),
            entropy,
        }
    }
}

impl Inputs {
    fn new(
        message: &OutboundMessage,
        filename: Option<&str>,
        fields: &[Field],
        generated: Generated,
    ) -> Result<Self, String> {
        let bytes = message
            .raw_bytes
            .as_deref()
            .unwrap_or(message.body.as_bytes());
        let needs_json = fields.iter().any(|field| {
            matches!(field.source, Source::Pointer(_) | Source::Classify(_)) || field.when.is_some()
        });
        let json = if needs_json {
            Some(serde_json::from_slice(bytes).map_err(|_| "Expected a JSON payload.")?)
        } else {
            None
        };
        let now = generated.now;
        Ok(Self {
            json,
            filename: filename
                .filter(|s| !s.contains(['/', '\\']))
                .map(str::to_owned),
            payload_type: message
                .content_type
                .clone()
                .unwrap_or_else(|| "application/octet-stream".into()),
            uuid: generated.uuid,
            ulid: ulid(now, generated.entropy),
            timestamp: now.format(&Rfc3339).map_err(|_| "Invalid clock.")?,
        })
    }

    fn scalar(&self, pointer: &str) -> Result<Option<String>, String> {
        match self.json.as_ref().and_then(|json| json.pointer(pointer)) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(v @ (Value::Bool(_) | Value::Number(_))) => Ok(Some(v.to_string())),
            _ => Err(format!("Expected a scalar at {pointer:?}.")),
        }
    }

    fn get(&self, source: &Source) -> Result<Option<String>, String> {
        Ok(match source {
            Source::Literal(text) => Some(text.clone()),
            Source::Pointer(pointer) => self.scalar(pointer)?,
            Source::Classify(rule) => self.scalar(&rule.pointer)?.and_then(|value| {
                rule.cases
                    .iter()
                    .find(|case| case.equals == value)
                    .map(|case| case.label.clone())
                    .or_else(|| rule.otherwise.clone())
            }),
            Source::Uuid => Some(self.uuid.to_string()),
            Source::Ulid => Some(self.ulid.clone()),
            Source::Timestamp => Some(self.timestamp.clone()),
            Source::Filename => self.filename.clone(),
            Source::Extension => self
                .filename
                .as_deref()
                .and_then(|name| Path::new(name).extension()?.to_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            Source::PayloadType => Some(self.payload_type.clone()),
            Source::Manual => None,
        })
    }
}

// Crockford base32 of 48-bit Unix milliseconds and 80 random bits.
fn ulid(now: OffsetDateTime, entropy: [u8; 10]) -> String {
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let mut bytes = [0; 16];
    let millis = now.unix_timestamp_nanos() / 1_000_000;
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[10..]);
    bytes[6..].copy_from_slice(&entropy);
    let bits = u128::from_be_bytes(bytes);
    (0..26)
        .rev()
        .map(|i| char::from(ALPHABET[((bits >> (i * 5)) & 31) as usize]))
        .collect()
}
