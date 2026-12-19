use std::{fmt, ops::Range, sync::Arc};

use crate::browse::HistoryFilter;
use regex::bytes::{Regex, RegexBuilder};

/// Half-open UTF-8 byte offsets, including quotes for literal errors.
/// A missing token at end of input has an empty span.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueryError {
    pub span: Range<usize>,
    pub message: String,
}

impl QueryError {
    fn new(span: Range<usize>, message: impl Into<String>) -> Self {
        Self {
            span,
            message: message.into(),
        }
    }
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at bytes {}..{}",
            self.message, self.span.start, self.span.end
        )
    }
}
impl std::error::Error for QueryError {}

macro_rules! keywords {
    ($name:ident { $($variant:ident => $word:literal),+ $(,)? } $($extra:ident => $prefix:literal)*) => {
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub enum $name { $($variant,)+ $($extra(String),)* }
        impl $name {
            fn keyword(word: &str) -> Option<Self> {
                match word.to_ascii_lowercase().as_str() {
                    $($word => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    $(Self::$variant => f.write_str($word),)+
                    $(Self::$extra(name) => write!(f, "{}[{}]", $prefix, quote(name)),)*
                }
            }
        }
    }
}

keywords!(Field {
    Method => "req.method", Host => "req.host", Port => "req.port",
    Path => "req.path", Query => "req.query", Ext => "req.ext",
    Headers => "req.headers", RequestBody => "req.body", RequestLen => "req.len",
    RequestRaw => "req.raw", Status => "resp.status", ResponseLen => "resp.len",
    ResponseBody => "resp.body", Mime => "resp.mime", Time => "resp.time",
    ResponseRaw => "resp.raw", Id => "row.id", Source => "source",
    Scope => "scope", Color => "color", Note => "note", State => "state",
} ReqHeader => "req.header" RespHeader => "resp.header");

impl Field {
    pub(super) fn numeric(&self) -> bool {
        matches!(
            self,
            Self::Port
                | Self::RequestLen
                | Self::Status
                | Self::ResponseLen
                | Self::Time
                | Self::Id
        )
    }
}

keywords!(Op {
    Eq => "eq", Ne => "ne", Gt => "gt", Gte => "gte", Lt => "lt", Lte => "lte",
    Cont => "cont", Ncont => "ncont", Like => "like", Nlike => "nlike",
    Regex => "regex", Nregex => "nregex",
});

impl Op {
    fn parse(word: &str) -> Option<Self> {
        match word {
            "=" => Some(Self::Eq),
            "!=" => Some(Self::Ne),
            ">" => Some(Self::Gt),
            ">=" => Some(Self::Gte),
            "<" => Some(Self::Lt),
            "<=" => Some(Self::Lte),
            "~" => Some(Self::Regex),
            w if w.eq_ignore_ascii_case("contains") => Some(Self::Cont),
            _ => Self::keyword(word),
        }
    }
    pub(super) fn negative(&self) -> bool {
        matches!(self, Self::Ne | Self::Ncont | Self::Nlike | Self::Nregex)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Value {
    Number(i64),
    Text(String),
}

#[derive(Clone, Debug)]
pub struct Predicate {
    pub(super) field: Field,
    pub(super) op: Op,
    pub(super) value: Value,
    pub(super) pattern: Option<Arc<Regex>>,
}

impl Predicate {
    pub fn field(&self) -> &Field {
        &self.field
    }
    pub fn op(&self) -> &Op {
        &self.op
    }
    pub fn value(&self) -> &Value {
        &self.value
    }
}

impl PartialEq for Predicate {
    fn eq(&self, other: &Self) -> bool {
        self.field == other.field && self.op == other.op && self.value == other.value
    }
}
impl Eq for Predicate {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Expr {
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    Compare(Predicate),
    Anywhere(String),
    Preset(String),
}

fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::And(xs) | Self::Or(xs) => {
                let join = if matches!(self, Self::And(_)) {
                    " and "
                } else {
                    " or "
                };
                for (i, x) in xs.iter().enumerate() {
                    if i != 0 {
                        f.write_str(join)?;
                    }
                    if matches!(x, Self::Or(_)) || matches!((self, x), (Self::And(_), Self::And(_)))
                    {
                        write!(f, "({x})")?;
                    } else {
                        x.fmt(f)?;
                    }
                }
                Ok(())
            }
            Self::Not(x) if matches!(**x, Self::And(_) | Self::Or(_)) => write!(f, "not ({x})"),
            Self::Not(x) => write!(f, "not {x}"),
            Self::Preset(s) => write!(f, "preset:{}", quote(s)),
            Self::Anywhere(s) => f.write_str(&quote(s)),
            Self::Compare(p) => {
                write!(f, "{} {} ", p.field, p.op)?;
                match &p.value {
                    Value::Text(s) => f.write_str(&quote(s)),
                    Value::Number(n) => n.fmt(f),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Word,
    String,
    Symbol,
    End,
}

#[derive(Debug, Clone)]
struct Token {
    kind: Kind,
    text: String,
    span: Range<usize>,
}
impl Token {
    fn is(&self, text: &str) -> bool {
        self.kind != Kind::String && self.text.eq_ignore_ascii_case(text)
    }
    fn error(&self, message: impl Into<String>) -> QueryError {
        QueryError::new(self.span.clone(), message)
    }
}

const MAX_INPUT: usize = 32768;
const MAX_DEPTH: usize = 32;

fn lex(input: &str) -> Result<Vec<Token>, QueryError> {
    let mut tokens = Vec::new();
    let mut chars = input.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        let symbol = |c: char| "()[]=:!<>~".contains(c);
        let (kind, text) = if matches!(c, '\'' | '"') {
            let mut s = String::new();
            loop {
                let Some((pos, ch)) = chars.next() else {
                    return Err(QueryError::new(start..input.len(), "unterminated string"));
                };
                if ch == c {
                    break;
                }
                s.push(if ch == '\\' {
                    match chars.next() {
                        Some((_, 'n')) => '\n',
                        Some((_, 't')) => '\t',
                        Some((_, 'r')) => '\r',
                        Some((_, v @ ('"' | '\'' | '\\'))) => v,
                        Some((_, v)) => {
                            return Err(QueryError::new(
                                pos..pos + 1 + v.len_utf8(),
                                "invalid escape",
                            ));
                        }
                        None => return Err(QueryError::new(pos..input.len(), "unfinished escape")),
                    }
                } else {
                    ch
                });
            }
            (Kind::String, s)
        } else if symbol(c) {
            let mut s = c.to_string();
            if matches!(c, '!' | '<' | '>') && chars.next_if(|&(_, v)| v == '=').is_some() {
                s.push('=');
            }
            (Kind::Symbol, s)
        } else {
            let mut s = c.to_string();
            while let Some((_, v)) = chars
                .next_if(|&(_, v)| !v.is_whitespace() && !symbol(v) && !matches!(v, '\'' | '"'))
            {
                s.push(v);
            }
            (Kind::Word, s)
        };
        let end = chars.peek().map_or(input.len(), |&(i, _)| i);
        tokens.push(Token {
            kind,
            text,
            span: start..end,
        });
    }
    tokens.push(Token {
        kind: Kind::End,
        text: String::new(),
        span: input.len()..input.len(),
    });
    Ok(tokens)
}

type Resolver<'a> = dyn Fn(&str) -> Option<String> + 'a;

struct Budget<'a> {
    resolver: Option<&'a Resolver<'a>>,
    stack: Vec<String>,
    bytes: usize,
    atoms: usize,
}

impl Budget<'_> {
    fn parse(&mut self, input: &str, depth: usize) -> Result<Expr, QueryError> {
        if input.len() > self.bytes {
            return Err(QueryError::new(0..input.len(), "query too long"));
        }
        self.bytes -= input.len();
        let mut p = Parser {
            tokens: lex(input)?.into_iter().peekable(),
            budget: self,
        };
        let expr = p.group(depth, "or")?;
        if p.peek().kind != Kind::End {
            return Err(p.peek().error("expected 'and', 'or', or end of query"));
        }
        Ok(expr)
    }
}

struct Parser<'a, 'b> {
    tokens: std::iter::Peekable<std::vec::IntoIter<Token>>,
    budget: &'a mut Budget<'b>,
}

impl Parser<'_, '_> {
    fn peek(&mut self) -> &Token {
        self.tokens.peek().expect("end token")
    }
    fn take(&mut self) -> Token {
        self.tokens.next().expect("end token")
    }
    fn eat(&mut self, text: &str) -> bool {
        self.tokens.next_if(|t| t.is(text)).is_some()
    }
    fn require(&mut self, text: &str) -> Result<(), QueryError> {
        if self.eat(text) {
            Ok(())
        } else {
            Err(self.peek().error(format!("expected {text}")))
        }
    }
    fn value(&mut self) -> Result<Token, QueryError> {
        let t = self.take();
        if !matches!(t.kind, Kind::Word | Kind::String) || t.is("and") || t.is("or") || t.is("not")
        {
            return Err(t.error("expected a value"));
        }
        Ok(t)
    }
    fn group(&mut self, depth: usize, join: &str) -> Result<Expr, QueryError> {
        let mut items = Vec::new();
        loop {
            items.push(if join == "or" {
                self.group(depth, "and")?
            } else {
                self.factor(depth)?
            });
            if !self.eat(join) {
                break;
            }
        }
        Ok(if items.len() == 1 {
            items.pop().unwrap()
        } else if join == "or" {
            Expr::Or(items)
        } else {
            Expr::And(items)
        })
    }

    fn factor(&mut self, depth: usize) -> Result<Expr, QueryError> {
        if depth > MAX_DEPTH {
            return Err(self.peek().error("query nesting too deep"));
        }
        if self.eat("not") {
            return Ok(Expr::Not(Box::new(self.factor(depth + 1)?)));
        }
        if self.eat("(") {
            let expr = self.group(depth + 1, "or")?;
            self.require(")")?;
            return Ok(expr);
        }
        if self.budget.atoms == 0 {
            return Err(self.peek().error("too many predicates"));
        }
        self.budget.atoms -= 1;
        let first = self.value()?;
        if first.is("preset") && self.eat(":") {
            let name = self.value()?;
            if name.text.trim().is_empty() {
                return Err(name.error("empty preset name"));
            }
            let Some(resolve) = self.budget.resolver else {
                return Ok(Expr::Preset(name.text));
            };
            if self.budget.stack.contains(&name.text) {
                return Err(name.error("cyclic preset"));
            }
            let input = resolve(&name.text).ok_or_else(|| name.error("unknown preset"))?;
            self.budget.stack.push(name.text.clone());
            let result = self.budget.parse(&input, depth + 1);
            self.budget.stack.pop();
            return result.map_err(|e| name.error(format!("preset {:?} has error {e}", name.text)));
        }
        if first.kind == Kind::String {
            return Ok(Expr::Anywhere(first.text));
        }
        let field = if first.is("req.header") || first.is("resp.header") {
            self.require("[")?;
            let name = self.value()?;
            if http::HeaderName::from_bytes(name.text.as_bytes()).is_err() {
                return Err(name.error("invalid header name"));
            }
            self.require("]")?;
            if first.is("req.header") {
                Field::ReqHeader(name.text)
            } else {
                Field::RespHeader(name.text)
            }
        } else if let Some(field) = Field::keyword(&first.text) {
            field
        } else if self.peek().kind == Kind::End
            || self.peek().is(")")
            || self.peek().is("and")
            || self.peek().is("or")
        {
            return Ok(Expr::Anywhere(first.text));
        } else {
            return Err(first.error("unknown query field"));
        };
        let operator = self.take();
        let op = Op::parse(&operator.text)
            .filter(|_| operator.kind != Kind::String)
            .ok_or_else(|| operator.error("expected a comparison operator"))?;
        let t = self.value()?;
        let pattern = match op {
            Op::Like | Op::Nlike => {
                let wildcard = regex::escape(&t.text).replace('%', ".*").replace('_', ".");
                Some(format!(r"(?is)\A{wildcard}\z"))
            }
            Op::Regex | Op::Nregex => Some(t.text.clone()),
            // Use the regex engine's literal search on arbitrary bytes. This
            // also avoids quadratic scans for long repeated literal prefixes.
            Op::Cont | Op::Ncont if field == Field::Host => {
                Some(regex::escape(&t.text.to_ascii_lowercase()))
            }
            Op::Cont | Op::Ncont => Some(regex::escape(&t.text)),
            _ => None,
        };
        let pattern = pattern
            .map(|s| {
                compile_pattern(&s, false)
                    .map(Arc::new)
                    .map_err(|e| t.error(e.to_string()))
            })
            .transpose()?;
        let value = if field.numeric() && pattern.is_none() {
            Value::Number(
                t.text
                    .parse()
                    .map_err(|_| t.error("expected a 64-bit integer"))?,
            )
        } else {
            Value::Text(t.text)
        };
        Ok(Expr::Compare(Predicate {
            field,
            op,
            value,
            pattern,
        }))
    }
}

pub(super) fn compile_pattern(pattern: &str, insensitive: bool) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .case_insensitive(insensitive)
        .size_limit(1024 * 1024)
        .build()
}

pub(super) fn resolve(input: &str, resolver: Option<&Resolver<'_>>) -> Result<Expr, QueryError> {
    Budget {
        resolver,
        stack: Vec::new(),
        bytes: MAX_INPUT,
        atoms: 128,
    }
    .parse(input, 0)
}

/// Parse and validate types and patterns, retaining unresolved preset names.
pub fn parse(input: &str) -> Result<Expr, QueryError> {
    resolve(input, None)
}

/// Canonical text suitable for storage. Preset references remain symbolic.
pub fn normalize(input: &str) -> Result<String, QueryError> {
    let normalized = parse(input)?.to_string();
    if normalized.len() > MAX_INPUT {
        return Err(QueryError::new(0..input.len(), "normalized query too long"));
    }
    Ok(normalized)
}

/// Import the three v1 equality terms, including contradictory filters.
pub fn translate_history(input: &str) -> Result<String, QueryError> {
    let old = HistoryFilter::parse(input)
        .map_err(|e| QueryError::new(e.offset..e.offset, e.to_string()))?;
    if old.impossible {
        return Ok("row.id lt 0".into());
    }
    let mut terms = Vec::new();
    if let Some(method) = old.method {
        terms.push(format!("req.method eq {}", quote(&method)));
    }
    if let Some(host) = old.host {
        terms.push(format!("req.host eq {}", quote(&host)));
    }
    if let Some(status) = old.status {
        terms.push(format!("resp.status eq {status}"));
    }
    normalize(&terms.join(" and "))
}
