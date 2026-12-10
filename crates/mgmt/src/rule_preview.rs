//! Local, metadata-only evaluation. No management or messaging client is used.

use std::borrow::Cow;

use sift_core::message::{OutboundMessage, PropertyValue, SiftMessage};

use crate::{CorrelationPropertyType, RuleFilter};

mod sql;

const MAX_METADATA_BYTES: usize = 64 * 1024;
const MAX_PROPERTIES: usize = 128;
const SYSTEM_NAMES: [&str; 9] = [
    "CorrelationId",
    "MessageId",
    "To",
    "ReplyTo",
    "Label",
    "SessionId",
    "ReplyToSessionId",
    "ContentType",
    "PartitionKey",
];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PreviewError {
    #[error("Invalid filter: {0}")]
    Invalid(String),
    #[error("Unsupported in local preview: {0}")]
    Unsupported(String),
    #[error("Filter evaluation error: {0}")]
    Evaluation(String),
    #[error("Local preview limit: {0}")]
    Limit(&'static str),
    #[error("Local preview limit: the batch filter workload is too large")]
    WorkLimit,
}

/// An evaluation allowance shared by all filters and messages in one batch.
#[derive(Debug)]
pub struct MatchBudget(usize);

impl MatchBudget {
    #[must_use]
    pub const fn new(units: usize) -> Self {
        Self(units)
    }

    fn charge(&mut self, units: usize) -> Result<(), PreviewError> {
        if let Some(remaining) = self.0.checked_sub(units) {
            self.0 = remaining;
            Ok(())
        } else {
            self.0 = 0;
            Err(PreviewError::WorkLimit)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct PreviewResult {
    pub matches: bool,
    pub explanation: String,
}

/// Only fields that filters can use. Borrow for one evaluation, or pin a
/// bounded owned copy. Neither representation can hold a message body.
#[derive(Debug, Clone)]
pub struct FilterSample<'a> {
    system: [Option<Cow<'a, str>>; SYSTEM_NAMES.len()],
    application: Cow<'a, [(String, PropertyValue)]>,
}

macro_rules! sample_from_message {
    ($message:ident) => {
        Self {
            system: [
                $message.correlation_id.as_deref(),
                $message.message_id.as_deref(),
                $message.to.as_deref(),
                $message.reply_to.as_deref(),
                $message.subject.as_deref(),
                $message.session_id.as_deref(),
                $message.reply_to_session_id.as_deref(),
                $message.content_type.as_deref(),
                $message.partition_key.as_deref(),
            ]
            .map(|value| value.map(Cow::Borrowed)),
            application: Cow::Borrowed(&$message.application_properties),
        }
    };
}

impl<'a> From<&'a SiftMessage> for FilterSample<'a> {
    fn from(message: &'a SiftMessage) -> Self {
        sample_from_message!(message)
    }
}

impl<'a> From<&'a OutboundMessage> for FilterSample<'a> {
    fn from(message: &'a OutboundMessage) -> Self {
        sample_from_message!(message)
    }
}

impl FilterSample<'_> {
    fn check_size(&self) -> Result<(), PreviewError> {
        if self.application.len() > MAX_PROPERTIES
            || over_budget(
                self.system.iter().flatten().map(|value| value.len()).chain(
                    self.application
                        .iter()
                        .flat_map(|(key, value)| [key.len(), value.stored_len()]),
                ),
            )
        {
            return Err(PreviewError::Limit("sample metadata is too large"));
        }
        Ok(())
    }

    pub fn snapshot(&self) -> Result<FilterSample<'static>, PreviewError> {
        self.check_size()?;
        Ok(FilterSample {
            system: self.system.each_ref().map(|value| {
                value
                    .as_ref()
                    .map(|text| Cow::Owned(text.as_ref().to_owned()))
            }),
            application: Cow::Owned(self.application.to_vec()),
        })
    }

    fn system(&self, index: usize) -> Option<&str> {
        self.system[index].as_deref()
    }

    fn application(
        &self,
        name: &str,
        key_matches: impl Fn(&str, &str) -> bool,
    ) -> Result<Option<&PropertyValue>, PreviewError> {
        let mut values = self
            .application
            .iter()
            .filter(|(key, _)| key_matches(key, name));
        let value = values.next().map(|(_, value)| value);
        if values.next().is_some() {
            return Err(PreviewError::Evaluation(format!(
                "application property {} is ambiguous in this sample",
                quoted(name)
            )));
        }
        Ok(value)
    }
}

fn over_budget(lengths: impl IntoIterator<Item = usize>) -> bool {
    lengths
        .into_iter()
        .try_fold(MAX_METADATA_BYTES, usize::checked_sub)
        .is_none()
}

/// Prepare once per rule, then evaluate any number of samples.
#[derive(Debug)]
pub struct PreparedFilter<'a>(Filter<'a>);

#[derive(Debug)]
enum Filter<'a> {
    Constant(bool),
    Sql(sql::Predicate),
    Correlation(Vec<Condition<'a>>),
}

#[derive(Debug)]
enum Condition<'a> {
    System(usize, &'a str),
    Application(&'a str, PropertyValue),
}

impl<'a> PreparedFilter<'a> {
    /// Check size before copying or normalizing a form's draft.
    pub fn check_input_size(filter: &RuleFilter) -> Result<(), PreviewError> {
        if let RuleFilter::Correlation {
            properties,
            property_types,
            ..
        } = filter
        {
            let fields = filter.correlation_system_fields().unwrap_or_default();
            if properties.len() > MAX_PROPERTIES
                || property_types.len() > MAX_PROPERTIES
                || over_budget(
                    fields
                        .iter()
                        .filter_map(|(_, value)| value.map(str::len))
                        .chain(
                            properties
                                .iter()
                                .flat_map(|(key, value)| [key.len(), value.len()]),
                        )
                        .chain(property_types.keys().map(String::len)),
                )
            {
                return Err(PreviewError::Limit(
                    "Correlation filter metadata is too large",
                ));
            }
        } else if let RuleFilter::Sql { expression } = filter {
            sql::check_size(expression)?;
        }
        Ok(())
    }

    pub fn new(filter: &'a RuleFilter) -> Result<Self, PreviewError> {
        Self::check_input_size(filter)?;
        Ok(Self(match filter {
            RuleFilter::True => Filter::Constant(true),
            RuleFilter::False => Filter::Constant(false),
            RuleFilter::Sql { expression } => Filter::Sql(sql::parse(expression)?),
            RuleFilter::Correlation {
                properties,
                property_types,
                ..
            } => {
                let fields = filter.correlation_system_fields().unwrap_or_default();
                filter
                    .validate_for_authoring()
                    .map_err(PreviewError::Invalid)?;
                let mut conditions = Vec::new();
                for (index, (_, value)) in fields.into_iter().enumerate() {
                    debug_assert_eq!(fields[index].0, SYSTEM_NAMES[index]);
                    if let Some(value) = value {
                        conditions.push(Condition::System(index, value));
                    }
                }
                for (key, text) in properties {
                    let kind = property_types.get(key).copied().unwrap_or_default();
                    conditions.push(Condition::Application(key, correlation_value(kind, text)?));
                }
                Filter::Correlation(conditions)
            }
        }))
    }

    pub fn preview(&self, sample: &FilterSample<'_>) -> Result<PreviewResult, PreviewError> {
        let mut explanation = Some(String::new());
        let matches = self.evaluate(sample, &mut explanation, &mut MatchBudget::new(usize::MAX))?;
        Ok(PreviewResult {
            matches,
            explanation: explanation.unwrap_or_default(),
        })
    }

    pub fn matches(&self, sample: &FilterSample<'_>) -> Result<bool, PreviewError> {
        self.matches_with_budget(sample, &mut MatchBudget::new(usize::MAX))
    }

    pub fn matches_with_budget(
        &self,
        sample: &FilterSample<'_>,
        budget: &mut MatchBudget,
    ) -> Result<bool, PreviewError> {
        self.evaluate(sample, &mut None, budget)
    }

    fn evaluate(
        &self,
        sample: &FilterSample<'_>,
        explanation: &mut Option<String>,
        budget: &mut MatchBudget,
    ) -> Result<bool, PreviewError> {
        budget.charge(1 + sample.application.len())?;
        match &self.0 {
            Filter::Constant(matches) => {
                if let Some(explanation) = explanation {
                    explanation.push_str(if *matches {
                        "The True filter matches every message."
                    } else {
                        "The False filter never matches."
                    });
                }
                Ok(*matches)
            }
            Filter::Sql(predicate) => {
                sample.check_size()?;
                predicate.evaluate(sample, explanation, budget)
            }
            Filter::Correlation(conditions) => {
                sample.check_size()?;
                for condition in conditions {
                    budget.charge(1 + sample.application.len())?;
                    if !condition.evaluate(sample, explanation)? {
                        return Ok(false);
                    }
                }
                if let Some(explanation) = explanation {
                    use std::fmt::Write as _;
                    let _ = write!(
                        explanation,
                        "All {} Correlation fields matched exactly.",
                        conditions.len()
                    );
                }
                Ok(true)
            }
        }
    }
}

impl Condition<'_> {
    fn evaluate(
        &self,
        sample: &FilterSample<'_>,
        explanation: &mut Option<String>,
    ) -> Result<bool, PreviewError> {
        match self {
            Self::System(index, expected) => {
                let actual = sample.system(*index);
                let matches = actual == Some(expected);
                if !matches && let Some(explanation) = explanation {
                    *explanation = format!(
                        "sys.{} expected {} (string); sample has {}.",
                        SYSTEM_NAMES[*index],
                        quoted(expected),
                        actual.map_or_else(|| "null".into(), quoted),
                    );
                }
                Ok(matches)
            }
            Self::Application(key, expected) => {
                let actual = sample.application(key, |left, right| left == right)?;
                let matches = actual.is_some_and(|value| correlation_equal(expected, value));
                if !matches && let Some(explanation) = explanation {
                    *explanation = format!(
                        "Application property {} expected {}; sample has {}.",
                        quoted(key),
                        describe_property(expected),
                        actual.map_or_else(|| "no such property".into(), describe_property),
                    );
                }
                Ok(matches)
            }
        }
    }
}

fn correlation_value(
    kind: CorrelationPropertyType,
    text: &str,
) -> Result<PropertyValue, PreviewError> {
    use CorrelationPropertyType as Xml;
    use sift_core::message::PropertyKind;
    let value = match kind {
        Xml::String => PropertyKind::String,
        Xml::Boolean => return Ok(PropertyValue::Bool(matches!(text.trim(), "true" | "1"))),
        Xml::Byte => PropertyKind::Byte,
        Xml::UnsignedByte => PropertyKind::Ubyte,
        Xml::Short => PropertyKind::Short,
        Xml::UnsignedShort => PropertyKind::Ushort,
        Xml::Int => PropertyKind::Int,
        Xml::UnsignedInt => PropertyKind::Uint,
        Xml::Long => PropertyKind::Long,
        Xml::UnsignedLong => PropertyKind::Ulong,
        Xml::Float => PropertyKind::Float,
        Xml::Double => PropertyKind::Double,
        Xml::Base64Binary => {
            let compact: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
            return PropertyKind::Binary
                .parse(&compact)
                .ok_or_else(|| PreviewError::Invalid("invalid Correlation binary value".into()));
        }
        Xml::Decimal | Xml::DateTime | Xml::Duration | Xml::AnyUri => {
            return Err(PreviewError::Unsupported(format!(
                "Correlation matching for {} values",
                kind.as_str()
            )));
        }
    };
    value
        .parse(text)
        .ok_or_else(|| PreviewError::Unsupported(format!("Correlation {} value", kind.as_str())))
}

fn correlation_equal(left: &PropertyValue, right: &PropertyValue) -> bool {
    match (left, right) {
        (PropertyValue::Float(l), PropertyValue::Float(r)) => {
            let (l, r) = (f32::from_bits(*l), f32::from_bits(*r));
            l.partial_cmp(&r).is_some_and(std::cmp::Ordering::is_eq) || (l.is_nan() && r.is_nan())
        }
        (PropertyValue::Double(l), PropertyValue::Double(r)) => {
            let (l, r) = (f64::from_bits(*l), f64::from_bits(*r));
            l.partial_cmp(&r).is_some_and(std::cmp::Ordering::is_eq) || (l.is_nan() && r.is_nan())
        }
        _ => left == right,
    }
}

fn describe_property(value: &PropertyValue) -> String {
    let label = value.kind().label();
    if value.stored_len() > 96 {
        return format!("{label} ({} bytes)", value.stored_len());
    }
    format!("{} ({label})", quoted(&value.text()))
}

fn quoted(text: &str) -> String {
    let short: String = text.chars().take(64).collect();
    let suffix = if short.len() < text.len() { "…" } else { "" };
    format!("{short:?}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> OutboundMessage {
        OutboundMessage {
            subject: Some("order-created".into()),
            correlation_id: Some("North".into()),
            application_properties: vec![
                ("Priority".into(), PropertyValue::Int(7)),
                ("Urgent".into(), PropertyValue::Bool(true)),
                ("region".into(), "west".into()),
                ("Customer]name".into(), "O'Brien".into()),
                ("nullable".into(), PropertyValue::Null),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn sql_uses_typed_metadata_and_service_bus_truth_tables() {
        let message = sample();
        let sample = FilterSample::from(&message);
        for (expression, expected) in [
            ("sys.Label LIKE 'order-%' AND user.PRIORITY IN (5, 7)", true),
            ("Urgent = TRUE AND Priority >= +7e0", true),
            (
                "[Customer]]name] = 'O''Brien' AND \"region\" = 'west'",
                true,
            ),
            ("Priority > -9223372036854775808 AND region <> 'WEST'", true),
            ("'item_%' LIKE 'item!_!%' ESCAPE '!'", true),
            ("'😀' LIKE '_'", true),
            (
                "EXISTS(nullable) AND nullable IS NULL AND missing IS NULL",
                true,
            ),
            ("EXISTS(missing) OR missing IS NOT NULL", false),
            ("sys.MessageId IS NULL AND NOT (region = 'east')", true),
            ("NOT (missing = 1)", false),
            ("NOT EXISTS(missing) OR missing LIKE nullable", true),
            ("missing NOT IN (1, 2) OR missing NOT LIKE '%'", false),
            ("missing = 1 OR Priority = 7 AND Urgent = TRUE", true),
            ("NOT (missing = 1 AND Priority = 0)", true),
            ("nullable = NULL AND NOT (nullable <> NULL)", true),
            ("'a' LIKE '%' AND '' LIKE '%' AND 'a' NOT LIKE '_b'", true),
            (
                "sys.Label = 'order-created' AND Label = 'order-created'",
                false,
            ),
        ] {
            let filter = RuleFilter::Sql {
                expression: expression.into(),
            };
            let filter = PreparedFilter::new(&filter).expect(expression);
            let preview = filter.preview(&sample).expect(expression);
            assert_eq!(preview.matches, expected, "{expression}: {preview:?}");
            assert_eq!(filter.matches(&sample), Ok(expected), "{expression}");
        }
        let filter = RuleFilter::Sql {
            expression: "NOT (missing = 1)".into(),
        };
        let result = PreparedFilter::new(&filter)
            .expect("missing-property predicate")
            .preview(&sample)
            .expect("unknown is a valid evaluation");
        assert!(result.explanation.contains("unknown"));
        assert!(result.explanation.contains("missing"));
    }

    #[test]
    fn malformed_and_unsupported_sql_never_turn_into_matches() {
        let message = sample();
        let sample = FilterSample::from(&message);
        for expression in [
            "",
            "1 =",
            "Priority IN ()",
            "1 = 1 junk",
            "region = 'unclosed",
            "Urgent = true OR",
            "1 = 1; SET effect = 'mutated'",
            "sys.Nonexistent IS NULL",
            "sys.Subject = 'ignored alias'",
            "1 = 1 OR newid() = newid()",
            "Priority + 1 = 8",
            "region = @value",
            "Priority = '7'",
            "Mass² = 7",
            "Urgent = 1",
            "region LIKE 'west!' ESCAPE '!'",
            "1 = 1 OR missing LIKE 'west!' ESCAPE '!'",
        ] {
            let filter = RuleFilter::Sql {
                expression: expression.into(),
            };
            assert!(
                PreparedFilter::new(&filter)
                    .and_then(|f| f.matches(&sample))
                    .is_err(),
                "{expression}"
            );
        }
        let too_long = RuleFilter::Sql {
            expression: " ".repeat(4097),
        };
        assert!(matches!(
            PreparedFilter::new(&too_long),
            Err(PreviewError::Limit(_))
        ));
        let nested = RuleFilter::Sql {
            expression: format!("{}1=1", "NOT ".repeat(26)),
        };
        assert!(matches!(
            PreparedFilter::new(&nested),
            Err(PreviewError::Limit(_))
        ));
        let complex = RuleFilter::Sql {
            expression: format!("region LIKE '{}'", "%a".repeat(1000)),
        };
        let mut large = message;
        large
            .application_properties
            .push(("other".into(), "x".repeat(65_537).into()));
        assert!(FilterSample::from(&large).snapshot().is_err());
        large.application_properties = vec![("region".into(), "x".repeat(2000).into())];
        assert!(matches!(
            PreparedFilter::new(&complex)
                .expect("valid LIKE expression")
                .matches(&FilterSample::from(&large)),
            Err(PreviewError::Limit(_))
        ));
    }

    #[test]
    fn correlation_is_case_sensitive_and_requires_every_typed_field() {
        let mut message = sample();
        let mut filter = RuleFilter::empty_correlation();
        let RuleFilter::Correlation {
            correlation_id,
            properties,
            property_types,
            ..
        } = &mut filter
        else {
            unreachable!();
        };
        *correlation_id = Some("North".into());
        properties.extend([
            ("Priority".into(), "7".into()),
            ("Urgent".into(), "1".into()),
        ]);
        property_types.insert("Priority".into(), CorrelationPropertyType::Int);
        property_types.insert("Urgent".into(), CorrelationPropertyType::Boolean);
        let prepared = PreparedFilter::new(&filter).expect("typed Correlation filter");
        assert_eq!(prepared.matches(&FilterSample::from(&message)), Ok(true));

        let pinned = FilterSample::from(&message)
            .snapshot()
            .expect("bounded metadata");
        for wrong in [
            "7".into(),
            PropertyValue::Long(7),
            PropertyValue::Bool(true),
        ] {
            message.application_properties[0].1 = wrong;
            let preview = prepared
                .preview(&FilterSample::from(&message))
                .expect("type mismatch");
            assert!(!preview.matches);
            assert!(preview.explanation.contains("Priority"));
            assert!(preview.explanation.contains("Int"));
        }
        assert_eq!(prepared.matches(&pinned), Ok(true));
        message.correlation_id = Some("north".into());
        let preview = prepared
            .preview(&FilterSample::from(&message))
            .expect("case mismatch");
        assert!(!preview.matches);
        assert!(preview.explanation.contains("sys.CorrelationId"));
        assert!(PreparedFilter::new(&RuleFilter::empty_correlation()).is_err());
    }
}
