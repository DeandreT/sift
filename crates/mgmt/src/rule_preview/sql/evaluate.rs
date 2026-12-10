use std::{cmp::Ordering, fmt::Write as _};

use sift_core::message::PropertyValue;

use super::{Operand, Operator, Predicate, Property};
use crate::rule_preview::{
    FilterSample, MatchBudget, PreviewError, SYSTEM_NAMES, describe_property, quoted,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Truth {
    True,
    False,
    Unknown,
}

impl Truth {
    const fn from_bool(value: bool) -> Self {
        if value { Self::True } else { Self::False }
    }

    const fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    const fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            _ => Self::True,
        }
    }

    const fn or(self, other: Self) -> Self {
        self.not().and(other.not()).not()
    }

    const fn label(self) -> &'static str {
        match self {
            Self::True => "true",
            Self::False => "false",
            Self::Unknown => "unknown",
        }
    }
}

struct Evaluation<'a> {
    sample: &'a FilterSample<'a>,
    explanation: &'a mut Option<String>,
    conditions: usize,
    like_budget: usize,
    batch_budget: &'a mut MatchBudget,
}

impl Evaluation<'_> {
    fn record(&mut self, truth: Truth, describe: impl FnOnce() -> String) {
        if let Some(explanation) = self.explanation.as_mut()
            && self.conditions < 8
        {
            let _ = writeln!(explanation, "{} → {}.", describe(), truth.label());
        }
        self.conditions += 1;
    }
}

impl Predicate {
    pub(in crate::rule_preview) fn evaluate(
        &self,
        sample: &FilterSample<'_>,
        explanation: &mut Option<String>,
        batch_budget: &mut MatchBudget,
    ) -> Result<bool, PreviewError> {
        let mut evaluation = Evaluation {
            sample,
            explanation,
            conditions: 0,
            like_budget: 1_000_000,
            batch_budget,
        };
        let truth = self.eval(&mut evaluation)?;
        let conditions = evaluation.conditions;
        if let Some(explanation) = explanation {
            if conditions > 8 {
                let _ = writeln!(explanation, "… {} more conditions.", conditions - 8);
            }
            let summary = if truth == Truth::Unknown {
                "The full expression is unknown; only true matches."
            } else if truth == Truth::True {
                "The full expression is true."
            } else {
                "The full expression is false."
            };
            explanation.insert_str(0, &format!("{summary}\n"));
        }
        Ok(truth == Truth::True)
    }

    fn eval(&self, eval: &mut Evaluation<'_>) -> Result<Truth, PreviewError> {
        let sample = eval.sample;
        eval.batch_budget.charge(1 + sample.application.len())?;
        match self {
            Self::And(terms) => terms
                .iter()
                .try_fold(Truth::True, |truth, term| Ok(truth.and(term.eval(eval)?))),
            Self::Or(terms) => terms
                .iter()
                .try_fold(Truth::False, |truth, term| Ok(truth.or(term.eval(eval)?))),
            Self::Not(term) => Ok(term.eval(eval)?.not()),
            Self::Compare(left, operator, right) => {
                let lhs = left.resolve(sample)?;
                let rhs = right.resolve(sample)?;
                let truth = compare(lhs, *operator, rhs)?;
                eval.record(truth, || {
                    format!(
                        "{} {} {}",
                        left.describe(lhs),
                        operator.text(),
                        right.describe(rhs)
                    )
                });
                Ok(truth)
            }
            Self::Exists(property) | Self::IsNull(property) => {
                let value = property.resolve(sample)?;
                let truth = Truth::from_bool(match self {
                    Self::Exists(_) => !matches!(value, Value::Missing),
                    _ => value.is_null() || matches!(value, Value::Missing),
                });
                eval.record(truth, || match self {
                    Self::Exists(_) => format!("EXISTS ({})", property.describe(value)),
                    _ => format!("{} IS NULL", property.describe(value)),
                });
                Ok(truth)
            }
            Self::In(needle, choices) => {
                let value = needle.resolve(sample)?;
                let mut truth = Truth::False;
                let mut candidates = Vec::new();
                for candidate in choices {
                    let next = candidate.resolve(sample)?;
                    truth = truth.or(compare(value, Operator::Eq, next)?);
                    if eval.explanation.is_some() && candidates.len() < 6 {
                        candidates.push(candidate.describe(next));
                    }
                }
                eval.record(truth, || {
                    let suffix = if choices.len() > candidates.len() {
                        ", …"
                    } else {
                        ""
                    };
                    format!(
                        "{} IN ({}{suffix})",
                        needle.describe(value),
                        candidates.join(", ")
                    )
                });
                Ok(truth)
            }
            Self::Like(value, pattern, escape) => {
                let actual = value.resolve(sample)?;
                let expected = pattern.resolve(sample)?;
                let truth = like(
                    actual,
                    expected,
                    *escape,
                    &mut eval.like_budget,
                    eval.batch_budget,
                )?;
                eval.record(truth, || {
                    let suffix = escape.map_or_else(String::new, |ch| format!(" ESCAPE {ch:?}"));
                    format!(
                        "{} LIKE {}{suffix}",
                        value.describe(actual),
                        pattern.describe(expected)
                    )
                });
                Ok(truth)
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Value<'a> {
    Missing,
    Null,
    String(&'a str),
    Int(i64),
    Double(f64),
    Bool(bool),
    Amqp(&'a PropertyValue),
}

impl<'a> Value<'a> {
    const fn is_null(self) -> bool {
        matches!(self, Self::Null | Self::Amqp(PropertyValue::Null))
    }

    fn describe(self) -> String {
        match self {
            Self::Missing => "missing".into(),
            Self::Null => "null".into(),
            Self::String(value) => format!("{} (string)", quoted(value)),
            Self::Int(value) => format!("{value} (Int64)"),
            Self::Double(value) => format!("{value} (Double)"),
            Self::Bool(value) => format!("{value} (boolean)"),
            Self::Amqp(value) => describe_property(value),
        }
    }

    fn scalar(self) -> Result<Scalar<'a>, PreviewError> {
        use Number as N;
        use PropertyValue as P;
        use Scalar as S;
        Ok(match self {
            Self::String(value) => S::String(value),
            Self::Bool(value) => S::Bool(value),
            Self::Int(value) => S::Number(N::Signed(value)),
            Self::Double(value) => S::Number(N::Double(value)),
            Self::Amqp(P::String(value)) => S::String(value),
            Self::Amqp(P::Bool(value)) => S::Bool(*value),
            Self::Amqp(P::Long(value)) => S::Number(N::Signed(*value)),
            Self::Amqp(P::Double(bits)) => S::Number(N::Double(f64::from_bits(*bits))),
            Self::Amqp(P::Float(bits)) => S::Number(N::Float(f32::from_bits(*bits))),
            Self::Amqp(P::Byte(value)) => S::Number(N::Signed(i64::from(*value))),
            Self::Amqp(P::Short(value)) => S::Number(N::Signed(i64::from(*value))),
            Self::Amqp(P::Int(value)) => S::Number(N::Signed(i64::from(*value))),
            Self::Amqp(P::Ubyte(value)) => S::Number(N::Unsigned(u64::from(*value))),
            Self::Amqp(P::Ushort(value)) => S::Number(N::Unsigned(u64::from(*value))),
            Self::Amqp(P::Uint(value)) => S::Number(N::Unsigned(u64::from(*value))),
            Self::Amqp(P::Ulong(value)) => S::Number(N::UnsignedLong(*value)),
            _ => {
                return Err(PreviewError::Unsupported(format!(
                    "SQL comparison with {}",
                    self.describe()
                )));
            }
        })
    }
}

impl Property {
    fn resolve<'a>(&self, sample: &'a FilterSample<'_>) -> Result<Value<'a>, PreviewError> {
        if let Some(index) = self.system {
            return Ok(sample.system(index).map_or(Value::Null, Value::String));
        }
        Ok(sample
            .application(&self.name, sql_key_eq)?
            .map_or(Value::Missing, Value::Amqp))
    }

    fn describe(&self, value: Value<'_>) -> String {
        let name = self.system.map_or_else(
            || format!("user.{}", quoted(&self.name)),
            |index| format!("sys.{}", SYSTEM_NAMES[index]),
        );
        format!("{name} [{}]", value.describe())
    }
}

fn sql_key_eq(left: &str, right: &str) -> bool {
    if left.is_ascii() && right.is_ascii() {
        left.eq_ignore_ascii_case(right)
    } else {
        left.chars()
            .flat_map(char::to_lowercase)
            .eq(right.chars().flat_map(char::to_lowercase))
    }
}

impl Operand {
    fn resolve<'a>(&'a self, sample: &'a FilterSample<'_>) -> Result<Value<'a>, PreviewError> {
        Ok(match self {
            Self::Property(property) => return property.resolve(sample),
            Self::String(value) => Value::String(value),
            Self::Int(value) => Value::Int(*value),
            Self::Double(value) => Value::Double(*value),
            Self::Bool(value) => Value::Bool(*value),
            Self::Null => Value::Null,
        })
    }

    fn describe(&self, value: Value<'_>) -> String {
        match self {
            Self::Property(property) => property.describe(value),
            _ => value.describe(),
        }
    }
}

enum Scalar<'a> {
    Number(Number),
    Bool(bool),
    String(&'a str),
}

#[derive(Clone, Copy)]
enum Number {
    Signed(i64),
    Unsigned(u64),
    UnsignedLong(u64),
    Float(f32),
    Double(f64),
}

#[allow(clippy::cast_precision_loss)] // C# binary numeric promotions round the integer operand.
impl Number {
    fn double(self) -> f64 {
        match self {
            Self::Signed(value) => value as f64,
            Self::Unsigned(value) | Self::UnsignedLong(value) => value as f64,
            Self::Float(value) => f64::from(value),
            Self::Double(value) => value,
        }
    }

    fn float(self) -> f32 {
        match self {
            Self::Signed(value) => value as f32,
            Self::Unsigned(value) | Self::UnsignedLong(value) => value as f32,
            Self::Float(value) => value,
            Self::Double(_) => unreachable!("Double promotion takes precedence"),
        }
    }

    fn compare(self, other: Self) -> Result<Option<Ordering>, PreviewError> {
        use Number as N;
        Ok(match (self, other) {
            (N::Double(_), _) | (_, N::Double(_)) => self.double().partial_cmp(&other.double()),
            (N::Float(_), _) | (_, N::Float(_)) => self.float().partial_cmp(&other.float()),
            (N::UnsignedLong(_), N::Signed(_)) | (N::Signed(_), N::UnsignedLong(_)) => {
                return Err(PreviewError::Evaluation(
                    "signed integer and UInt64 cannot be compared without an explicit conversion"
                        .into(),
                ));
            }
            (left, right) => Some(left.integer().cmp(&right.integer())),
        })
    }

    fn integer(self) -> i128 {
        match self {
            Self::Signed(value) => i128::from(value),
            Self::Unsigned(value) | Self::UnsignedLong(value) => i128::from(value),
            _ => unreachable!(),
        }
    }
}

fn compare(left: Value<'_>, op: Operator, right: Value<'_>) -> Result<Truth, PreviewError> {
    use Operator as Op;
    if matches!(left, Value::Missing) || matches!(right, Value::Missing) {
        return Ok(Truth::Unknown);
    }
    let equality = matches!(op, Op::Eq | Op::Ne);
    let ordering = if left.is_null() || right.is_null() {
        if !equality {
            return Err(PreviewError::Unsupported(
                "ordering comparison with null; use IS NULL".into(),
            ));
        }
        Some(left.is_null().cmp(&right.is_null()))
    } else {
        match (left.scalar()?, right.scalar()?) {
            (Scalar::String(l), Scalar::String(r)) if equality => Some(l.cmp(r)),
            (Scalar::Bool(l), Scalar::Bool(r)) if equality => Some(l.cmp(&r)),
            (Scalar::Number(l), Scalar::Number(r)) => l.compare(r)?,
            _ => {
                return Err(PreviewError::Evaluation(format!(
                    "cannot compare {} {} {} without changing types",
                    left.describe(),
                    op.text(),
                    right.describe()
                )));
            }
        }
    };
    Ok(Truth::from_bool(match op {
        Op::Eq => ordering == Some(Ordering::Equal),
        Op::Ne => ordering != Some(Ordering::Equal),
        Op::Lt => ordering == Some(Ordering::Less),
        Op::Le => matches!(ordering, Some(Ordering::Less | Ordering::Equal)),
        Op::Gt => ordering == Some(Ordering::Greater),
        Op::Ge => matches!(ordering, Some(Ordering::Greater | Ordering::Equal)),
    }))
}

#[derive(Clone, Copy)]
enum LikeAtom {
    Many,
    One,
    Literal(char),
}

fn like(
    value: Value<'_>,
    pattern: Value<'_>,
    escape: Option<char>,
    budget: &mut usize,
    batch_budget: &mut MatchBudget,
) -> Result<Truth, PreviewError> {
    if matches!(value, Value::Missing) || matches!(pattern, Value::Missing) {
        return Ok(Truth::Unknown);
    }
    let pattern = match pattern {
        Value::String(pattern) => pattern,
        Value::Amqp(PropertyValue::String(pattern)) => pattern.as_str(),
        _ => {
            return Err(PreviewError::Evaluation(
                "LIKE requires a string pattern".into(),
            ));
        }
    };
    batch_budget.charge(pattern.len().saturating_add(1))?;
    let mut atoms = Vec::new();
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        atoms.push(if Some(ch) == escape {
            LikeAtom::Literal(chars.next().ok_or_else(|| {
                PreviewError::Invalid("LIKE pattern ends with its escape character".into())
            })?)
        } else {
            match ch {
                '%' => LikeAtom::Many,
                '_' => LikeAtom::One,
                _ => LikeAtom::Literal(ch),
            }
        });
    }
    let text = match value {
        Value::String(value) => value,
        Value::Amqp(PropertyValue::String(value)) => value.as_str(),
        _ => {
            return Err(PreviewError::Evaluation(
                "LIKE requires a string value".into(),
            ));
        }
    };
    let work = (text.len() + 1).saturating_mul(atoms.len() + 1);
    *budget = budget.checked_sub(work).ok_or(PreviewError::Limit(
        "LIKE pattern matching is too expensive",
    ))?;
    batch_budget.charge(work)?;

    // One DP row, updated in place. '%' either consumes the current character
    // (old cell) or consumes nothing (new previous cell).
    let mut row = vec![false; atoms.len() + 1];
    row[0] = true;
    for (index, atom) in atoms.iter().enumerate() {
        row[index + 1] = row[index] && matches!(atom, LikeAtom::Many);
    }
    for ch in text.chars() {
        let mut diagonal = row[0];
        row[0] = false;
        for (index, atom) in atoms.iter().enumerate() {
            let old = row[index + 1];
            row[index + 1] = match atom {
                LikeAtom::Many => old || row[index],
                LikeAtom::One => diagonal,
                LikeAtom::Literal(value) => diagonal && *value == ch,
            };
            diagonal = old;
        }
    }
    Ok(Truth::from_bool(row[atoms.len()]))
}
