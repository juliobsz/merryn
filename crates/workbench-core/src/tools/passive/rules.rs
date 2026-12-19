//! JSON response policy documents. Only literal templates are accepted.
//! A matching policy emits a status observation, never regex captures.
//! Example condition:
//! ```json
//! {"op":"all","conditions":[{"op":"status","value":200},
//!     {"op":"header-absent","name":"X-Content-Type-Options"}]}
//! ```

use super::{Check, Exchange, Finding, Incomplete, Severity};
use crate::tools::findings::Confidence;
use regex::bytes::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::fmt;

const MAX_DOCUMENT: usize = 32768;
const MAX_NODES: usize = 48;
const MAX_DEPTH: usize = 10;
const MAX_PATTERNS: usize = 8;
pub const DEFAULT_BUDGET: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Request,
    #[default]
    Response,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Condition {
    HeaderPresent {
        #[serde(default)]
        side: Side,
        name: String,
    },
    HeaderAbsent {
        #[serde(default)]
        side: Side,
        name: String,
    },
    HeaderMatches {
        #[serde(default)]
        side: Side,
        name: String,
        pattern: String,
    },
    Status {
        value: u16,
    },
    Mime {
        value: String,
    },
    /// Matches the resource URL after user info, query and fragment removal.
    UrlRegex {
        pattern: String,
    },
    BodyRegex {
        pattern: String,
    },
    All {
        conditions: Vec<Condition>,
    },
    Any {
        conditions: Vec<Condition>,
    },
    Not {
        condition: Box<Condition>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FindingTemplate {
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub remediation: String,
    #[serde(default)]
    pub confidence: Confidence,
    #[serde(default)]
    pub references: Vec<String>,
    #[serde(default)]
    pub cwe: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub version: String,
    pub severity: Severity,
    pub condition: Condition,
    pub finding: FindingTemplate,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleError(pub String);
impl fmt::Display for RuleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for RuleError {}

#[derive(Debug)]
pub struct CustomCheck {
    rule: Rule,
    root: Predicate,
    budget: usize,
}

#[derive(Debug)]
enum Predicate {
    Header(Side, String, Option<Regex>),
    Status(u16),
    Mime(String),
    Url(Regex),
    Body(Regex),
    Group { all: bool, children: Vec<Self> },
    Not(Box<Self>),
}

impl CustomCheck {
    pub fn from_json(text: &str) -> Result<Self, RuleError> {
        if text.len() > MAX_DOCUMENT {
            return Err(RuleError("rule exceeds 32768 bytes".into()));
        }
        let rule: Rule = serde_json::from_str(text)
            .map_err(|e| RuleError(format!("invalid policy JSON at {e}")))?;
        Self::compile(rule)
    }

    pub fn compile(rule: Rule) -> Result<Self, RuleError> {
        for (name, value) in [("id", &rule.id), ("version", &rule.version)] {
            if value.is_empty()
                || value.len() > 64
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err(RuleError(format!(
                    "{name} must contain 1–64 ASCII letters, digits, dots, underscores or hyphens"
                )));
            }
        }
        if rule.finding.title.trim().is_empty() {
            return Err(RuleError("finding.title cannot be empty".into()));
        }
        let root = Compiler::default().compile(&rule.condition, 1, "condition")?;
        if serde_json::to_vec(&rule)
            .map_err(|e| RuleError(e.to_string()))?
            .len()
            > MAX_DOCUMENT
        {
            return Err(RuleError("normalized rule exceeds 32768 bytes".into()));
        }
        Ok(Self {
            rule,
            root,
            budget: DEFAULT_BUDGET,
        })
    }

    pub fn rule(&self) -> &Rule {
        &self.rule
    }

    /// Lower the per-exchange limit. Charges one unit per visited node and
    /// field, plus the input length for each regex search.
    pub fn with_budget(mut self, units: usize) -> Self {
        self.budget = units.min(DEFAULT_BUDGET);
        self
    }
}

#[derive(Default)]
struct Compiler {
    nodes: usize,
    patterns: usize,
}

impl Compiler {
    fn pattern(&mut self, pattern: &str, path: &str) -> Result<Regex, RuleError> {
        self.patterns += 1;
        if self.patterns > MAX_PATTERNS || pattern.is_empty() || pattern.len() > 512 {
            return Err(RuleError(format!(
                "{path}.pattern needs 1–512 bytes, maximum 8 patterns per rule"
            )));
        }
        RegexBuilder::new(pattern)
            .size_limit(128 * 1024)
            .dfa_size_limit(128 * 1024)
            .nest_limit(32)
            .build()
            .map_err(|e| RuleError(format!("{path}.pattern is invalid or too complex: {e}")))
    }

    fn compile(&mut self, c: &Condition, depth: usize, path: &str) -> Result<Predicate, RuleError> {
        use Condition::*;
        self.nodes += 1;
        if depth > MAX_DEPTH || self.nodes > MAX_NODES {
            return Err(RuleError(format!("{path} exceeds 10 levels or 48 nodes")));
        }
        Ok(match c {
            HeaderPresent { side, name }
            | HeaderAbsent { side, name }
            | HeaderMatches { side, name, .. } => {
                if name.len() > 128 || http::HeaderName::from_bytes(name.as_bytes()).is_err() {
                    return Err(RuleError(format!(
                        "{path}.name is not a valid HTTP header name"
                    )));
                }
                let regex = match c {
                    HeaderMatches { pattern, .. } => Some(self.pattern(pattern, path)?),
                    _ => None,
                };
                let item = Predicate::Header(*side, name.clone(), regex);
                if matches!(c, HeaderAbsent { .. }) {
                    Predicate::Not(Box::new(item))
                } else {
                    item
                }
            }
            Status { value } if (100..=599).contains(value) => Predicate::Status(*value),
            Status { .. } => {
                return Err(RuleError(format!(
                    "{path}.value must be an HTTP status from 100 to 599"
                )));
            }
            Mime { value } => {
                if !super::valid_media_type(value) {
                    return Err(RuleError(format!(
                        "{path}.value needs a media type without parameters"
                    )));
                }
                Predicate::Mime(value.to_ascii_lowercase())
            }
            BodyRegex { pattern } => Predicate::Body(self.pattern(pattern, path)?),
            UrlRegex { pattern } => Predicate::Url(self.pattern(pattern, path)?),
            All { conditions } | Any { conditions } => {
                if conditions.is_empty() {
                    return Err(RuleError(format!("{path}.conditions cannot be empty")));
                }
                let mut children = Vec::new();
                for (i, node) in conditions.iter().enumerate() {
                    children.push(self.compile(
                        node,
                        depth + 1,
                        &format!("{path}.conditions[{i}]"),
                    )?);
                }
                Predicate::Group {
                    all: matches!(c, All { .. }),
                    children,
                }
            }
            Not { condition } => Predicate::Not(Box::new(self.compile(
                condition,
                depth + 1,
                &format!("{path}.condition"),
            )?)),
        })
    }
}

fn charge(left: &mut usize, amount: usize) -> Result<(), Incomplete> {
    *left = left.checked_sub(amount).ok_or(Incomplete::Budget)?;
    Ok(())
}

impl Predicate {
    fn matches(&self, x: &Exchange<'_>, left: &mut usize) -> Result<bool, Incomplete> {
        charge(left, 1)?;
        match self {
            Self::Header(side, name, pattern) => {
                let headers = match side {
                    Side::Request => &x.request.headers,
                    Side::Response => x.response_headers(),
                };
                for (key, value) in headers.iter() {
                    charge(left, 1)?;
                    if key.eq_ignore_ascii_case(name) {
                        let Some(re) = pattern else { return Ok(true) };
                        charge(left, value.len())?;
                        if re.is_match(value.as_bytes()) {
                            return Ok(true);
                        }
                    }
                }
                Ok(false)
            }
            Self::Status(n) => Ok(x.response.status == *n),
            Self::Mime(mime) => Ok(x.mime() == Some(mime)),
            Self::Url(re) => {
                let url = x.resource.as_str().as_bytes();
                charge(left, url.len())?;
                Ok(re.is_match(url))
            }
            Self::Body(re) => {
                let bytes = x.body.ok_or(Incomplete::EncodedBody)?;
                // In particular, never turn a truncated negative match into
                // a positive observation through Not or an end anchor.
                if x.is_truncated() {
                    return Err(Incomplete::TruncatedBody);
                }
                charge(left, bytes.len())?;
                Ok(re.is_match(bytes))
            }
            Self::Group { all, children } => {
                for child in children {
                    if child.matches(x, left)? != *all {
                        return Ok(!all);
                    }
                }
                Ok(*all)
            }
            Self::Not(child) => Ok(!child.matches(x, left)?),
        }
    }
}

impl Check for CustomCheck {
    fn id(&self) -> &str {
        &self.rule.id
    }
    fn evaluate(&self, x: &Exchange<'_>) -> Result<Vec<Finding>, Incomplete> {
        let mut left = self.budget;
        if !self.root.matches(x, &mut left)? {
            return Ok(vec![]);
        }
        let t = &self.rule.finding;
        let mut f = x.finding(self.id(), &self.rule.version, &t.title, self.rule.severity);
        f.description.clone_from(&t.description);
        f.remediation.clone_from(&t.remediation);
        f.confidence = t.confidence;
        f.references.clone_from(&t.references);
        f.cwe = t.cwe;
        f.evidence.push(x.status_evidence());
        Ok(vec![f])
    }
}
