//! Bounded predicate grammar for a subset of Service Bus SQL filters.

use super::{PreviewError, SYSTEM_NAMES, quoted};
use unicode_general_category::{GeneralCategory as Category, get_general_category};

mod evaluate;

const MAX_SQL_BYTES: usize = 4096;
const MAX_TOKENS: usize = 192;
const MAX_DEPTH: usize = 24;

#[derive(Debug)]
pub(super) enum Predicate {
    And(Vec<Self>),
    Or(Vec<Self>),
    Not(Box<Self>),
    Compare(Operand, Operator, Operand),
    Exists(Property),
    IsNull(Property),
    In(Operand, Vec<Operand>),
    Like(Operand, Operand, Option<char>),
}

#[derive(Debug)]
pub(super) struct Property {
    name: String,
    system: Option<usize>,
}

#[derive(Debug)]
pub(super) enum Operand {
    Property(Property),
    String(String),
    Int(i64),
    Double(f64),
    Bool(bool),
    Null,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Operator {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Operator {
    const fn text(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "<>",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        }
    }
}

#[derive(Debug, PartialEq)]
enum Token<'a> {
    Word(&'a str),
    Identifier(String),
    String(String),
    Number(&'a str),
    Compare(Operator),
    Open,
    Close,
    Dot,
    Comma,
    Sign(char),
    Unsupported(char),
}

pub(super) fn check_size(expression: &str) -> Result<(), PreviewError> {
    if expression.len() > MAX_SQL_BYTES {
        return Err(PreviewError::Limit("SQL expression exceeds 4096 bytes"));
    }
    Ok(())
}

pub(super) fn parse(expression: &str) -> Result<Predicate, PreviewError> {
    let mut lex = Lexer { rest: expression };
    let mut tokens = Vec::new();
    while let Some(token) = lex.token()? {
        if tokens.len() == MAX_TOKENS {
            return Err(PreviewError::Limit("SQL expression has too many tokens"));
        }
        tokens.push((token, expression.len() - lex.rest.len()));
    }
    let mut parser = Parser {
        tokens: tokens.into_iter().peekable(),
        end: expression.len(),
    };
    let predicate = parser.or(0)?;
    if parser.peek().is_some() {
        return Err(parser.expected("end of the filter"));
    }
    Ok(predicate)
}

struct Lexer<'a> {
    rest: &'a str,
}

impl<'a> Lexer<'a> {
    fn take(&mut self) -> Option<char> {
        let ch = self.rest.chars().next()?;
        self.rest = &self.rest[ch.len_utf8()..];
        Some(ch)
    }

    fn strip(&mut self, ch: char) -> bool {
        if let Some(rest) = self.rest.strip_prefix(ch) {
            self.rest = rest;
            true
        } else {
            false
        }
    }

    fn take_while(&mut self, matches: impl Fn(char) -> bool) {
        while self.rest.starts_with(&matches) {
            self.take();
        }
    }

    fn delimited(&mut self, closing: char) -> Result<String, PreviewError> {
        let mut value = String::new();
        while let Some(ch) = self.take() {
            if ch == closing && !self.strip(closing) {
                return Ok(value);
            }
            value.push(ch);
        }
        Err(PreviewError::Invalid(
            "unterminated string or identifier".into(),
        ))
    }

    fn number(&mut self, start: &'a str, has_dot: bool) -> &'a str {
        let digit = |c: char| c.is_ascii_digit();
        self.take_while(digit);
        if !has_dot && self.strip('.') {
            self.take_while(digit);
        }
        if self.strip('e') || self.strip('E') {
            if !self.strip('+') {
                self.strip('-');
            }
            self.take_while(digit);
        }
        &start[..start.len() - self.rest.len()]
    }

    fn token(&mut self) -> Result<Option<Token<'a>>, PreviewError> {
        use Operator as Op;
        self.rest = self.rest.trim_start();
        let start = self.rest;
        let Some(ch) = self.take() else {
            return Ok(None);
        };
        Ok(Some(match ch {
            '(' => Token::Open,
            ')' => Token::Close,
            ',' => Token::Comma,
            '+' | '-' => Token::Sign(ch),
            '.' if !self.rest.starts_with(|c: char| c.is_ascii_digit()) => Token::Dot,
            '=' => Token::Compare(Op::Eq),
            '<' if self.strip('=') => Token::Compare(Op::Le),
            '<' if self.strip('>') => Token::Compare(Op::Ne),
            '<' => Token::Compare(Op::Lt),
            '>' if self.strip('=') => Token::Compare(Op::Ge),
            '>' => Token::Compare(Op::Gt),
            '!' if self.strip('=') => Token::Compare(Op::Ne),
            '\'' => Token::String(self.delimited('\'')?),
            '"' => Token::Identifier(self.delimited('"')?),
            '[' => Token::Identifier(self.delimited(']')?),
            '0'..='9' | '.' => Token::Number(self.number(start, ch == '.')),
            _ if is_letter(ch) => {
                self.take_while(|c| {
                    c == '_' || is_letter(c) || get_general_category(c) == Category::DecimalNumber
                });
                Token::Word(&start[..start.len() - self.rest.len()])
            }
            _ => Token::Unsupported(ch),
        }))
    }
}

fn is_letter(ch: char) -> bool {
    matches!(
        get_general_category(ch),
        Category::LowercaseLetter
            | Category::UppercaseLetter
            | Category::TitlecaseLetter
            | Category::ModifierLetter
            | Category::OtherLetter
    )
}

type TokenStream<'a> = std::iter::Peekable<std::vec::IntoIter<(Token<'a>, usize)>>;

struct Parser<'a> {
    tokens: TokenStream<'a>,
    end: usize,
}

impl<'a> Parser<'a> {
    fn peek(&mut self) -> Option<&Token<'a>> {
        self.tokens.peek().map(|(token, _)| token)
    }

    fn next(&mut self) -> Option<Token<'a>> {
        self.tokens.next().map(|(token, _)| token)
    }

    fn eat(&mut self, token: &Token<'_>) -> bool {
        if self.peek().is_some_and(|next| next == token) {
            self.next();
            true
        } else {
            false
        }
    }

    fn keyword(&mut self, expected: &str) -> bool {
        if matches!(self.peek(), Some(Token::Word(word)) if word.eq_ignore_ascii_case(expected)) {
            self.next();
            true
        } else {
            false
        }
    }

    fn expected(&mut self, description: &str) -> PreviewError {
        let at = self.tokens.peek().map_or(self.end, |(_, end)| *end);
        match self.peek() {
            Some(Token::Unsupported(ch)) => {
                PreviewError::Unsupported(format!("operator or token {ch:?} near byte {at}"))
            }
            Some(Token::Sign(ch)) => {
                PreviewError::Unsupported(format!("arithmetic operator {ch:?} near byte {at}"))
            }
            _ => PreviewError::Invalid(format!("expected {description} near byte {at}")),
        }
    }

    fn require(&mut self, token: &Token<'_>, description: &str) -> Result<(), PreviewError> {
        if self.eat(token) {
            Ok(())
        } else {
            Err(self.expected(description))
        }
    }

    fn or(&mut self, depth: usize) -> Result<Predicate, PreviewError> {
        let first = self.and(depth)?;
        if !self.keyword("OR") {
            return Ok(first);
        }
        let mut terms = vec![first];
        loop {
            terms.push(self.and(depth)?);
            if !self.keyword("OR") {
                return Ok(Predicate::Or(terms));
            }
        }
    }

    fn and(&mut self, depth: usize) -> Result<Predicate, PreviewError> {
        let first = self.term(depth)?;
        if !self.keyword("AND") {
            return Ok(first);
        }
        let mut terms = vec![first];
        loop {
            terms.push(self.term(depth)?);
            if !self.keyword("AND") {
                return Ok(Predicate::And(terms));
            }
        }
    }

    fn term(&mut self, depth: usize) -> Result<Predicate, PreviewError> {
        if depth >= MAX_DEPTH {
            return Err(PreviewError::Limit("SQL predicates are nested too deeply"));
        }
        if self.keyword("NOT") {
            return Ok(Predicate::Not(Box::new(self.term(depth + 1)?)));
        }
        if self.eat(&Token::Open) {
            let group = self.or(depth + 1)?;
            self.require(&Token::Close, "')'")?;
            return Ok(group);
        }
        if self.keyword("EXISTS") {
            self.require(&Token::Open, "'(' after EXISTS")?;
            let property = self.property_operand()?;
            self.require(&Token::Close, "')'")?;
            return Ok(Predicate::Exists(property));
        }
        let left = self.operand()?;
        if let Some(Token::Compare(op)) = self.peek() {
            let op = *op;
            self.next();
            return Ok(Predicate::Compare(left, op, self.operand()?));
        }
        if self.keyword("IS") {
            let negate = self.keyword("NOT");
            if !self.keyword("NULL") {
                return Err(self.expected("NULL after IS or IS NOT"));
            }
            let Operand::Property(property) = left else {
                return Err(PreviewError::Invalid("IS NULL requires a property".into()));
            };
            return Ok(negated(Predicate::IsNull(property), negate));
        }
        let negate = self.keyword("NOT");
        if self.keyword("IN") {
            self.require(&Token::Open, "'(' after IN")?;
            let mut list = vec![self.operand()?];
            while self.eat(&Token::Comma) {
                list.push(self.operand()?);
            }
            self.require(&Token::Close, "')' after IN values")?;
            return Ok(negated(Predicate::In(left, list), negate));
        }
        if self.keyword("LIKE") {
            let pattern = self.operand()?;
            let escape = if self.keyword("ESCAPE") {
                let Operand::String(text) = self.operand()? else {
                    return Err(PreviewError::Unsupported(
                        "ESCAPE requires a literal".into(),
                    ));
                };
                let mut chars = text.chars();
                match (chars.next(), chars.next()) {
                    (Some(ch), None) => Some(ch),
                    _ => {
                        return Err(PreviewError::Invalid(
                            "ESCAPE requires one character".into(),
                        ));
                    }
                }
            } else {
                None
            };
            if let (Operand::String(text), Some(escape)) = (&pattern, escape)
                && !text
                    .chars()
                    .rev()
                    .take_while(|&ch| ch == escape)
                    .count()
                    .is_multiple_of(2)
            {
                return Err(PreviewError::Invalid(
                    "LIKE pattern ends with its escape character".into(),
                ));
            }
            return Ok(negated(Predicate::Like(left, pattern, escape), negate));
        }
        Err(self.expected("a comparison, IS NULL, IN, or LIKE"))
    }

    fn operand(&mut self) -> Result<Operand, PreviewError> {
        match self.peek() {
            Some(Token::Number(_) | Token::Sign(_)) => self.number(),
            Some(Token::String(_)) => {
                if let Some(Token::String(value)) = self.next() {
                    Ok(Operand::String(value))
                } else {
                    Err(self.expected("a string"))
                }
            }
            Some(Token::Open) => Err(PreviewError::Unsupported(
                "grouped value expressions; group whole predicates instead".into(),
            )),
            _ => {
                if self.keyword("TRUE") {
                    Ok(Operand::Bool(true))
                } else if self.keyword("FALSE") {
                    Ok(Operand::Bool(false))
                } else if self.keyword("NULL") {
                    Ok(Operand::Null)
                } else {
                    self.property_operand().map(Operand::Property)
                }
            }
        }
    }

    fn number(&mut self) -> Result<Operand, PreviewError> {
        let sign = match self.peek() {
            Some(Token::Sign('-')) => "-",
            Some(Token::Sign('+')) => "+",
            _ => "",
        };
        if !sign.is_empty() {
            self.next();
        }
        if !matches!(self.peek(), Some(Token::Number(_))) {
            return Err(self.expected("a numeric literal"));
        }
        let Some(Token::Number(number)) = self.next() else {
            return Err(self.expected("a numeric literal"));
        };
        let text = format!("{sign}{number}");
        if number.contains(['.', 'e', 'E']) {
            text.parse::<f64>()
                .ok()
                .filter(|value| value.is_finite())
                .map(Operand::Double)
                .ok_or_else(|| PreviewError::Invalid("expected a finite Double literal".into()))
        } else {
            text.parse::<i64>()
                .map(Operand::Int)
                .map_err(|_| PreviewError::Invalid("integer literal is outside Int64 range".into()))
        }
    }

    fn property_operand(&mut self) -> Result<Property, PreviewError> {
        let (first, quoted_name) = self.identifier()?;
        if self.peek() == Some(&Token::Open) {
            return Err(PreviewError::Unsupported(format!(
                "function {}",
                quoted(&first)
            )));
        }
        if !quoted_name && self.eat(&Token::Dot) {
            let (name, _) = self.identifier()?;
            let system =
                if first.eq_ignore_ascii_case("sys") {
                    Some(
                    SYSTEM_NAMES.iter().position(|key| key.eq_ignore_ascii_case(&name))
                        .ok_or_else(|| PreviewError::Unsupported(format!(
                            "system property sys.{} is unknown or unavailable to local preview",
                            quoted(&name)
                        )))?,
                )
                } else if first.eq_ignore_ascii_case("user") {
                    None
                } else {
                    return Err(PreviewError::Invalid(
                        "property scope must be sys or user".into(),
                    ));
                };
            Ok(Property { name, system })
        } else {
            Ok(Property {
                name: first,
                system: None,
            })
        }
    }

    fn identifier(&mut self) -> Result<(String, bool), PreviewError> {
        const RESERVED: [&str; 12] = [
            "AND", "OR", "NOT", "EXISTS", "IS", "NULL", "IN", "LIKE", "ESCAPE", "TRUE", "FALSE",
            "BETWEEN",
        ];
        match self.peek() {
            Some(Token::Word(word))
                if !RESERVED.iter().any(|name| word.eq_ignore_ascii_case(name)) =>
            {
                let name = (*word).to_owned();
                self.next();
                Ok((name, false))
            }
            Some(Token::Identifier(_)) => match self.next() {
                Some(Token::Identifier(name)) if !name.is_empty() => Ok((name, true)),
                _ => Err(PreviewError::Invalid("empty property name".into())),
            },
            _ => Err(self.expected("a property name or literal")),
        }
    }
}

fn negated(predicate: Predicate, negate: bool) -> Predicate {
    if negate {
        Predicate::Not(Box::new(predicate))
    } else {
        predicate
    }
}
