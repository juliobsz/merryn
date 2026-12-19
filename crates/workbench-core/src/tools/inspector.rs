//! Structured views over HTTP messages. Field ranges are absolute byte ranges
//! in the supplied raw message or, for parsed inputs, in its canonical
//! to_bytes() output. Reinspect after each edit. Raw edits splice one value
//! and adjust framing without reserializing the rest of the message.
//!
//! Only identity bodies are inspected. Invalid structured bodies yield no
//! body fields. Response fields are read-only.

mod body;
mod decode;
pub use decode::Encoding;

use crate::net::{HeaderList, ParsedRequest, ParsedResponse, message::percent_decode};
use serde::{Deserialize, Serialize};
use std::ops::Range;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum FieldKind {
    Path,
    Query,
    Header,
    Cookie,
    Form,
    Json,
    Multipart,
    SetCookie,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Field {
    pub kind: FieldKind,
    /// JSON uses RFC 6901 pointers. Path segments use zero-based indices.
    pub name: String,
    pub range: Range<usize>,
    pub value: String,
    pub chain: Vec<Encoding>,
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) removal: Option<Range<usize>>,
    missing_equals: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum EditError {
    InvalidMessage,
    StaleField,
    ReadOnly,
    InvalidValue,
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidMessage => "invalid HTTP message",
            Self::StaleField => "field does not match this request",
            Self::ReadOnly => "field is read-only",
            Self::InvalidValue => "invalid replacement for this field",
        })
    }
}
impl std::error::Error for EditError {}

struct View<'a> {
    raw: &'a [u8],
    fields: Vec<Field>,
    response: bool,
    for_removal: bool,
}

impl View<'_> {
    fn push(
        &mut self,
        kind: FieldKind,
        name: impl Into<String>,
        range: Range<usize>,
        removal: Option<Range<usize>>,
    ) {
        let raw = &self.raw[range.clone()];
        let (value, chain) = if self.for_removal {
            (String::new(), Vec::new())
        } else {
            decode::decode(kind, String::from_utf8_lossy(raw).into_owned())
        };
        let read_only = self.response || (kind == FieldKind::Header && raw.contains(&b'\n'));
        self.fields.push(Field {
            kind,
            name: name.into(),
            range,
            value,
            chain,
            read_only,
            removal,
            missing_equals: false,
        });
    }

    fn pairs(&mut self, kind: FieldKind, range: Range<usize>, header: Option<Range<usize>>) {
        let cookie = matches!(kind, FieldKind::Cookie | FieldKind::SetCookie);
        let sep = if cookie { b';' } else { b'&' };
        let mut start = range.start;
        for pair in self.raw[range.clone()].split(|b| *b == sep) {
            let end = start + pair.len();
            let eq = pair.iter().position(|b| *b == b'=');
            if !pair.is_empty() && (!cookie || eq.is_some()) {
                let raw_name = String::from_utf8_lossy(&pair[..eq.unwrap_or(pair.len())]);
                let name = if cookie {
                    raw_name.trim().to_owned()
                } else {
                    percent_decode(&raw_name, true)
                };
                let mut span = eq.map_or(end, |pos| start + pos + 1)..end;
                if cookie {
                    span = trim(self.raw, span);
                }
                let removal = if end < range.end {
                    let mut after = end + 1;
                    if cookie {
                        while after < range.end && matches!(self.raw[after], b' ' | b'\t') {
                            after += 1;
                        }
                    }
                    start..after
                } else if start > range.start {
                    start - 1..end
                } else if let Some(line) = header.clone() {
                    line
                } else if kind == FieldKind::Query {
                    range.start - 1..end
                } else {
                    range.clone()
                };
                self.push(kind, name, span, Some(removal));
                self.fields.last_mut().unwrap().missing_equals = eq.is_none();
            }
            if kind == FieldKind::SetCookie {
                break;
            }
            start = end + 1;
        }
    }

    fn target(&mut self, req: &ParsedRequest, offset: usize) {
        let target = &req.target;
        let start = if target.starts_with('/') {
            0
        } else if let Some((_, rest)) = target.split_once("://") {
            target.len() - rest.len() + rest.find(['/', '?', '#']).unwrap_or(rest.len())
        } else {
            return;
        };
        let origin = target[start..].split('#').next().unwrap();
        let path = origin.split('?').next().unwrap();
        let mut pos = offset + start;
        let mut index = 0;
        for segment in path.split('/') {
            if !segment.is_empty() {
                self.push(
                    FieldKind::Path,
                    index.to_string(),
                    pos..pos + segment.len(),
                    None,
                );
                index += 1;
            }
            pos += segment.len() + 1;
        }
        if path.len() < origin.len() {
            self.pairs(
                FieldKind::Query,
                offset + start + path.len() + 1..offset + start + origin.len(),
                None,
            );
        }
    }

    fn headers(&mut self, layout: &Layout) {
        for line in &layout.headers {
            let name = &line.name;
            self.push(
                FieldKind::Header,
                name,
                line.value.clone(),
                Some(line.whole.clone()),
            );
            if self.response && name.eq_ignore_ascii_case("set-cookie") {
                self.pairs(FieldKind::SetCookie, line.value.clone(), None);
            } else if !self.response
                && name.eq_ignore_ascii_case("cookie")
                && !self.raw[line.value.clone()].contains(&b'\n')
            {
                let header_index = self.fields.len() - 1;
                self.pairs(
                    FieldKind::Cookie,
                    line.value.clone(),
                    Some(line.whole.clone()),
                );
                if self.fields.len() > header_index + 1 {
                    // The single remaining cookie will remove the whole line.
                    self.fields[header_index].removal = None;
                }
            }
        }
    }
}

fn trim(raw: &[u8], mut range: Range<usize>) -> Range<usize> {
    while !range.is_empty() && matches!(raw[range.start], b' ' | b'\t') {
        range.start += 1;
    }
    while !range.is_empty() && matches!(raw[range.end - 1], b' ' | b'\t') {
        range.end -= 1;
    }
    range
}

struct Line {
    name: String,
    whole: Range<usize>,
    value: Range<usize>,
}
struct Layout {
    start: Range<usize>,
    headers: Vec<Line>,
    body: usize,
}

impl Layout {
    fn parse(raw: &[u8]) -> Result<Self, EditError> {
        let mut pos = raw
            .iter()
            .position(|b| !matches!(b, b'\r' | b'\n'))
            .ok_or(EditError::InvalidMessage)?;
        let mut start = None;
        let mut headers: Vec<Line> = vec![];
        while pos < raw.len() {
            let begin = pos;
            let end = raw[pos..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(raw.len(), |i| pos + i);
            pos = (end + 1).min(raw.len());
            let end = if end > begin && raw[end - 1] == b'\r' {
                end - 1
            } else {
                end
            };
            if begin == end {
                break;
            }
            if start.is_none() {
                start = Some(begin..end);
                continue;
            }
            if matches!(raw[begin], b' ' | b'\t') {
                let line = headers.last_mut().ok_or(EditError::InvalidMessage)?;
                line.whole.end = pos;
                line.value.end = end;
                continue;
            }
            let colon = begin
                + raw[begin..end]
                    .iter()
                    .position(|b| *b == b':')
                    .ok_or(EditError::InvalidMessage)?;
            let name = String::from_utf8_lossy(&raw[begin..colon])
                .trim_end()
                .to_owned();
            headers.push(Line {
                name,
                whole: begin..pos,
                value: trim(raw, colon + 1..end),
            });
        }
        Ok(Self {
            start: start.ok_or(EditError::InvalidMessage)?,
            headers,
            body: pos,
        })
    }
}

pub fn inspect_request(request: &ParsedRequest) -> Vec<Field> {
    inspect_raw(&request.to_bytes()).unwrap_or_default()
}

pub fn inspect_raw(raw: &[u8]) -> Result<Vec<Field>, EditError> {
    scan(raw, false)
}

/// The minimizer needs removal spans for whole JSON members as well as
/// individual leaves. Skip display decoding on this path.
pub(super) fn removable_fields(raw: &[u8]) -> Result<Vec<Field>, EditError> {
    scan(raw, true)
}

fn scan(raw: &[u8], for_removal: bool) -> Result<Vec<Field>, EditError> {
    let request = ParsedRequest::parse(raw).map_err(|_| EditError::InvalidMessage)?;
    let layout = Layout::parse(raw)?;
    let mut view = View {
        raw,
        fields: vec![],
        response: false,
        for_removal,
    };
    let start =
        std::str::from_utf8(&raw[layout.start.clone()]).map_err(|_| EditError::InvalidMessage)?;
    let rest = start
        .trim_start_matches(' ')
        .strip_prefix(&request.method)
        .ok_or(EditError::InvalidMessage)?
        .trim_start_matches(' ');
    if !rest.starts_with(&request.target) {
        return Err(EditError::InvalidMessage);
    }
    view.target(&request, layout.start.end - rest.len());
    view.headers(&layout);
    view.body(&request.headers, layout.body);
    Ok(view.fields)
}

pub fn inspect_response(response: &ParsedResponse) -> Vec<Field> {
    let raw = response.to_bytes();
    let Ok(layout) = Layout::parse(&raw) else {
        return vec![];
    };
    let mut view = View {
        raw: &raw,
        fields: vec![],
        response: true,
        for_removal: false,
    };
    view.headers(&layout);
    view.body(&response.headers, layout.body);
    view.fields
}

pub fn apply_edit(
    request: &ParsedRequest,
    field: &Field,
    value: &str,
) -> Result<ParsedRequest, EditError> {
    ParsedRequest::parse(&apply_raw_edit(&request.to_bytes(), field, value)?)
        .map_err(|_| EditError::InvalidMessage)
}

pub fn apply_raw_edit(raw: &[u8], field: &Field, value: &str) -> Result<Vec<u8>, EditError> {
    if field.read_only {
        return Err(EditError::ReadOnly);
    }
    if !inspect_raw(raw)?.contains(field) {
        return Err(EditError::StaleField);
    }
    if field.value == value {
        return Ok(raw.to_vec());
    }
    let mut encoded = decode::encode(&field.chain, value)?;
    if matches!(field.kind, FieldKind::Header | FieldKind::Cookie)
        && (http::HeaderValue::from_bytes(encoded.as_bytes()).is_err()
            || field.kind == FieldKind::Cookie && encoded.contains(';'))
    {
        return Err(EditError::InvalidValue);
    }
    if field.missing_equals {
        encoded.insert(0, '=');
    }
    let out = splice(raw, field.range.clone(), encoded.as_bytes())?;
    if field.kind == FieldKind::Multipart {
        // Content-Length repair can shift every absolute body offset.
        let relative = field.range.start - Layout::parse(raw)?.body;
        let start = Layout::parse(&out)?.body + relative;
        if !inspect_raw(&out)?.iter().any(|f| {
            f.kind == field.kind && f.range.start == start && f.range.len() == encoded.len()
        }) {
            return Err(EditError::InvalidValue);
        }
    }
    Ok(out)
}

pub(super) fn splice(
    raw: &[u8],
    range: Range<usize>,
    replacement: &[u8],
) -> Result<Vec<u8>, EditError> {
    let mut out = raw.to_vec();
    out.splice(range, replacement.iter().copied());
    let layout = Layout::parse(&out)?;
    if layout
        .headers
        .iter()
        .any(|h| h.name.eq_ignore_ascii_case("transfer-encoding"))
    {
        return Ok(out);
    }
    let len = out.len() - layout.body;
    let mut found = false;
    for h in layout
        .headers
        .iter()
        .rev()
        .filter(|h| h.name.eq_ignore_ascii_case("content-length"))
    {
        found = true;
        if std::str::from_utf8(&out[h.value.clone()])
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            != Some(len)
        {
            out.splice(h.value.clone(), len.to_string().bytes());
        }
    }
    if !found && len > 0 {
        let newline = if out[..layout.body].ends_with(b"\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        let pos = layout.body - newline.len();
        out.splice(pos..pos, format!("Content-Length: {len}{newline}").bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
