//! Offline HTTP configuration and privacy review. No sender, runtime or clock
//! is needed. Construct an [Exchange] for each parsed message pair, then run
//! [PassiveScanner::scan] or [PassiveScanner::scan_batch] on a worker thread.
//! A [ScanControl] clone cancels between checks, and the callback receives
//! cumulative progress. Persist findings and disabled rule IDs separately.
//!
//! Only the bounded response prefix is examined. Supply decoded entity bytes
//! and remove Content-Encoding after decoding. Offsets refer to those bytes.
//! URL evidence uses the supplied absolute URL. The stored resource omits its
//! query, fragment and user information.

mod checks;
pub mod dependencies;
pub mod javascript;
pub mod rules;
pub use rules::{Condition, CustomCheck, FindingTemplate, Rule, RuleError, Side};

use super::findings::{Evidence, Finding, FindingStore, Part, Severity};
use crate::net::{HeaderList, ParsedRequest, ParsedResponse};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use url::Url;

/// Maximum bytes examined per response or JavaScript document.
pub const MAX_BODY: usize = 256 * 1024;
const MAX_HEADERS: usize = 256;
const MAX_HEAD_BYTES: usize = 64 * 1024;
const MAX_URL: usize = 8192;
const MAX_CHECKS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputError {
    UnsupportedUrl,
    UrlTooLong,
    HeadersTooLarge,
}

impl std::fmt::Display for InputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::UnsupportedUrl => "expected an absolute HTTP or HTTPS URL with a host",
            Self::UrlTooLong => "URL exceeds 8192 bytes",
            Self::HeadersTooLarge => "header list exceeds 256 fields or 64 KiB",
        })
    }
}
impl std::error::Error for InputError {}

/// Validated input shared by checks. Request bodies are never inspected.
pub struct Exchange<'a> {
    pub id: i64,
    pub at: i64,
    request: &'a ParsedRequest,
    response: &'a ParsedResponse,
    url: &'a Url,
    resource: Url,
    mime: Option<String>,
    body: Option<&'a [u8]>,
    truncated: bool,
}

impl<'a> Exchange<'a> {
    pub fn new(
        id: i64,
        at: i64,
        url: &'a Url,
        request: &'a ParsedRequest,
        response: &'a ParsedResponse,
    ) -> Result<Self, InputError> {
        if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
            return Err(InputError::UnsupportedUrl);
        }
        if url.as_str().len() > MAX_URL || request.target.len() > MAX_URL {
            return Err(InputError::UrlTooLong);
        }
        for headers in [&request.headers, &response.headers] {
            if headers.len() > MAX_HEADERS
                || headers
                    .iter()
                    .map(|(k, v)| k.len() + v.len())
                    .sum::<usize>()
                    > MAX_HEAD_BYTES
            {
                return Err(InputError::HeadersTooLarge);
            }
        }
        let mut resource = url.clone();
        let _ = resource.set_password(None);
        let _ = resource.set_username("");
        resource.set_query(None);
        resource.set_fragment(None);
        let identity = response
            .headers
            .get_all("content-encoding")
            .all(|v| v.trim().eq_ignore_ascii_case("identity"));
        let body = identity.then(|| &response.body[..response.body.len().min(MAX_BODY)]);
        Ok(Self {
            id,
            at,
            request,
            response,
            url,
            resource,
            mime: response.content_type(),
            truncated: response.body.len() > MAX_BODY,
            body,
        })
    }

    /// Call when capture stopped before the entity was complete, even if
    /// the saved body fits within the scanner limit.
    pub fn with_partial_body(mut self) -> Self {
        self.truncated = true;
        self
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    pub fn request(&self) -> &ParsedRequest {
        self.request
    }
    pub fn response(&self) -> &ParsedResponse {
        self.response
    }
    pub fn resource(&self) -> &Url {
        &self.resource
    }
    pub fn body(&self) -> Option<&[u8]> {
        self.body
    }
    pub fn mime(&self) -> Option<&str> {
        self.mime.as_deref()
    }

    pub fn finding(&self, rule: &str, version: &str, title: &str, severity: Severity) -> Finding {
        Finding::new(
            rule,
            version,
            title,
            severity,
            self.resource.host_str().unwrap_or_default(),
            self.resource.as_str(),
            self.at,
        )
    }

    fn evidence(&self, part: Part, snippet: &str) -> Evidence {
        Evidence {
            exchange_id: self.id,
            part,
            range: None,
            snippet: snippet.into(),
        }
    }

    fn status_evidence(&self) -> Evidence {
        self.evidence(Part::ResponseStatus, &self.response.status.to_string())
    }

    fn response_headers(&self) -> &HeaderList {
        &self.response.headers
    }
}

fn valid_media_type(value: &str) -> bool {
    value.split_once('/').is_some_and(|(t, s)| {
        [t, s].iter().all(|v| {
            !v.is_empty()
                && v.len() <= 127
                && v.as_bytes()[0].is_ascii_alphanumeric()
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
        })
    })
}

/// A rule may decline to decide when its evaluation would be incomplete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Incomplete {
    Budget,
    EncodedBody,
    TruncatedBody,
}

/// Native extensions are trusted Rust code and must bound their own work.
/// Use [CustomCheck] for untrusted declarative policy documents.
pub trait Check: Send + Sync {
    fn id(&self) -> &str;
    fn evaluate(&self, exchange: &Exchange<'_>) -> Result<Vec<Finding>, Incomplete>;
}

#[derive(Clone, Default)]
pub struct ScanControl(Arc<AtomicBool>);

impl ScanControl {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub total: usize,
    pub completed: usize,
    pub checks_run: usize,
    pub observations: usize,
    pub inserted: usize,
    pub incomplete_checks: usize,
    pub truncated_bodies: usize,
    pub encoded_bodies: usize,
    pub cancelled: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannerSettings {
    pub disabled: BTreeSet<String>,
}

pub struct PassiveScanner {
    checks: BTreeMap<String, Box<dyn Check>>,
    pub settings: ScannerSettings,
}

impl Default for PassiveScanner {
    fn default() -> Self {
        let mut scanner = Self::empty();
        for check in checks::BUILTINS {
            scanner.register(*check).expect("unique built-in check IDs");
        }
        scanner
    }
}

impl PassiveScanner {
    pub fn empty() -> Self {
        Self {
            checks: BTreeMap::new(),
            settings: ScannerSettings::default(),
        }
    }

    pub fn register(&mut self, check: impl Check + 'static) -> Result<(), String> {
        let id = check.id();
        if self.checks.len() >= MAX_CHECKS {
            return Err("registry limit of 128 checks reached".into());
        }
        if id.trim().is_empty() || self.checks.contains_key(id) {
            return Err(format!("empty or duplicate check ID {id:?}"));
        }
        self.checks.insert(id.to_owned(), Box::new(check));
        Ok(())
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.checks.keys().map(String::as_str)
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> bool {
        if !self.checks.contains_key(id) {
            return false;
        }
        if enabled {
            self.settings.disabled.remove(id);
        } else {
            self.settings.disabled.insert(id.to_owned());
        }
        true
    }

    pub fn scan(&self, exchange: &Exchange<'_>, store: &mut FindingStore) -> Progress {
        self.scan_batch(
            std::slice::from_ref(exchange),
            store,
            &ScanControl::default(),
            |_| {},
        )
    }

    /// Observations already committed when cancelled remain in the store.
    /// Callbacks run synchronously after each exchange and on cancellation.
    pub fn scan_batch(
        &self,
        exchanges: &[Exchange<'_>],
        store: &mut FindingStore,
        control: &ScanControl,
        mut progress: impl FnMut(Progress),
    ) -> Progress {
        let mut p = Progress {
            total: exchanges.len(),
            ..Progress::default()
        };
        for x in exchanges {
            if control.cancelled() {
                p.cancelled = true;
                break;
            }
            p.truncated_bodies += usize::from(x.is_truncated());
            p.encoded_bodies += usize::from(x.body.is_none());
            for (id, check) in &self.checks {
                if control.cancelled() {
                    p.cancelled = true;
                    break;
                }
                if self.settings.disabled.contains(id) {
                    continue;
                }
                p.checks_run += 1;
                match check.evaluate(x) {
                    Ok(rows) => {
                        for row in rows {
                            let before = store.len();
                            store.add(row);
                            p.inserted += store.len() - before;
                            p.observations += 1;
                        }
                    }
                    Err(_) => p.incomplete_checks += 1,
                }
            }
            if p.cancelled {
                break;
            }
            p.completed += 1;
            progress(p);
        }
        if p.cancelled {
            progress(p);
        }
        p
    }
}

#[cfg(test)]
mod tests;
