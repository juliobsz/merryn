//! Project-local finding triage and offline reports.
//!
//! Use [Finding::new] with a stable resource URL and a non-secret subject (e.g.
//! a header name). [FindingStore::add] assigns IDs and merges observations,
//! retaining analyst decisions. Timestamps are caller-supplied Unix milliseconds.
//! Persist the store as a whole. Store contents can include sensitive material.

mod report;
pub use report::{ReportFormat, ReportOptions, render_report};

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    #[default]
    Info,
    Low,
    Medium,
    High,
    Critical,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    Low,
    #[default]
    Medium,
    High,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    #[default]
    New,
    Confirmed,
    FalsePositive,
    Fixed,
}

/// Header indices are zero-based in the ordered parsed header list. Each
/// header snippet belongs to one field only, even when its value is folded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Part {
    RequestUrl,
    RequestHeader {
        name: String,
        index: usize,
    },
    ResponseHeader {
        name: String,
        index: usize,
    },
    ResponseStatus,
    RequestBody,
    ResponseBody,
    /// Absence of a header has no byte location.
    MissingHeader(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub exchange_id: i64,
    pub part: Part,
    /// Half-open offsets in the named part (value only for headers).
    pub range: Option<Range<usize>>,
    pub snippet: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// Zero until inserted into a store.
    pub id: u64,
    pub title: String,
    pub severity: Severity,
    pub confidence: Confidence,
    pub description: String,
    pub remediation: String,
    pub references: Vec<String>,
    pub cwe: Option<u32>,
    pub host: String,
    pub url: String,
    pub evidence: Vec<Evidence>,
    pub rule_id: String,
    pub rule_version: String,
    pub subject: String,
    pub status: Status,
    pub notes: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Changing a rule version deliberately starts a new triage record.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DedupKey {
    pub rule_id: String,
    pub rule_version: String,
    pub host: String,
    pub url: String,
    pub subject: String,
}

impl Finding {
    pub fn new(
        rule_id: &str,
        version: &str,
        title: &str,
        severity: Severity,
        host: &str,
        url: &str,
        at: i64,
    ) -> Self {
        Self {
            rule_id: rule_id.into(),
            rule_version: version.into(),
            title: title.into(),
            severity,
            host: host.to_ascii_lowercase(),
            url: url.into(),
            created_at: at,
            updated_at: at,
            ..Self::default()
        }
    }

    pub fn dedup_key(&self) -> DedupKey {
        DedupKey {
            rule_id: self.rule_id.clone(),
            rule_version: self.rule_version.clone(),
            host: self.host.to_ascii_lowercase(),
            url: self.url.clone(),
            subject: self.subject.clone(),
        }
    }
}

/// Keep the first distinct examples so a recurring finding cannot retain
/// unbounded copies of traffic.
pub const MAX_EVIDENCE: usize = 64;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(try_from = "Records")]
pub struct FindingStore {
    records: BTreeMap<u64, Finding>,
    #[serde(skip)]
    index: HashMap<DedupKey, u64>,
}

#[derive(Deserialize)]
struct Records {
    records: BTreeMap<u64, Finding>,
}

impl TryFrom<Records> for FindingStore {
    type Error = &'static str;

    fn try_from(data: Records) -> Result<Self, Self::Error> {
        let mut index = HashMap::new();
        for (&id, finding) in &data.records {
            if id == 0 || finding.id != id || finding.evidence.len() > MAX_EVIDENCE {
                return Err("invalid finding ID or evidence count");
            }
            if index.insert(finding.dedup_key(), id).is_some() {
                return Err("duplicate finding key");
            }
        }
        Ok(Self {
            records: data.records,
            index,
        })
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FindingFilter {
    pub min_severity: Option<Severity>,
    pub status: Option<Status>,
    pub host: Option<String>,
    pub rule_id: Option<String>,
    pub exchange_id: Option<i64>,
}

impl FindingFilter {
    fn matches(&self, f: &Finding) -> bool {
        self.min_severity.is_none_or(|s| f.severity >= s)
            && self.status.is_none_or(|s| f.status == s)
            && self
                .host
                .as_ref()
                .is_none_or(|h| f.host.eq_ignore_ascii_case(h))
            && self.rule_id.as_ref().is_none_or(|id| &f.rule_id == id)
            && self
                .exchange_id
                .is_none_or(|id| f.evidence.iter().any(|e| e.exchange_id == id))
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FindingSort {
    #[default]
    Id,
    SeverityDescending,
    UpdatedDescending,
    Host,
    Title,
}

impl FindingStore {
    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn get(&self, id: u64) -> Option<&Finding> {
        self.records.get(&id)
    }

    /// The incoming ID is ignored. Re-observation never reopens a closed
    /// finding or overwrites notes. Preserve the strongest assessment.
    pub fn add(&mut self, mut incoming: Finding) -> u64 {
        let key = incoming.dedup_key();
        let evidence = std::mem::take(&mut incoming.evidence);
        let id = *self.index.entry(key).or_insert_with(|| {
            let last = self.records.last_key_value().map_or(0, |(&id, _)| id);
            last.checked_add(1)
                .unwrap_or_else(|| (1..).find(|id| !self.records.contains_key(id)).unwrap())
        });
        let saved = self
            .records
            .entry(id)
            .and_modify(|saved| {
                saved.created_at = saved.created_at.min(incoming.created_at);
                saved.updated_at = saved.updated_at.max(incoming.updated_at);
                saved.severity = saved.severity.max(incoming.severity);
                saved.confidence = saved.confidence.max(incoming.confidence);
            })
            .or_insert_with(|| {
                incoming.id = id;
                incoming
            });
        for item in evidence {
            if saved.evidence.len() == MAX_EVIDENCE {
                break;
            }
            if !saved.evidence.contains(&item) {
                saved.evidence.push(item);
            }
        }
        id
    }

    pub fn update(&mut self, id: u64, status: Status, notes: String, at: i64) -> Option<&Finding> {
        let saved = self.records.get_mut(&id)?;
        saved.status = status;
        saved.notes = notes;
        saved.updated_at = saved.updated_at.max(at);
        Some(saved)
    }

    pub fn list(&self, filter: &FindingFilter, sort: FindingSort) -> Vec<&Finding> {
        let mut rows: Vec<_> = self
            .records
            .values()
            .filter(|f| filter.matches(f))
            .collect();
        // Stable sorts keep ties in ID order.
        match sort {
            FindingSort::Id => (),
            FindingSort::SeverityDescending => rows.sort_by_key(|f| std::cmp::Reverse(f.severity)),
            FindingSort::UpdatedDescending => rows.sort_by_key(|f| std::cmp::Reverse(f.updated_at)),
            FindingSort::Host => rows.sort_by_key(|f| &f.host),
            FindingSort::Title => rows.sort_by_key(|f| &f.title),
        }
        rows
    }
}

#[cfg(test)]
mod tests;
