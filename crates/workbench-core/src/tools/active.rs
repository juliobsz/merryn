//! Active request checks for authorized testing.
//!
//! The active scanner keeps the transport seam small. It mutates a parsed
//! request at one insertion point, while the desktop task runner owns pacing,
//! cancellation and the configured [`crate::net::RequestSender`].

use crate::net::{HeaderList, ParsedRequest, ParsedResponse};
use serde::{Deserialize, Serialize};

/// A location where a payload can be inserted into a request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InsertionPoint {
    QueryParameter(String),
    Header(String),
    Body,
}

impl Default for InsertionPoint {
    fn default() -> Self {
        Self::QueryParameter("q".into())
    }
}

impl InsertionPoint {
    pub fn label(&self) -> String {
        match self {
            Self::QueryParameter(name) => format!("Query parameter: {name}"),
            Self::Header(name) => format!("Header: {name}"),
            Self::Body => "Request body".into(),
        }
    }
}

/// A built-in active check that can be enabled independently.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckKind {
    StatusChange,
    Reflection,
    ErrorDisclosure,
    LengthDelta,
}

impl CheckKind {
    pub const ALL: [Self; 4] = [
        Self::StatusChange,
        Self::Reflection,
        Self::ErrorDisclosure,
        Self::LengthDelta,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::StatusChange => "status-change",
            Self::Reflection => "reflection",
            Self::ErrorDisclosure => "error-disclosure",
            Self::LengthDelta => "length-delta",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::StatusChange => "Status changed",
            Self::Reflection => "Payload reflected",
            Self::ErrorDisclosure => "Error details disclosed",
            Self::LengthDelta => "Response length changed",
        }
    }
}

/// An observation from one payload attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveFinding {
    pub check: CheckKind,
    pub payload: String,
    pub title: String,
    pub severity: &'static str,
    pub description: String,
    pub baseline_status: u16,
    pub observed_status: u16,
    pub baseline_length: usize,
    pub observed_length: usize,
}

/// The response facts needed by the active checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResponseObservation {
    pub status: u16,
    pub body_length: usize,
}

impl ResponseObservation {
    pub fn from_response(response: &ParsedResponse) -> Self {
        Self {
            status: response.status,
            body_length: response.body.len(),
        }
    }
}

/// Mutate one request without changing its target or unrelated headers.
pub fn mutate_request(
    request: &ParsedRequest,
    point: &InsertionPoint,
    payload: &str,
) -> ParsedRequest {
    let mut result = request.clone();
    match point {
        InsertionPoint::Body => {
            result.body = payload.as_bytes().to_vec();
            result.fix_content_length();
        }
        InsertionPoint::Header(name) => result.headers.set(name, payload),
        InsertionPoint::QueryParameter(name) => {
            result.target = replace_query_parameter(&result.target, name, payload);
        }
    }
    result
}

fn replace_query_parameter(target: &str, name: &str, payload: &str) -> String {
    let Some((before_query, query_and_fragment)) = target.split_once('?') else {
        return format!("{target}?{name}={}", encode_component(payload));
    };
    let (query, fragment) = query_and_fragment
        .split_once('#')
        .map_or((query_and_fragment, ""), |(q, f)| (q, f));
    let mut found = false;
    let mut parts = Vec::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, _) = pair.split_once('=').map_or((pair, ""), |(k, v)| (k, v));
        if key == name {
            parts.push(format!("{}={}", key, encode_component(payload)));
            found = true;
        } else {
            parts.push(pair.into());
        }
    }
    if !found {
        parts.push(format!("{}={}", name, encode_component(payload)));
    }
    let mut output = format!("{}?{}", before_query, parts.join("&"));
    if !fragment.is_empty() {
        output.push('#');
        output.push_str(fragment);
    }
    output
}

fn encode_component(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// Run the deterministic checks for one response.
pub fn evaluate(
    baseline: ResponseObservation,
    response: &ParsedResponse,
    payload: &str,
    checks: &[CheckKind],
) -> Vec<ActiveFinding> {
    let observed = ResponseObservation::from_response(response);
    checks
        .iter()
        .copied()
        .filter_map(|check| {
            let (title, severity, description) = match check {
                CheckKind::StatusChange if baseline.status != observed.status => (
                    check.title(),
                    "medium",
                    format!(
                        "The response status changed from {} to {} for this payload.",
                        baseline.status, observed.status
                    ),
                ),
                CheckKind::Reflection
                    if !payload.is_empty()
                        && response
                            .body
                            .windows(payload.len())
                            .any(|window| window == payload.as_bytes()) =>
                {
                    (
                        check.title(),
                        "low",
                        "The payload appears verbatim in the response body.".into(),
                    )
                }
                CheckKind::ErrorDisclosure if contains_error_marker(&response.body) => (
                    check.title(),
                    "medium",
                    "The response contains a common stack-trace or database error marker.".into(),
                ),
                CheckKind::LengthDelta if baseline.body_length != observed.body_length => (
                    check.title(),
                    "info",
                    format!(
                        "The response body length changed from {} to {} bytes.",
                        baseline.body_length, observed.body_length
                    ),
                ),
                _ => return None,
            };
            Some(ActiveFinding {
                check,
                payload: payload.into(),
                title: title.into(),
                severity,
                description,
                baseline_status: baseline.status,
                observed_status: observed.status,
                baseline_length: baseline.body_length,
                observed_length: observed.body_length,
            })
        })
        .collect()
}

fn contains_error_marker(body: &[u8]) -> bool {
    let body = String::from_utf8_lossy(body).to_ascii_lowercase();
    [
        "sql syntax",
        "stack trace",
        "traceback",
        "exception in",
        "syntaxerror",
        "fatal error",
    ]
    .iter()
    .any(|needle| body.contains(needle))
}

/// Small default payload set suitable for a safe smoke scan.
pub fn default_payloads() -> Vec<String> {
    [
        "merryn-probe",
        "'",
        "\"",
        "<merryn-probe>",
        "../merryn-probe",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// Parse a request and normalize the headers needed by the sender.
pub fn normalize_request(raw: &str) -> Result<ParsedRequest, String> {
    let mut request = ParsedRequest::parse(raw.as_bytes()).map_err(|e| e.to_string())?;
    if request.headers.get("host").is_none() {
        return Err("The request needs a Host header.".into());
    }
    request.headers = HeaderList(request.headers.0);
    request.fix_content_length();
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> ParsedRequest {
        ParsedRequest {
            method: "GET".into(),
            target: "/search?q=old&keep=yes#frag".into(),
            version: "HTTP/1.1".into(),
            headers: HeaderList(vec![("Host".into(), "example.test".into())]),
            body: vec![],
        }
    }

    fn response(status: u16, body: &str) -> ParsedResponse {
        ParsedResponse {
            version: "HTTP/1.1".into(),
            status,
            reason: "OK".into(),
            headers: HeaderList::default(),
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn mutates_query_header_and_body() {
        let q = mutate_request(
            &request(),
            &InsertionPoint::QueryParameter("q".into()),
            "hello world",
        );
        assert_eq!(q.target, "/search?q=hello+world&keep=yes#frag");
        let h = mutate_request(&request(), &InsertionPoint::Header("X-Probe".into()), "yes");
        assert_eq!(h.headers.get("x-probe"), Some("yes"));
        let mut b = request();
        b.method = "POST".into();
        let b = mutate_request(&b, &InsertionPoint::Body, "payload");
        assert_eq!(b.body, b"payload");
        assert_eq!(b.headers.get("content-length"), Some("7"));
    }

    #[test]
    fn evaluates_status_reflection_error_and_length() {
        let baseline = ResponseObservation {
            status: 200,
            body_length: 2,
        };
        let findings = evaluate(
            baseline,
            &response(500, "SQL syntax error: merryn-probe"),
            "merryn-probe",
            &CheckKind::ALL,
        );
        assert_eq!(findings.len(), 4);
        assert!(findings.iter().any(|f| f.check == CheckKind::StatusChange));
        assert!(findings.iter().any(|f| f.check == CheckKind::Reflection));
        assert!(
            findings
                .iter()
                .any(|f| f.check == CheckKind::ErrorDisclosure)
        );
        assert!(findings.iter().any(|f| f.check == CheckKind::LengthDelta));
    }

    #[test]
    fn normalizes_and_requires_host() {
        let request = normalize_request("GET / HTTP/1.1\r\nHost: example.test\r\n\r\n").unwrap();
        assert_eq!(request.headers.get("host"), Some("example.test"));
        assert!(normalize_request("GET / HTTP/1.1\r\n\r\n").is_err());
    }
}
