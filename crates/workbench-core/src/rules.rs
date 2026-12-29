//! Match & Replace rules for proxied HTTP messages.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};

use regex::bytes::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::ScopeRules;
use crate::automation::script::{Limits, Script, ScriptKind};
use crate::engine::{HookAction, HookContext, HookFuture, ProxyHooks};
use crate::net::encoding::decode_body;
use crate::net::{HeaderList, ParsedRequest, ParsedResponse};
use crate::tools::query::{LiveView, Query};

pub const RULES_COLLECTION: &str = "rules.match_replace";
pub const RULES_DOCUMENT: &str = "rules";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RulePart {
    #[default]
    RequestFirstLine,
    RequestHeader,
    RequestBody,
    ResponseFirstLine,
    ResponseHeader,
    ResponseBody,
    AnyRequest,
    AnyResponse,
}

impl RulePart {
    /// Whether rules on this part see requests (the others see responses).
    pub fn is_request(self) -> bool {
        matches!(
            self,
            Self::RequestFirstLine | Self::RequestHeader | Self::RequestBody | Self::AnyRequest
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Matcher {
    Literal(String),
    Regex(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleOperation {
    Replace(String),
    /// Appends a header, keeping existing ones of the same name.
    AddHeader {
        name: String,
        value: String,
    },
    /// Replaces every header of this name, or adds it.
    SetHeader {
        name: String,
        value: String,
    },
    /// Removes headers by name; separate several names with commas.
    RemoveHeader {
        name: String,
    },
    Script(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub part: RulePart,
    pub matcher: Matcher,
    pub operation: RuleOperation,
    #[serde(default)]
    pub case_insensitive: bool,
    #[serde(default)]
    pub condition: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleSet {
    pub rules: Vec<Rule>,
}

impl RuleSet {
    pub fn new(rules: Vec<Rule>) -> Self {
        Self { rules }
    }
    pub fn hook(self) -> Result<RuleSetHook, ValidationError> {
        RuleSetHook::new(self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationError {
    pub rule_id: Option<String>,
    pub field: String,
    pub message: String,
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(id) = &self.rule_id {
            write!(f, "rule {id}, {}: {}", self.field, self.message)
        } else {
            write!(f, "{}: {}", self.field, self.message)
        }
    }
}
impl std::error::Error for ValidationError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewResult {
    pub result: Vec<u8>,
    pub applied_rule_ids: Vec<String>,
}

#[derive(Clone, Debug)]
struct CompiledRule {
    rule: Rule,
    regex: Option<Regex>,
    condition: Option<Query>,
}

impl CompiledRule {
    fn compile(rule: &Rule) -> Result<Self, ValidationError> {
        if rule.id.trim().is_empty() {
            return Err(err(rule, "id", "must not be empty"));
        }
        if rule.name.trim().is_empty() {
            return Err(err(rule, "name", "must not be empty"));
        }
        let regex = match &rule.matcher {
            Matcher::Literal(_) => None,
            Matcher::Regex(pattern) => Some(
                RegexBuilder::new(pattern)
                    .case_insensitive(rule.case_insensitive)
                    .build()
                    .map_err(|e| err(rule, "matcher", e.to_string()))?,
            ),
        };
        if let RuleOperation::Script(source) = &rule.operation {
            crate::automation::script::validate(source)
                .map_err(|e| err(rule, "operation", e.to_string()))?;
        }
        if let RuleOperation::AddHeader { name, value } | RuleOperation::SetHeader { name, value } =
            &rule.operation
        {
            if http::HeaderName::from_bytes(name.as_bytes()).is_err() {
                return Err(err(rule, "operation", "enter a valid header name"));
            }
            if http::HeaderValue::from_str(value).is_err() {
                return Err(err(rule, "operation", "enter a valid header value"));
            }
        }
        let condition = rule
            .condition
            .as_deref()
            .filter(|c| !c.trim().is_empty())
            .map(Query::compile)
            .transpose()
            .map_err(|e| err(rule, "condition", e.to_string()))?;
        Ok(Self {
            rule: rule.clone(),
            regex,
            condition,
        })
    }

    fn matches(
        &self,
        ctx: Option<&HookContext>,
        request: Option<&ParsedRequest>,
        response: Option<&ParsedResponse>,
        scope: &ScopeRules,
    ) -> bool {
        self.condition.as_ref().is_none_or(|q| {
            (request.is_some() || !q.reads_request())
                && q.matches_live(LiveView::new(ctx, request, response, scope))
        })
    }
}

fn err(rule: &Rule, field: &str, message: impl Into<String>) -> ValidationError {
    ValidationError {
        rule_id: Some(rule.id.clone()),
        field: field.into(),
        message: message.into(),
    }
}

fn replace_bytes(compiled: &CompiledRule, input: &[u8]) -> (Vec<u8>, Vec<std::ops::Range<usize>>) {
    match (&compiled.rule.matcher, &compiled.regex) {
        (Matcher::Literal(needle), None) => {
            let hay = if compiled.rule.case_insensitive {
                // Byte-wise, so match offsets also hold for binary input.
                input.to_ascii_lowercase()
            } else {
                input.to_vec()
            };
            let needle_bytes = if compiled.rule.case_insensitive {
                needle.to_ascii_lowercase().into_bytes()
            } else {
                needle.as_bytes().to_vec()
            };
            if needle_bytes.is_empty() {
                return (input.to_vec(), Vec::new());
            }
            let mut out = Vec::with_capacity(input.len());
            let mut ranges = Vec::new();
            let mut cursor = 0;
            while let Some(found) = hay[cursor..]
                .windows(needle_bytes.len())
                .position(|w| w == needle_bytes)
            {
                let start = cursor + found;
                out.extend_from_slice(&input[cursor..start]);
                let replacement = match &compiled.rule.operation {
                    RuleOperation::Replace(v) => v.as_bytes(),
                    _ => &[],
                };
                out.extend_from_slice(replacement);
                ranges.push(start..start + needle_bytes.len());
                cursor = start + needle_bytes.len();
            }
            out.extend_from_slice(&input[cursor..]);
            (out, ranges)
        }
        (_, Some(regex)) => {
            let replacement = match &compiled.rule.operation {
                RuleOperation::Replace(v) => v.as_str(),
                _ => "",
            };
            let mut ranges = Vec::new();
            for m in regex.find_iter(input) {
                ranges.push(m.start()..m.end());
            }
            (
                regex
                    .replace_all(input, replacement.as_bytes())
                    .into_owned(),
                ranges,
            )
        }
        _ => (input.to_vec(), Vec::new()),
    }
}

/// Matches a header value first, then the whole `Name: value` line, so rules
/// can also name the header they rewrite. An emptied line removes the header.
fn rewrite_header(compiled: &CompiledRule, name: &str, value: &str) -> Option<(String, String)> {
    let (next, ranges) = replace_bytes(compiled, value.as_bytes());
    if !ranges.is_empty() {
        return Some((name.into(), String::from_utf8_lossy(&next).into_owned()));
    }
    let line = format!("{name}: {value}");
    let (next, ranges) = replace_bytes(compiled, line.as_bytes());
    if ranges.is_empty() {
        return Some((name.into(), value.into()));
    }
    let next = String::from_utf8_lossy(&next);
    if next.trim().is_empty() {
        return None;
    }
    match next.split_once(':') {
        Some((name, value)) => Some((name.trim().into(), value.trim().into())),
        None => Some((name.into(), value.into())),
    }
}

fn rewrite_headers(headers: &mut HeaderList, compiled: &CompiledRule) {
    match &compiled.rule.operation {
        RuleOperation::AddHeader { name, value } => headers.append(name.clone(), value.clone()),
        RuleOperation::SetHeader { name, value } => headers.set(name, value.clone()),
        RuleOperation::RemoveHeader { name } => {
            for name in name.split(',').map(str::trim).filter(|n| !n.is_empty()) {
                headers.remove(name);
            }
        }
        RuleOperation::Replace(_) => {
            headers.0 = std::mem::take(&mut headers.0)
                .into_iter()
                .filter_map(|(name, value)| rewrite_header(compiled, &name, &value))
                .collect();
        }
        RuleOperation::Script(_) => {}
    }
}

fn rewrite_text(compiled: &CompiledRule, text: &str) -> String {
    let (next, _) = replace_bytes(compiled, text.as_bytes());
    String::from_utf8_lossy(&next).into_owned()
}

/// The whole request line is one text, as in the raw message. A result that
/// is no longer a request line is ignored.
fn rewrite_request_line(compiled: &CompiledRule, request: &mut ParsedRequest) {
    let before = format!("{} {} {}", request.method, request.target, request.version);
    let after = rewrite_text(compiled, &before);
    if after == before {
        return;
    }
    let Some((method, rest)) = after.trim().split_once(' ') else {
        return;
    };
    let (target, version) = match rest.trim().rsplit_once(' ') {
        Some((target, version)) if version.starts_with("HTTP/") => (target, version),
        _ => (rest, request.version.as_str()),
    };
    // Spaces inside the target would end it early on the wire.
    let target = target.trim().replace(' ', "%20");
    if method.is_empty() || target.is_empty() {
        return;
    }
    request.version = version.to_string();
    request.method = method.to_string();
    request.target = target;
}

fn rewrite_status_line(compiled: &CompiledRule, response: &mut ParsedResponse) {
    let before = format!(
        "{} {} {}",
        response.version, response.status, response.reason
    );
    let after = rewrite_text(compiled, &before);
    if after == before {
        return;
    }
    let mut parts = after.trim().splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    let status = parts.next().and_then(|s| s.parse::<u16>().ok());
    if let (true, Some(status @ 200..=599)) = (version.starts_with("HTTP/"), status) {
        response.version = version.to_string();
        response.status = status;
        response.reason = parts.next().unwrap_or_default().to_string();
    }
}

fn run_script(
    compiled: &CompiledRule,
    source: &str,
    request: Option<&mut ParsedRequest>,
    response: Option<&mut ParsedResponse>,
) -> Result<(), String> {
    let script = Script {
        name: compiled.rule.name.clone(),
        kind: ScriptKind::Transform,
        source: source.to_string(),
        enabled: true,
    };
    script
        .run(request, response, Limits::default())
        .map(drop)
        .map_err(|e| e.to_string())
}

/// Applies one rule and reports whether it changed the message. Rules see
/// decoded bodies; a compressed body no rule changed keeps its encoding.
fn apply_request(compiled: &CompiledRule, request: &mut ParsedRequest) -> Result<bool, String> {
    let mut next = request.clone();
    let replace = matches!(compiled.rule.operation, RuleOperation::Replace(_));
    let reads_body = matches!(compiled.rule.operation, RuleOperation::Script(_))
        || replace
            && matches!(
                compiled.rule.part,
                RulePart::RequestBody | RulePart::AnyRequest
            );
    let decoded = reads_body && show_decoded(&next.headers, &mut next.body);
    let start = next.clone();
    if let RuleOperation::Script(source) = &compiled.rule.operation {
        run_script(compiled, source, Some(&mut next), None)?;
    } else {
        let part = compiled.rule.part;
        if replace && matches!(part, RulePart::RequestFirstLine | RulePart::AnyRequest) {
            rewrite_request_line(compiled, &mut next);
        }
        if matches!(part, RulePart::RequestHeader | RulePart::AnyRequest) {
            rewrite_headers(&mut next.headers, compiled);
        }
        if replace && matches!(part, RulePart::RequestBody | RulePart::AnyRequest) {
            next.body = replace_bytes(compiled, &next.body).0;
        }
    }
    if next == start {
        return Ok(false);
    }
    if settle_encoding(
        &mut next.headers,
        &request.headers,
        decoded,
        next.body != start.body,
    ) {
        next.fix_content_length();
    } else {
        next.body = request.body.clone();
    }
    *request = next;
    Ok(true)
}

/// Decodes a body for a rule to read. Its headers stay as received, so rules
/// can match and edit them.
fn show_decoded(headers: &HeaderList, body: &mut Vec<u8>) -> bool {
    match decode_body(headers, body) {
        Some(decoded) if decoded.complete => {
            *body = decoded.bytes;
            true
        }
        _ => false,
    }
}

/// Makes the encoding headers of a changed message fit its body. Returns
/// whether the body as the rule left it is sent, rather than the original:
/// when the rule changed it, or changed how it is said to be encoded.
fn settle_encoding(
    headers: &mut HeaderList,
    original: &HeaderList,
    decoded: bool,
    body_changed: bool,
) -> bool {
    let relabelled = !headers
        .get_all("content-encoding")
        .eq(original.get_all("content-encoding"));
    if decoded && body_changed && !relabelled {
        headers.remove("content-encoding");
    }
    body_changed || decoded && relabelled
}

fn apply_response(compiled: &CompiledRule, response: &mut ParsedResponse) -> Result<bool, String> {
    let mut next = response.clone();
    let replace = matches!(compiled.rule.operation, RuleOperation::Replace(_));
    let reads_body = matches!(compiled.rule.operation, RuleOperation::Script(_))
        || replace
            && matches!(
                compiled.rule.part,
                RulePart::ResponseBody | RulePart::AnyResponse
            );
    let decoded = reads_body && show_decoded(&next.headers, &mut next.body);
    let start = next.clone();
    if let RuleOperation::Script(source) = &compiled.rule.operation {
        run_script(compiled, source, None, Some(&mut next))?;
    } else {
        let part = compiled.rule.part;
        if replace && matches!(part, RulePart::ResponseFirstLine | RulePart::AnyResponse) {
            rewrite_status_line(compiled, &mut next);
        }
        if matches!(part, RulePart::ResponseHeader | RulePart::AnyResponse) {
            rewrite_headers(&mut next.headers, compiled);
        }
        if replace && matches!(part, RulePart::ResponseBody | RulePart::AnyResponse) {
            next.body = replace_bytes(compiled, &next.body).0;
        }
    }
    if next == start {
        return Ok(false);
    }
    if settle_encoding(
        &mut next.headers,
        &response.headers,
        decoded,
        next.body != start.body,
    ) {
        // The edited body is sent whole, not chunked.
        next.headers.remove("transfer-encoding");
        next.headers
            .set("Content-Length", next.body.len().to_string());
    } else {
        next.body = response.body.clone();
    }
    *response = next;
    Ok(true)
}

impl RuleSet {
    pub fn validate(&self) -> Result<(), ValidationError> {
        let mut ids = std::collections::HashSet::new();
        for rule in &self.rules {
            if !ids.insert(&rule.id) {
                return Err(err(rule, "id", "must be unique within the rule set"));
            }
            CompiledRule::compile(rule)?;
        }
        Ok(())
    }
    pub fn presets() -> Vec<Rule> {
        vec![
            Rule {
                id: "strip-cache-validators".into(),
                name: "Strip caching validators".into(),
                enabled: false,
                part: RulePart::RequestHeader,
                matcher: Matcher::Regex("^(if-none-match|if-modified-since)$".into()),
                operation: RuleOperation::RemoveHeader {
                    name: "If-None-Match, If-Modified-Since".into(),
                },
                case_insensitive: true,
                condition: None,
            },
            Rule {
                id: "strip-accept-encoding".into(),
                name: "Strip Accept-Encoding".into(),
                enabled: false,
                part: RulePart::RequestHeader,
                matcher: Matcher::Literal("".into()),
                operation: RuleOperation::RemoveHeader {
                    name: "Accept-Encoding".into(),
                },
                case_insensitive: false,
                condition: None,
            },
            Rule {
                id: "custom-user-agent".into(),
                name: "Custom User-Agent".into(),
                enabled: false,
                part: RulePart::RequestHeader,
                matcher: Matcher::Literal("".into()),
                operation: RuleOperation::SetHeader {
                    name: "User-Agent".into(),
                    value: "workbench".into(),
                },
                case_insensitive: false,
                condition: None,
            },
            Rule {
                id: "remove-csp".into(),
                name: "Remove CSP response header".into(),
                enabled: false,
                part: RulePart::ResponseHeader,
                matcher: Matcher::Literal("".into()),
                operation: RuleOperation::RemoveHeader {
                    name: "Content-Security-Policy".into(),
                },
                case_insensitive: false,
                condition: None,
            },
            Rule {
                id: "reveal-hidden-fields".into(),
                name: "Reveal hidden form fields".into(),
                enabled: false,
                part: RulePart::ResponseBody,
                matcher: Matcher::Regex("type=[\\\"']hidden[\\\"']".into()),
                operation: RuleOperation::Replace("type=\"text\"".into()),
                case_insensitive: true,
                condition: None,
            },
        ]
    }
}

/// A live, persistable ordered rule hook.
pub struct RuleSetHook {
    set: Arc<RwLock<RuleSet>>,
    compiled: Arc<RwLock<Vec<CompiledRule>>>,
    scope: RwLock<ScopeRules>,
    activity: Mutex<HashMap<String, RuleActivity>>,
}

/// What a live rule did since it was last changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuleActivity {
    /// Messages the rule changed.
    pub hits: u64,
    /// Failure of its last script run.
    pub error: Option<String>,
}

pub type MatchReplaceHook = RuleSetHook;

impl RuleSetHook {
    pub fn new(set: RuleSet) -> Result<Self, ValidationError> {
        set.validate()?;
        let compiled = set
            .rules
            .iter()
            .filter(|r| r.enabled)
            .map(CompiledRule::compile)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            set: Arc::new(RwLock::new(set)),
            compiled: Arc::new(RwLock::new(compiled)),
            scope: RwLock::default(),
            activity: Mutex::default(),
        })
    }
    /// Rules behind `scope` terms of the conditions.
    pub fn set_scope(&self, scope: ScopeRules) {
        *self.scope.write().unwrap_or_else(|p| p.into_inner()) = scope;
    }
    pub fn activity(&self, rule_id: &str) -> RuleActivity {
        self.activity
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(rule_id)
            .cloned()
            .unwrap_or_default()
    }
    fn note(&self, rule: &Rule, result: Result<bool, String>) {
        if result == Ok(false) {
            return;
        }
        let mut activity = self.activity.lock().unwrap_or_else(|p| p.into_inner());
        let entry = activity.entry(rule.id.clone()).or_default();
        match result {
            Ok(_) => {
                entry.hits += 1;
                entry.error = None;
            }
            Err(error) => entry.error = Some(error),
        }
    }
    pub fn rules(&self) -> RuleSet {
        self.set.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
    pub fn replace(&self, set: RuleSet) -> Result<(), ValidationError> {
        set.validate()?;
        let compiled = set
            .rules
            .iter()
            .filter(|r| r.enabled)
            .map(CompiledRule::compile)
            .collect::<Result<Vec<_>, _>>()?;
        {
            let previous = self.rules();
            let mut activity = self.activity.lock().unwrap_or_else(|p| p.into_inner());
            activity.retain(|id, _| {
                let find = |set: &RuleSet| set.rules.iter().find(|r| r.id == *id).cloned();
                find(&set).is_some_and(|rule| find(&previous) == Some(rule))
            });
        }
        *self.set.write().unwrap_or_else(|p| p.into_inner()) = set;
        *self.compiled.write().unwrap_or_else(|p| p.into_inner()) = compiled;
        Ok(())
    }
    pub fn save(
        &self,
        store: &crate::project::ToolStore,
    ) -> Result<(), crate::project::ToolStoreError> {
        store.put(RULES_COLLECTION, RULES_DOCUMENT, &self.rules())
    }
    pub fn load(
        store: &crate::project::ToolStore,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Self::new(
            store
                .get(RULES_COLLECTION, RULES_DOCUMENT)?
                .unwrap_or_default(),
        )?)
    }
    fn transform_request(&self, ctx: &HookContext, request: &mut ParsedRequest) {
        let scope = self.scope.read().unwrap_or_else(|p| p.into_inner());
        let rules = self.compiled.read().unwrap_or_else(|p| p.into_inner());
        for rule in rules.iter().filter(|r| r.rule.part.is_request()) {
            if rule.matches(Some(ctx), Some(request), None, &scope) {
                self.note(&rule.rule, apply_request(rule, request));
            }
        }
    }
    fn transform_response(
        &self,
        ctx: &HookContext,
        request: &ParsedRequest,
        response: &mut ParsedResponse,
    ) {
        let scope = self.scope.read().unwrap_or_else(|p| p.into_inner());
        let rules = self.compiled.read().unwrap_or_else(|p| p.into_inner());
        for rule in rules.iter().filter(|r| !r.rule.part.is_request()) {
            if rule.matches(Some(ctx), Some(request), Some(response), &scope) {
                self.note(&rule.rule, apply_response(rule, response));
            }
        }
    }
}

impl ProxyHooks for RuleSetHook {
    fn name(&self) -> &str {
        "match-replace"
    }
    fn wants_requests(&self) -> bool {
        self.compiled
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|r| r.rule.part.is_request())
    }
    fn wants_request_body(&self) -> bool {
        self.compiled
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|r| !r.rule.part.is_request())
            .filter_map(|r| r.condition.as_ref())
            .any(Query::reads_request_body)
    }
    fn wants_responses(&self) -> bool {
        self.compiled
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|r| !r.rule.part.is_request())
    }
    fn on_request<'a>(
        &'a self,
        ctx: &'a HookContext,
        request: &'a mut ParsedRequest,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            self.transform_request(ctx, request);
            HookAction::Continue
        })
    }
    fn on_response<'a>(
        &'a self,
        ctx: &'a HookContext,
        request: &'a ParsedRequest,
        response: &'a mut ParsedResponse,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            self.transform_response(ctx, request, response);
            HookAction::Continue
        })
    }
}

impl crate::engine::EngineHandle {
    pub fn register_match_replace(
        &self,
        rules: RuleSet,
    ) -> Result<(crate::engine::HookId, Arc<RuleSetHook>), ValidationError> {
        let hook = Arc::new(RuleSetHook::new(rules)?);
        let id = self.register_hook(hook.clone());
        Ok((id, hook))
    }
}

/// Applies the enabled rules for one raw message's direction without
/// registering a live hook. Conditions see only that message and `scope`, so
/// a condition on request fields never matches a response.
pub fn preview(
    rules: &RuleSet,
    raw: &[u8],
    scope: &ScopeRules,
) -> Result<PreviewResult, ValidationError> {
    rules.validate()?;
    let bad_message = |e: crate::net::ParseError| ValidationError {
        rule_id: None,
        field: "raw".into(),
        message: e.to_string(),
    };
    let mut applied = Vec::new();
    let is_response = raw.starts_with(b"HTTP/");
    let compiled = rules
        .rules
        .iter()
        .filter(|r| r.enabled && r.part.is_request() != is_response)
        .map(CompiledRule::compile)
        .collect::<Result<Vec<_>, _>>()?;
    let script_error = |rule: &CompiledRule, message| err(&rule.rule, "operation", message);
    let result = if is_response {
        let mut message = ParsedResponse::parse(raw).map_err(bad_message)?;
        for rule in &compiled {
            if rule.matches(None, None, Some(&message), scope)
                && apply_response(rule, &mut message).map_err(|e| script_error(rule, e))?
            {
                applied.push(rule.rule.id.clone());
            }
        }
        message.to_bytes()
    } else {
        let mut message = ParsedRequest::parse(raw).map_err(bad_message)?;
        for rule in &compiled {
            if rule.matches(None, Some(&message), None, scope)
                && apply_request(rule, &mut message).map_err(|e| script_error(rule, e))?
            {
                applied.push(rule.rule.id.clone());
            }
        }
        message.to_bytes()
    };
    Ok(PreviewResult {
        result,
        applied_rule_ids: applied,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_literal_and_regex() {
        let rules = RuleSet {
            rules: vec![Rule {
                id: "a".into(),
                name: "add".into(),
                enabled: true,
                part: RulePart::RequestHeader,
                matcher: Matcher::Literal("old".into()),
                operation: RuleOperation::Replace("new".into()),
                case_insensitive: false,
                condition: None,
            }],
        };
        let out = preview(
            &rules,
            b"GET / HTTP/1.1\r\nX-Test: old\r\n\r\n",
            &ScopeRules::default(),
        )
        .unwrap();
        assert_eq!(out.applied_rule_ids, ["a"]);
        assert!(out.result.windows(3).any(|w| w == b"new"));
    }

    fn rule(part: RulePart, matcher: Matcher, operation: RuleOperation) -> Rule {
        Rule {
            id: "r".into(),
            name: "r".into(),
            enabled: true,
            part,
            matcher,
            operation,
            case_insensitive: false,
            condition: None,
        }
    }
    fn literal(part: RulePart, from: &str, to: &str) -> Rule {
        rule(
            part,
            Matcher::Literal(from.into()),
            RuleOperation::Replace(to.into()),
        )
    }
    fn run(rule: Rule, raw: &[u8]) -> (String, bool) {
        let out = preview(&RuleSet::new(vec![rule]), raw, &ScopeRules::default()).unwrap();
        (
            String::from_utf8_lossy(&out.result).into_owned(),
            !out.applied_rule_ids.is_empty(),
        )
    }

    #[test]
    fn first_lines_and_headers_match_as_whole_lines() {
        let get = b"GET /a HTTP/1.1\r\nHost: h\r\nX-A: 1\r\n\r\n";
        let (out, _) = run(
            literal(RulePart::RequestFirstLine, "GET /a", "PUT /b c"),
            get,
        );
        assert!(out.starts_with("PUT /b%20c HTTP/1.1\r\n"), "{out}");
        let (out, _) = run(literal(RulePart::RequestHeader, "X-A: 1", "X-B: 2"), get);
        assert!(out.contains("X-B: 2") && !out.contains("X-A"), "{out}");
        let (out, _) = run(literal(RulePart::RequestHeader, "X-A: 1", ""), get);
        assert!(!out.contains("X-A"), "{out}");
        let (out, _) = run(
            literal(RulePart::ResponseFirstLine, "404 Not Found", "200 OK"),
            b"HTTP/1.1 404 Not Found\r\n\r\n",
        );
        assert!(out.starts_with("HTTP/1.1 200 OK\r\n"), "{out}");
    }

    #[test]
    fn unmatched_rules_and_conditions_leave_the_message_alone() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nTransfer-Encoding: chunked\r\n\r\nabc";
        let (out, applied) = run(literal(RulePart::AnyResponse, "zzz", "y"), raw);
        assert_eq!((out.as_bytes(), applied), (&raw[..], false));
        let mut conditional = literal(RulePart::ResponseBody, "abc", "y");
        conditional.condition = Some("resp.status gte 400 or resp.mime eq \"text/css\"".into());
        assert!(!run(conditional.clone(), raw).1);
        conditional.condition = Some("not resp.status gte 400".into());
        assert!(
            run(conditional, raw)
                .0
                .ends_with("Content-Length: 1\r\n\r\ny")
        );
        // Request rules never touch responses.
        assert!(!run(literal(RulePart::RequestBody, "abc", "y"), raw).1);
    }

    #[test]
    fn case_insensitive_literals_work_on_binary_bodies() {
        let mut r = literal(RulePart::RequestBody, "old", "new");
        r.case_insensitive = true;
        let out = preview(
            &RuleSet::new(vec![r]),
            b"POST / HTTP/1.1\r\n\r\n\xff\xfe OLD \xff",
            &ScopeRules::default(),
        )
        .unwrap();
        assert!(out.result.ends_with(b"\xff\xfe new \xff"));
    }

    #[test]
    fn body_rules_see_through_content_encoding() {
        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        gz.write_all(b"an old page").unwrap();
        let mut raw = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\n".to_vec();
        raw.extend(gz.finish().unwrap());
        let (out, _) = run(literal(RulePart::ResponseBody, "old", "new"), &raw);
        assert!(out.ends_with("\r\n\r\nan new page"), "{out}");
        assert!(!out.contains("Content-Encoding"), "{out}");
        let untouched = preview(
            &RuleSet::new(vec![literal(RulePart::AnyResponse, "200 OK", "201 Made")]),
            &raw,
            &ScopeRules::default(),
        )
        .unwrap();
        assert!(untouched.result.ends_with(&raw[raw.len() - 20..]));
        assert!(String::from_utf8_lossy(&untouched.result).contains("Content-Encoding: gzip"));
    }

    #[test]
    fn presets_do_what_they_say() {
        let raw =
            b"GET / HTTP/1.1\r\nUser-Agent: a\r\nIf-None-Match: x\r\nIf-Modified-Since: y\r\n\r\n";
        let mut rules = RuleSet::new(RuleSet::presets());
        for rule in &mut rules.rules {
            rule.enabled = true;
        }
        let out = preview(&rules, raw, &ScopeRules::default()).unwrap();
        assert_eq!(
            String::from_utf8(out.result).unwrap(),
            "GET / HTTP/1.1\r\nUser-Agent: workbench\r\n\r\n"
        );
    }

    #[test]
    fn script_failures_are_reported() {
        let bad = rule(
            RulePart::AnyRequest,
            Matcher::Literal(String::new()),
            RuleOperation::Script("request.nope();".into()),
        );
        let raw = b"GET / HTTP/1.1\r\n\r\n";
        assert!(preview(&RuleSet::new(vec![bad]), raw, &ScopeRules::default()).is_err());
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        gz.write_all(data).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn conditions_see_through_content_encoding() {
        let mut raw = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\n".to_vec();
        raw.extend(gzip(b"a needle here"));
        let mut r = literal(RulePart::ResponseFirstLine, "200 OK", "201 Made");
        r.condition = Some("resp.body cont needle".into());
        assert!(run(r, &raw).1);
    }

    #[test]
    fn header_edits_on_whole_messages_reach_the_encoding_headers() {
        let mut raw = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\n".to_vec();
        raw.extend(gzip(b"page"));
        let remove = rule(
            RulePart::AnyResponse,
            Matcher::Literal(String::new()),
            RuleOperation::RemoveHeader {
                name: "Content-Encoding".into(),
            },
        );
        let (out, applied) = run(remove, &raw);
        assert!(applied && !out.contains("Content-Encoding"), "{out}");
    }

    #[test]
    fn unchanged_bodies_keep_every_content_encoding() {
        let mut raw =
            b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Encoding: gzip\r\n\r\n".to_vec();
        raw.extend(gzip(&gzip(b"page")));
        let (out, _) = run(literal(RulePart::AnyResponse, "200 OK", "201 Made"), &raw);
        assert_eq!(out.matches("Content-Encoding: gzip").count(), 2, "{out}");
    }

    #[test]
    fn explicit_encoding_edits_survive_with_a_matching_body() {
        let mut raw = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\n".to_vec();
        raw.extend(gzip(b"page"));
        let script = rule(
            RulePart::AnyResponse,
            Matcher::Literal(String::new()),
            RuleOperation::Script(
                "response.set_header(\"Content-Encoding\", \"identity\");".into(),
            ),
        );
        for r in [literal(RulePart::AnyResponse, "gzip", "identity"), script] {
            let (out, applied) = run(r, &raw);
            assert!(
                applied && out.contains("Content-Encoding: identity"),
                "{out}"
            );
            assert!(
                out.contains("Content-Length: 4") && out.ends_with("\r\n\r\npage"),
                "{out}"
            );
        }
    }

    #[test]
    fn previews_use_the_scope_and_never_invent_a_request() {
        let scope = ScopeRules::new(vec![crate::ScopeRule {
            id: crate::ScopeRuleId(1),
            kind: crate::ScopeKind::In,
            pattern: crate::ScopePattern::parse("a.test").unwrap(),
            created_at_ms: 0,
        }]);
        let mut r = literal(RulePart::RequestFirstLine, "GET", "PUT");
        r.condition = Some("scope eq in".into());
        let raw = b"GET / HTTP/1.1\r\nHost: a.test\r\n\r\n";
        let set = RuleSet::new(vec![r]);
        assert_eq!(preview(&set, raw, &scope).unwrap().applied_rule_ids, ["r"]);
        assert!(!run(set.rules[0].clone(), raw).1);
        let mut r = literal(RulePart::ResponseFirstLine, "200 OK", "201 Made");
        for condition in ["req.len eq 0", "not req.method eq GET"] {
            r.condition = Some(condition.into());
            assert!(!run(r.clone(), b"HTTP/1.1 200 OK\r\n\r\n").1, "{condition}");
        }
    }

    #[test]
    fn response_conditions_ask_for_the_request_body() {
        let mut r = literal(RulePart::ResponseBody, "a", "b");
        let hook = |r: &Rule| RuleSetHook::new(RuleSet::new(vec![r.clone()])).unwrap();
        assert!(!hook(&r).wants_request_body());
        r.condition = Some("resp.status eq 200 and not req.body cont x".into());
        assert!(hook(&r).wants_request_body() && !hook(&r).wants_requests());
    }
}
