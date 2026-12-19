//! Lenient HTTP/1.x message parsing and serialization for tools.
//!
//! Parsing accepts `\r\n` or bare `\n` line endings and keeps header order,
//! duplicate headers and the original header name casing. Bodies are kept as
//! bytes. [`ParsedRequest::to_bytes`] re-serializes with `\r\n`; tools that
//! need byte-exact sends keep the original bytes instead.

use std::fmt;

/// Ordered header list preserving duplicates and name casing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderList(pub Vec<(String, String)>);

impl HeaderList {
    /// First value of `name` (case-insensitive).
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// All values of `name` (case-insensitive), in order.
    pub fn get_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.0
            .iter()
            .filter(move |(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Replaces every `name` header with one value, keeping the position of
    /// the first occurrence, or appends it.
    pub fn set(&mut self, name: &str, value: impl Into<String>) {
        let value = value.into();
        match self
            .0
            .iter()
            .position(|(n, _)| n.eq_ignore_ascii_case(name))
        {
            Some(first) => {
                self.0[first].1 = value;
                let mut i = 0;
                self.0.retain(|(n, _)| {
                    let keep = i <= first || !n.eq_ignore_ascii_case(name);
                    i += 1;
                    keep
                });
            }
            None => self.0.push((name.to_string(), value)),
        }
    }

    pub fn append(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.0.push((name.into(), value.into()));
    }

    /// Removes every `name` header; returns how many were removed.
    pub fn remove(&mut self, name: &str) -> usize {
        let before = self.0.len();
        self.0.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        before - self.0.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(n, v)| (n.as_str(), v.as_str()))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseError {
    Empty,
    BadStartLine(String),
    BadHeader(String),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "empty message"),
            Self::BadStartLine(l) => write!(f, "malformed start line: {l:?}"),
            Self::BadHeader(l) => write!(f, "malformed header line: {l:?}"),
        }
    }
}

impl std::error::Error for ParseError {}

/// A parsed HTTP/1.x request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRequest {
    pub method: String,
    /// Request target as written: origin-form `/path?q`, absolute-form
    /// `http://host/path`, authority-form or `*`.
    pub target: String,
    pub version: String,
    pub headers: HeaderList,
    pub body: Vec<u8>,
}

/// A parsed HTTP/1.x response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedResponse {
    pub version: String,
    pub status: u16,
    pub reason: String,
    pub headers: HeaderList,
    pub body: Vec<u8>,
}

/// Splits the head from the body at the first blank line.
fn split_head(raw: &[u8]) -> (&[u8], &[u8]) {
    for i in 0..raw.len() {
        if raw[i..].starts_with(b"\r\n\r\n") {
            return (&raw[..i], &raw[i + 4..]);
        }
        if raw[i..].starts_with(b"\n\n") {
            return (&raw[..i], &raw[i + 2..]);
        }
    }
    (raw, &[])
}

fn head_lines(head: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(head)
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect()
}

fn parse_headers(lines: &[String]) -> Result<HeaderList, ParseError> {
    let mut headers = HeaderList::default();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        // Obsolete line folding: append to the previous value.
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(last) = headers.0.last_mut() {
                last.1.push(' ');
                last.1.push_str(line.trim());
                continue;
            }
            return Err(ParseError::BadHeader(line.clone()));
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| ParseError::BadHeader(line.clone()))?;
        headers.append(name.trim_end(), value.trim());
    }
    Ok(headers)
}

fn write_head(out: &mut Vec<u8>, start: &str, headers: &HeaderList) {
    out.extend_from_slice(start.as_bytes());
    out.extend_from_slice(b"\r\n");
    for (n, v) in headers.iter() {
        out.extend_from_slice(n.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(v.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
}

impl ParsedRequest {
    pub fn parse(raw: &[u8]) -> Result<Self, ParseError> {
        let raw = trim_leading_newlines(raw);
        if raw.is_empty() {
            return Err(ParseError::Empty);
        }
        let (head, body) = split_head(raw);
        let lines = head_lines(head);
        let start = &lines[0];
        let mut parts = start.split(' ').filter(|p| !p.is_empty());
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            return Err(ParseError::BadStartLine(start.clone()));
        };
        let version = parts.next().unwrap_or("HTTP/1.1").to_string();
        Ok(Self {
            method: method.to_string(),
            target: target.to_string(),
            version,
            headers: parse_headers(&lines[1..])?,
            body: body.to_vec(),
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256 + self.body.len());
        write_head(
            &mut out,
            &format!("{} {} {}", self.method, self.target, self.version),
            &self.headers,
        );
        out.extend_from_slice(&self.body);
        out
    }

    /// Sets `Content-Length` to the body length when the request has a body
    /// or already declares a length, and is not chunked.
    pub fn fix_content_length(&mut self) {
        let chunked = self
            .headers
            .get("transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        if chunked {
            return;
        }
        if !self.body.is_empty() || self.headers.get("content-length").is_some() {
            self.headers
                .set("Content-Length", self.body.len().to_string());
        }
    }

    /// Path component of the target (no query), for any target form.
    pub fn path(&self) -> &str {
        let t = self.origin_form();
        t.split(['?', '#']).next().unwrap_or("/")
    }

    /// Raw query string without `?`, if any.
    pub fn query(&self) -> Option<&str> {
        let t = self.origin_form();
        let q = t.split_once('?')?.1;
        Some(q.split('#').next().unwrap_or(q))
    }

    /// `host[:port]` from the `Host` header, else from an absolute target.
    pub fn host(&self) -> Option<&str> {
        if let Some(h) = self.headers.get("host") {
            return Some(h);
        }
        let rest = self.target.split_once("://")?.1;
        Some(rest.split(['/', '?', '#']).next().unwrap_or(rest))
    }

    /// The target reduced to origin form (`/path?query`).
    pub fn origin_form(&self) -> &str {
        if let Some((_, rest)) = self.target.split_once("://") {
            match rest.find(['/', '?']) {
                Some(i) => &rest[i..],
                None => "/",
            }
        } else {
            &self.target
        }
    }

    /// Decoded `name=value` pairs of the query string, in order.
    pub fn query_params(&self) -> Vec<(String, String)> {
        self.query().map(parse_urlencoded).unwrap_or_default()
    }
}

impl ParsedResponse {
    pub fn parse(raw: &[u8]) -> Result<Self, ParseError> {
        let raw = trim_leading_newlines(raw);
        if raw.is_empty() {
            return Err(ParseError::Empty);
        }
        let (head, body) = split_head(raw);
        let lines = head_lines(head);
        let start = &lines[0];
        let mut parts = start.splitn(3, ' ');
        let version = parts.next().unwrap_or_default().to_string();
        let status = parts
            .next()
            .and_then(|s| s.trim().parse::<u16>().ok())
            .ok_or_else(|| ParseError::BadStartLine(start.clone()))?;
        if !version.starts_with("HTTP/") {
            return Err(ParseError::BadStartLine(start.clone()));
        }
        Ok(Self {
            version,
            status,
            reason: parts.next().unwrap_or_default().to_string(),
            headers: parse_headers(&lines[1..])?,
            body: body.to_vec(),
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256 + self.body.len());
        let start = if self.reason.is_empty() {
            format!("{} {}", self.version, self.status)
        } else {
            format!("{} {} {}", self.version, self.status, self.reason)
        };
        write_head(&mut out, &start, &self.headers);
        out.extend_from_slice(&self.body);
        out
    }

    /// Lowercased media type of `Content-Type` without parameters.
    pub fn content_type(&self) -> Option<String> {
        self.headers.get("content-type").map(|v| {
            v.split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        })
    }
}

fn trim_leading_newlines(raw: &[u8]) -> &[u8] {
    let start = raw
        .iter()
        .position(|b| *b != b'\r' && *b != b'\n')
        .unwrap_or(raw.len());
    &raw[start..]
}

/// Percent-decodes `application/x-www-form-urlencoded` pairs (`+` is space).
pub fn parse_urlencoded(input: &str) -> Vec<(String, String)> {
    input
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k, true), percent_decode(v, true))
        })
        .collect()
}

/// Percent-decodes `input`, leaving invalid escapes as written. With
/// `plus_as_space`, `+` decodes to a space.
pub fn percent_decode(input: &str, plus_as_space: bool) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h << 4 | l);
                    i += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' if plus_as_space => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip_keeps_order_duplicates_and_body() {
        let raw = b"POST /a/b?x=1&y=%41+b HTTP/1.1\r\nHost: example.test\r\nX-A: 1\r\nx-a: 2\r\nContent-Length: 3\r\n\r\nabc";
        let req = ParsedRequest::parse(raw).unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path(), "/a/b");
        assert_eq!(req.host(), Some("example.test"));
        assert_eq!(req.headers.get_all("x-a").collect::<Vec<_>>(), ["1", "2"]);
        assert_eq!(
            req.query_params(),
            vec![("x".into(), "1".into()), ("y".into(), "A b".into())]
        );
        assert_eq!(req.body, b"abc");
        assert_eq!(req.to_bytes(), raw.to_vec());
    }

    #[test]
    fn lenient_line_endings_absolute_target_and_length_fix() {
        let mut req =
            ParsedRequest::parse(b"GET http://h.test:8080/p?q HTTP/1.1\nAccept: */*\n\nbody")
                .unwrap();
        assert_eq!(req.host(), Some("h.test:8080"));
        assert_eq!(req.origin_form(), "/p?q");
        assert_eq!(req.query(), Some("q"));
        req.fix_content_length();
        assert_eq!(req.headers.get("content-length"), Some("4"));
    }

    #[test]
    fn response_parse_and_errors() {
        let res = ParsedResponse::parse(
            b"HTTP/1.1 404 Not Found\r\nContent-Type: Text/HTML; charset=utf-8\r\n\r\nnope",
        )
        .unwrap();
        assert_eq!(res.status, 404);
        assert_eq!(res.reason, "Not Found");
        assert_eq!(res.content_type().as_deref(), Some("text/html"));
        assert_eq!(res.body, b"nope");
        assert!(ParsedResponse::parse(b"garbage").is_err());
        assert_eq!(ParsedRequest::parse(b"\r\n"), Err(ParseError::Empty));
    }

    #[test]
    fn percent_decode_keeps_invalid_escapes() {
        assert_eq!(percent_decode("%zz%4", false), "%zz%4");
        assert_eq!(percent_decode("a%20b+c", true), "a b c");
    }
}
