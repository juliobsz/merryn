use std::sync::{Arc, Mutex};

use rhai::{Blob, Engine, Scope};
use url::form_urlencoded;

use super::{Native, ScriptError};
use crate::net::{HeaderList, ParsedRequest, ParsedResponse};

pub(in crate::automation) trait Message:
    Clone + Send + Sync + 'static
{
    fn fields(&mut self) -> (&mut HeaderList, &mut Vec<u8>);
    fn size(&self) -> usize;
    fn fix_length(&mut self);
}

fn headers_size(headers: &HeaderList) -> usize {
    headers.iter().map(|(k, v)| k.len() + v.len() + 4).sum()
}

impl Message for ParsedRequest {
    fn fields(&mut self) -> (&mut HeaderList, &mut Vec<u8>) {
        (&mut self.headers, &mut self.body)
    }
    fn size(&self) -> usize {
        self.method.len()
            + self.target.len()
            + self.version.len()
            + headers_size(&self.headers)
            + self.body.len()
            + 6
    }
    fn fix_length(&mut self) {
        self.fix_content_length();
    }
}

impl Message for ParsedResponse {
    fn fields(&mut self) -> (&mut HeaderList, &mut Vec<u8>) {
        (&mut self.headers, &mut self.body)
    }
    fn size(&self) -> usize {
        self.reason.len() + self.version.len() + headers_size(&self.headers) + self.body.len() + 9
    }
    fn fix_length(&mut self) {
        if self.headers.get("transfer-encoding").is_none() {
            self.headers
                .set("Content-Length", self.body.len().to_string());
        }
    }
}

// Copies in the script refer to the same staged message. A script can neither
// amplify the input by cloning it nor replace a binding to bypass checks.
#[derive(Clone)]
struct Handle<T> {
    inner: Arc<Mutex<T>>,
    limit: usize,
}
impl<T: Message> Handle<T> {
    fn new(item: &T, limit: usize) -> Result<Self, ScriptError> {
        if item.size() > limit {
            return Err(ScriptError::host("input message too large"));
        }
        Ok(Self {
            inner: Arc::new(Mutex::new(item.clone())),
            limit,
        })
    }
    fn read<R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        f(&mut self.inner.lock().unwrap())
    }
    fn edit(&self, f: impl FnOnce(&mut T)) -> Native<()> {
        self.read(|m| {
            let mut next = m.clone();
            f(&mut next);
            if next.size() > self.limit {
                return Err("message size limit exceeded".into());
            }
            *m = next;
            Ok(())
        })
    }
    fn body(&self, bytes: Blob) -> Native<()> {
        self.edit(|m| {
            *m.fields().1 = bytes;
            m.fix_length();
        })
    }
}

type Request = Handle<ParsedRequest>;
type Response = Handle<ParsedResponse>;
pub(in crate::automation) struct Messages(Option<Request>, Option<Response>);

pub(in crate::automation) fn bind(
    scope: &mut Scope<'_>,
    request: Option<&ParsedRequest>,
    response: Option<&ParsedResponse>,
    max: usize,
) -> Result<Messages, ScriptError> {
    let req = request.map(|r| Handle::new(r, max)).transpose()?;
    let res = response.map(|r| Handle::new(r, max)).transpose()?;
    if let Some(r) = &req {
        scope.push("request", r.clone());
    }
    if let Some(r) = &res {
        scope.push("response", r.clone());
    }
    Ok(Messages(req, res))
}
impl Messages {
    pub fn commit(self, req: Option<&mut ParsedRequest>, res: Option<&mut ParsedResponse>) {
        if let Some((r, out)) = self.0.zip(req) {
            r.read(|m| std::mem::swap(out, m));
        }
        if let Some((r, out)) = self.1.zip(res) {
            r.read(|m| std::mem::swap(out, m));
        }
    }
}

fn common<T: Message>(engine: &mut Engine) {
    engine
        .register_fn("header", |r: &mut Handle<T>, name: &str| {
            r.read(|m| m.fields().0.get(name).unwrap_or_default().to_owned())
        })
        .register_fn(
            "set_header",
            |r: &mut Handle<T>, name: &str, v: &str| -> Native<()> {
                if http::HeaderName::from_bytes(name.as_bytes()).is_err()
                    || http::HeaderValue::from_str(v).is_err()
                {
                    return Err("invalid HTTP header".into());
                }
                r.edit(|m| m.fields().0.set(name, v))
            },
        )
        .register_fn("remove_header", |r: &mut Handle<T>, name: &str| {
            r.read(|m| m.fields().0.remove(name) as i64)
        })
        .register_get_set(
            "body",
            |r: &mut Handle<T>| r.read(|m| String::from_utf8_lossy(m.fields().1).into_owned()),
            |r: &mut Handle<T>, s: String| r.body(s.into_bytes()),
        )
        .register_get_set(
            "bytes",
            |r: &mut Handle<T>| r.read(|m| m.fields().1.clone()),
            |r: &mut Handle<T>, b: Blob| r.body(b),
        );
}

fn query_edit(r: &mut Request, name: &str, value: Option<&str>) -> Native<()> {
    r.edit(|m| {
        let (target, fragment) = m
            .target
            .split_at(m.target.find('#').unwrap_or(m.target.len()));
        let (base, query) = target.split_once('?').unwrap_or((target, ""));
        // Preserve the original escaping of unrelated parameters.
        let mut pairs: Vec<_> = query
            .split('&')
            .filter(|pair| {
                !pair.is_empty()
                    && !form_urlencoded::parse(pair.as_bytes()).any(|(key, _)| key == name)
            })
            .collect();
        let encoded;
        if let Some(v) = value {
            encoded = form_urlencoded::Serializer::new(String::new())
                .append_pair(name, v)
                .finish();
            pairs.push(&encoded);
        }
        let sep = if pairs.is_empty() { "" } else { "?" };
        m.target = format!("{base}{sep}{}{fragment}", pairs.join("&"));
    })
}

// An origin-form target can contain an absolute URL inside a query value.
fn path_range(target: &str) -> std::ops::Range<usize> {
    let end = target.find(['?', '#']).unwrap_or(target.len());
    let start = if target.starts_with('/') {
        0
    } else {
        target[..end].split_once("://").map_or(0, |(_, rest)| {
            end - rest.len() + rest.find('/').unwrap_or(rest.len())
        })
    };
    start..end
}

pub(super) fn register(engine: &mut Engine) {
    common::<ParsedRequest>(engine);
    common::<ParsedResponse>(engine);
    engine
        .register_get_set(
            "method",
            |r: &mut Request| r.read(|m| m.method.clone()),
            |r: &mut Request, v: String| -> Native<()> {
                http::Method::from_bytes(v.as_bytes()).map_err(|e| e.to_string())?;
                r.edit(|m| m.method = v)
            },
        )
        .register_get_set(
            "url",
            |r: &mut Request| r.read(|m| m.target.clone()),
            |r: &mut Request, v: String| -> Native<()> {
                if v.is_empty()
                    || v.bytes()
                        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
                {
                    return Err("invalid request target".into());
                }
                r.edit(|m| m.target = v)
            },
        )
        .register_get_set(
            "path",
            |r: &mut Request| {
                r.read(|m| {
                    let path = &m.target[path_range(&m.target)];
                    if path.is_empty() {
                        "/".to_owned()
                    } else {
                        path.to_owned()
                    }
                })
            },
            |r: &mut Request, v: String| -> Native<()> {
                if !v.starts_with('/')
                    || v.contains(['?', '#'])
                    || v.bytes()
                        .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
                {
                    return Err("invalid path".into());
                }
                r.edit(|m| {
                    m.target.replace_range(path_range(&m.target), &v);
                })
            },
        )
        .register_fn("query", |r: &mut Request, key: &str| {
            r.read(|m| {
                let query = m
                    .target
                    .split('#')
                    .next()
                    .unwrap_or_default()
                    .split_once('?')
                    .map_or("", |(_, query)| query);
                form_urlencoded::parse(query.as_bytes())
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.into_owned())
                    .unwrap_or_default()
            })
        })
        .register_fn("set_query", |r: &mut Request, key: &str, v: &str| {
            query_edit(r, key, Some(v))
        })
        .register_fn("remove_query", |r: &mut Request, key: &str| {
            query_edit(r, key, None)
        })
        .register_get_set(
            "status",
            |r: &mut Response| r.read(|m| i64::from(m.status)),
            |r: &mut Response, v: i64| -> Native<()> {
                let status =
                    http::StatusCode::from_u16(u16::try_from(v).map_err(|_| "invalid status")?)
                        .map_err(|e| e.to_string())?;
                r.edit(|m| {
                    m.status = status.as_u16();
                    m.reason = status.canonical_reason().unwrap_or_default().to_owned();
                })
            },
        );
}
