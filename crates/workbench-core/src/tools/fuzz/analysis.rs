//! Named columns for already captured HTTP responses.

use std::{cell::OnceCell, collections::BTreeMap, fmt, time::Duration};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::net::{OutboundResponse, ParseError, ParsedResponse};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Extractor {
    /// First body match. Group zero is the entire match.
    Regex { pattern: String, group: usize },
    /// First pair of literal delimiters, excluding the delimiters.
    Between { start: String, end: String },
    /// First value, using a case-insensitive field name.
    Header(String),
    /// RFC 6901 pointer. An empty pointer selects the whole document.
    JsonPointer(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisConfig {
    pub extractors: BTreeMap<String, Extractor>,
    /// Column name to body regular expression.
    pub grep: BTreeMap<String, String>,
}

#[derive(Debug)]
pub struct ColumnError {
    pub name: String,
    pub reason: String,
}

impl fmt::Display for ColumnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid column {:?}: {}", self.name, self.reason)
    }
}
impl std::error::Error for ColumnError {}

enum Compiled {
    Capture(Regex, usize),
    Between(String, String),
    Header(String),
    Json(String),
}

pub struct Analyzer {
    extractors: BTreeMap<String, Compiled>,
    grep: BTreeMap<String, Regex>,
}

fn valid_pointer(pointer: &str) -> bool {
    (pointer.is_empty() || pointer.starts_with('/'))
        && pointer
            .split('~')
            .skip(1)
            .all(|s| s.starts_with(['0', '1']))
}

impl AnalysisConfig {
    /// Validates column definitions and compiles patterns once.
    pub fn compile(&self) -> Result<Analyzer, ColumnError> {
        let mut extractors = BTreeMap::new();
        let mut grep = BTreeMap::new();
        for (name, spec) in &self.extractors {
            let error = |reason: &str| ColumnError {
                name: name.clone(),
                reason: reason.into(),
            };
            let column = match spec {
                Extractor::Regex { pattern, group } => {
                    let regex = Regex::new(pattern).map_err(|e| error(&e.to_string()))?;
                    if *group >= regex.captures_len() {
                        return Err(error("capture group out of range"));
                    }
                    Compiled::Capture(regex, *group)
                }
                Extractor::Between { start, end } => {
                    if start.is_empty() || end.is_empty() {
                        return Err(error("expected two non-empty delimiters"));
                    }
                    Compiled::Between(start.clone(), end.clone())
                }
                Extractor::Header(field) => {
                    if http::HeaderName::from_bytes(field.as_bytes()).is_err() {
                        return Err(error("invalid header name"));
                    }
                    Compiled::Header(field.clone())
                }
                Extractor::JsonPointer(pointer) => {
                    if !valid_pointer(pointer) {
                        return Err(error("invalid JSON pointer"));
                    }
                    Compiled::Json(pointer.clone())
                }
            };
            extractors.insert(name.clone(), column);
        }
        for (name, pattern) in &self.grep {
            let regex = Regex::new(pattern).map_err(|e| ColumnError {
                name: name.clone(),
                reason: e.to_string(),
            })?;
            grep.insert(name.clone(), regex);
        }
        Ok(Analyzer { extractors, grep })
    }
}

/// A summary without raw message bytes. Extracted values and Location may
/// contain sensitive data. Missing matches serialize as JSON null.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultRow {
    pub exchange_id: Option<i64>,
    pub status: u16,
    /// Length of the retained body in bytes.
    pub length: usize,
    pub words: usize,
    pub lines: usize,
    pub elapsed: Duration,
    pub content_type: Option<String>,
    pub location: Option<String>,
    pub extracted: BTreeMap<String, Option<String>>,
    pub grep: BTreeMap<String, bool>,
    pub reflected: bool,
    /// Zero to 100. Absent when the caller supplied no reference row.
    pub anomaly: Option<u8>,
}

impl ResultRow {
    /// A deterministic difference score. Status changes contribute 40 points,
    /// media type and redirect changes 10 each, relative body length changes
    /// up to 30, and changes in grep flags 10. Timing noise is ignored.
    pub fn difference(&self, reference: &Self) -> u8 {
        let relative = self.length.abs_diff(reference.length) as u128 * 30
            / self.length.max(reference.length).max(1) as u128;
        40 * u8::from(self.status != reference.status)
            + 10 * u8::from(self.content_type != reference.content_type)
            + 10 * u8::from(self.location != reference.location)
            + 10 * u8::from(self.grep != reference.grep)
            + relative as u8
    }
}

impl Analyzer {
    /// Inspect a saved response, optionally checking for a non-empty literal
    /// in its body. Text columns use lossy UTF-8. JSON uses original bytes,
    /// with invalid JSON or absent keys producing missing cells.
    pub fn analyze(
        &self,
        response: &OutboundResponse,
        literal: Option<&str>,
        baseline: Option<&ResultRow>,
    ) -> Result<ResultRow, ParseError> {
        let parsed = ParsedResponse::parse(&response.raw)?;
        let text = String::from_utf8_lossy(&parsed.body);
        let document = OnceCell::<Option<Value>>::new();
        let extract = |rule: &Compiled| -> Option<String> {
            match rule {
                Compiled::Capture(pattern, group) => {
                    Some(pattern.captures(&text)?.get(*group)?.as_str().to_owned())
                }
                Compiled::Between(start, end) => {
                    Some(text.split_once(start)?.1.split_once(end)?.0.to_owned())
                }
                Compiled::Header(name) => parsed.headers.get(name).map(str::to_owned),
                Compiled::Json(pointer) => {
                    let value = document
                        .get_or_init(|| serde_json::from_slice(&parsed.body).ok())
                        .as_ref()?
                        .pointer(pointer)?;
                    Some(match value {
                        Value::String(s) => s.clone(),
                        _ => value.to_string(),
                    })
                }
            }
        };
        let mut row = ResultRow {
            exchange_id: response.exchange_id,
            status: parsed.status,
            length: parsed.body.len(),
            words: text.split_whitespace().count(),
            lines: text.lines().count(),
            elapsed: response.elapsed,
            content_type: parsed.content_type(),
            location: parsed.headers.get("location").map(str::to_owned),
            extracted: self
                .extractors
                .iter()
                .map(|(name, spec)| (name.clone(), extract(spec)))
                .collect(),
            grep: self
                .grep
                .iter()
                .map(|(name, pattern)| (name.clone(), pattern.is_match(&text)))
                .collect(),
            reflected: literal.is_some_and(|s| !s.is_empty() && text.contains(s)),
            anomaly: None,
        };
        row.anomaly = baseline.map(|reference| row.difference(reference));
        Ok(row)
    }
}
