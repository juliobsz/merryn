use super::{Expr, Field, Op, Predicate, Value};
use crate::{
    Annotation, ExchangeDetail, ExchangeSummary, MessageRevision, ProjectError, ProjectReader,
    ScopeLabel, ScopeRules,
    browse::BODY_WINDOW_LEN,
    net::{HeaderList, encoding::decode_body},
    project::HeaderField,
};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    fmt,
    sync::atomic::{AtomicBool, Ordering as MemoryOrder},
};

pub const DEFAULT_BODY_LIMIT: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Request,
    Response,
}

impl Side {
    pub(super) fn revision(self, detail: &ExchangeDetail) -> Option<&MessageRevision> {
        match self {
            Self::Request => Some(&detail.request),
            Self::Response => detail.response.as_ref(),
        }
    }
}

#[derive(Debug)]
pub enum ReadError {
    Cancelled,
    Project(ProjectError),
}
impl From<ProjectError> for ReadError {
    fn from(e: ProjectError) -> Self {
        Self::Project(e)
    }
}
impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("cancelled"),
            Self::Project(e) => e.fmt(f),
        }
    }
}
impl std::error::Error for ReadError {}

pub(super) fn check(cancel: &AtomicBool) -> Result<(), ReadError> {
    if cancel.load(MemoryOrder::Relaxed) {
        Err(ReadError::Cancelled)
    } else {
        Ok(())
    }
}

/// Metadata is cheap. Implementations fetch original revisions, annotations
/// and committed prefixes only as needed. A view belongs to a single row.
pub trait ExchangeView {
    fn summary(&self) -> &ExchangeSummary;
    fn source(&self) -> Option<&str> {
        None
    }
    fn scope(&self) -> ScopeLabel {
        ScopeLabel::Unlabelled
    }
    fn annotation(&mut self) -> Result<Option<&Annotation>, ReadError> {
        Ok(None)
    }
    fn detail(&mut self) -> Result<&ExchangeDetail, ReadError>;
    /// Return at most limit bytes, content-decoded where possible. Check cancel between reads.
    fn body(&mut self, side: Side, limit: usize, cancel: &AtomicBool) -> Result<&[u8], ReadError>;
}

/// Cache for the lifetime of one row evaluation. Construct a fresh view to
/// refresh an active exchange or after annotation changes.
pub struct ReaderView<'a> {
    reader: &'a ProjectReader,
    summary: &'a ExchangeSummary,
    scope: ScopeLabel,
    source: Option<&'a str>,
    annotation: Option<Option<Annotation>>,
    detail: Option<ExchangeDetail>,
    bodies: [Vec<u8>; 2],
    decoded: [Option<Vec<u8>>; 2],
}

impl<'a> ReaderView<'a> {
    pub fn new(
        reader: &'a ProjectReader,
        summary: &'a ExchangeSummary,
        scopes: &ScopeRules,
        source: Option<&'a str>,
    ) -> Self {
        Self {
            reader,
            summary,
            scope: scopes.classify_summary(summary),
            source,
            annotation: None,
            detail: None,
            bodies: Default::default(),
            decoded: Default::default(),
        }
    }
}

impl ExchangeView for ReaderView<'_> {
    fn summary(&self) -> &ExchangeSummary {
        self.summary
    }
    fn scope(&self) -> ScopeLabel {
        self.scope
    }
    fn source(&self) -> Option<&str> {
        self.source
    }
    fn annotation(&mut self) -> Result<Option<&Annotation>, ReadError> {
        if self.annotation.is_none() {
            self.annotation = Some(
                self.reader
                    .read_annotation(self.summary.id)?
                    .map(|a| a.annotation),
            );
        }
        Ok(self.annotation.as_ref().and_then(Option::as_ref))
    }
    fn detail(&mut self) -> Result<&ExchangeDetail, ReadError> {
        if self.detail.is_none() {
            self.detail = Some(self.reader.read_exchange(self.summary.id)?);
        }
        Ok(self.detail.as_ref().unwrap())
    }
    fn body(&mut self, side: Side, limit: usize, cancel: &AtomicBool) -> Result<&[u8], ReadError> {
        check(cancel)?;
        let Some(body) = side.revision(self.detail()?).and_then(|r| r.body.as_ref()) else {
            return Ok(&[]);
        };
        let (id, committed) = (body.id, body.committed_len);
        let headers = side
            .revision(self.detail.as_ref().expect("read above"))
            .map(|r| encoding_headers(&r.headers))
            .unwrap_or_default();
        // The limit counts decoded bytes, and framing can make a compressed
        // body slightly longer than its text.
        let stored = if headers.is_empty() {
            limit
        } else {
            limit.saturating_add(limit / 16 + 4096)
        };
        let end = stored.min(usize::try_from(committed).unwrap_or(usize::MAX));
        let out = &mut self.bodies[side as usize];
        while out.len() < end {
            check(cancel)?;
            let n = (end - out.len()).min(BODY_WINDOW_LEN);
            let range = self.reader.read_body_range(id, out.len() as u64, n)?;
            if range.bytes.len() != n {
                return Err(changed_body());
            }
            out.extend(range.bytes);
        }
        let text = &mut self.decoded[side as usize];
        if text.is_none() {
            *text = decode_body(&headers, &out[..end]).map(|d| d.bytes);
        }
        match text {
            Some(text) => Ok(&text[..text.len().min(limit)]),
            None => Ok(&out[..end.min(limit)]),
        }
    }
}

/// The stored headers that say how to decode a body.
pub(crate) fn encoding_headers(headers: &[HeaderField]) -> HeaderList {
    HeaderList(
        headers
            .iter()
            .filter(|h| h.name.eq_ignore_ascii_case("content-encoding"))
            .map(|h| {
                (
                    h.name.clone(),
                    String::from_utf8_lossy(&h.value).into_owned(),
                )
            })
            .collect(),
    )
}

pub(super) fn changed_body() -> ReadError {
    ProjectError::InvalidState {
        reason: "committed body changed during query",
    }
    .into()
}

pub(super) fn target(path: &str) -> (&str, &str) {
    let path = path.split('#').next().unwrap_or_default();
    path.split_once('?').unwrap_or((path, ""))
}

fn authority(s: &str) -> (&str, Option<u16>) {
    let end = if s.starts_with('[') {
        s.find(']').map(|i| i + 1)
    } else {
        None
    }
    .or_else(|| s.find(':'))
    .unwrap_or(s.len());
    (
        &s[..end],
        s[end..]
            .strip_prefix(':')
            .and_then(|port| port.parse().ok()),
    )
}

/// Preserve header bytes, order and duplicates, even on non-UTF8 input.
pub(super) fn head(detail: &ExchangeDetail, side: Side, start_line: bool) -> Option<Vec<u8>> {
    let rev = side.revision(detail)?;
    let mut out = Vec::new();
    if start_line {
        let version = &rev.protocol_version;
        let line = match side {
            Side::Request => format!(
                "{} {} {version}",
                detail.summary.method, detail.summary.path
            ),
            Side::Response => {
                let mut s = format!("{version} {}", rev.status_code?);
                if let Some(reason) = rev.reason_phrase.as_deref().filter(|s| !s.is_empty()) {
                    s.push(' ');
                    s.push_str(reason);
                }
                s
            }
        };
        out.extend(line.as_bytes());
        out.extend(b"\r\n");
    }
    for h in &rev.headers {
        out.extend(h.name.as_bytes());
        out.extend(b": ");
        out.extend(&h.value);
        out.extend(b"\r\n");
    }
    if start_line {
        out.extend(b"\r\n");
    }
    Some(out)
}

pub(super) fn raw(
    view: &mut dyn ExchangeView,
    side: Side,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>, ReadError> {
    let Some(mut out) = head(view.detail()?, side, true) else {
        return Ok(None);
    };
    out.extend(view.body(side, limit, cancel)?);
    Ok(Some(out))
}

impl Predicate {
    fn compare(&self, order: Ordering) -> bool {
        match self.op {
            Op::Eq | Op::Ne => order.is_eq(),
            Op::Gt => order.is_gt(),
            Op::Gte => order.is_ge(),
            Op::Lt => order.is_lt(),
            Op::Lte => order.is_le(),
            _ => unreachable!(),
        }
    }
    fn number(&self, n: i64) -> bool {
        match self.value {
            Value::Number(v) => self.compare(n.cmp(&v)),
            Value::Text(_) => self.bytes(n.to_string().as_bytes()),
        }
    }
    fn bytes(&self, data: &[u8]) -> bool {
        let Value::Text(v) = &self.value else {
            unreachable!()
        };
        if let Some(re) = &self.pattern {
            // SQLite lower() on the indexed host uses ASCII folding only.
            if self.field == Field::Host && matches!(self.op, Op::Cont | Op::Ncont) {
                return re.is_match(&data.to_ascii_lowercase());
            }
            return re.is_match(data);
        }
        let v = v.as_bytes();
        let (a, b);
        let (data, v) = if self.field == Field::Host {
            a = data.to_ascii_lowercase();
            b = v.to_ascii_lowercase();
            (a.as_slice(), b.as_slice())
        } else {
            (data, v)
        };
        self.compare(data.cmp(v))
    }

    fn evaluate(
        &self,
        view: &mut dyn ExchangeView,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<bool, ReadError> {
        use Field::*;
        use Side::*;
        let s = view.summary();
        let text = |s: &str| self.bytes(s.as_bytes());
        let matched = match &self.field {
            Method => text(&s.method),
            Host => text(authority(&s.authority).0),
            Port => authority(&s.authority)
                .1
                .is_some_and(|p| self.number(p.into())),
            Path => text(target(&s.path).0),
            Query => text(target(&s.path).1),
            Ext => {
                let name = target(&s.path).0.rsplit('/').next().unwrap_or_default();
                text(name.rsplit_once('.').map_or("", |(_, ext)| ext))
            }
            Status => s.status_code.is_some_and(|v| self.number(v.into())),
            Time => s.duration_ms.is_some_and(|v| self.number(v as i64)),
            Id => self.number(s.id.as_i64()),
            State => text(s.state.as_str()),
            Source => view.source().is_some_and(text),
            Scope => text(match view.scope() {
                ScopeLabel::In => "in",
                ScopeLabel::Out => "out",
                ScopeLabel::Unlabelled => "unlabelled",
            }),
            Color => view
                .annotation()?
                .and_then(|a| a.color)
                .is_some_and(|c| text(c.as_str())),
            Note => view.annotation()?.is_some_and(|a| text(&a.note)),
            ReqHeader(name) | RespHeader(name) => {
                let side = if matches!(self.field, ReqHeader(_)) {
                    Request
                } else {
                    Response
                };
                side.revision(view.detail()?).is_some_and(|r| {
                    r.headers
                        .iter()
                        .any(|h| h.name.eq_ignore_ascii_case(name) && self.bytes(&h.value))
                })
            }
            Headers => head(view.detail()?, Request, false).is_some_and(|h| self.bytes(&h)),
            Mime => view.detail()?.response.as_ref().is_some_and(|r| {
                r.headers.iter().any(|h| {
                    h.name.eq_ignore_ascii_case("content-type")
                        && text(
                            &String::from_utf8_lossy(&h.value)
                                .split(';')
                                .next()
                                .unwrap_or_default()
                                .trim()
                                .to_ascii_lowercase(),
                        )
                })
            }),
            RequestLen | ResponseLen => {
                let side = if self.field == RequestLen {
                    Request
                } else {
                    Response
                };
                side.revision(view.detail()?).is_some_and(|r| {
                    self.number(r.body.as_ref().map_or(0, |b| b.committed_len as i64))
                })
            }
            RequestBody | ResponseBody => {
                let side = if self.field == RequestBody {
                    Request
                } else {
                    Response
                };
                side.revision(view.detail()?).is_some()
                    && self.bytes(view.body(side, limit, cancel)?)
            }
            RequestRaw | ResponseRaw => {
                let side = if self.field == RequestRaw {
                    Request
                } else {
                    Response
                };
                raw(view, side, limit, cancel)?.is_some_and(|v| self.bytes(&v))
            }
        };
        Ok(matched != self.op.negative())
    }
}

pub(super) fn evaluate(
    expr: &Expr,
    view: &mut dyn ExchangeView,
    limit: usize,
    cancel: &AtomicBool,
) -> Result<bool, ReadError> {
    check(cancel)?;
    let result = match expr {
        Expr::Compare(p) => p.evaluate(view, limit, cancel)?,
        Expr::And(xs) | Expr::Or(xs) => {
            let and = matches!(expr, Expr::And(_));
            for x in xs {
                if evaluate(x, view, limit, cancel)? != and {
                    return Ok(!and);
                }
            }
            and
        }
        Expr::Not(x) => !evaluate(x, view, limit, cancel)?,
        Expr::Anywhere(needle) => {
            let needle = needle.to_ascii_lowercase();
            let found = |data: &[u8]| {
                String::from_utf8_lossy(data)
                    .to_ascii_lowercase()
                    .contains(&needle)
            };
            found(view.summary().authority.as_bytes())
                || view.annotation()?.is_some_and(|a| {
                    found(a.note.as_bytes())
                        || a.color.is_some_and(|c| found(c.as_str().as_bytes()))
                })
                || raw(view, Side::Request, limit, cancel)?.is_some_and(|v| found(&v))
                || raw(view, Side::Response, limit, cancel)?.is_some_and(|v| found(&v))
        }
        Expr::Preset(_) => unreachable!("presets resolved before evaluation"),
    };
    check(cancel)?;
    Ok(result)
}
