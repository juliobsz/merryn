use super::{Error, MAX_SAMPLE_BYTES, MAX_TOKEN_BYTES, MAX_TOKENS};
use crate::net::{OutboundRequest, ParsedResponse, RequestSender, RequestSource};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Extraction {
    Cookie(String),
    Header(String),
    /// UTF-8 response body. Group zero is the whole match.
    Regex {
        pattern: String,
        group: usize,
    },
    /// RFC 6901 pointer or a simple path such as $.items[0].token.
    JsonPath(String),
}

enum Rule<'a> {
    Cookie(&'a str),
    Header(&'a str),
    Regex(Regex, usize),
    Pointer(String),
}

fn pointer(path: &str) -> Result<String, Error> {
    let bad = || Error::Rule("expected a JSON pointer or $.field[index]".into());
    if path.starts_with('/') || path.is_empty() {
        return Ok(path.into());
    }
    let mut rest = path.strip_prefix('$').ok_or_else(bad)?;
    let mut out = String::new();
    while !rest.is_empty() {
        out.push('/');
        if let Some(after) = rest.strip_prefix('.') {
            let end = after.find(['.', '[', ']']).unwrap_or(after.len());
            if end == 0 {
                return Err(bad());
            }
            out.push_str(&after[..end].replace('~', "~0").replace('/', "~1"));
            rest = &after[end..];
        } else if let Some(after) = rest.strip_prefix('[') {
            let (index, tail) = after.split_once(']').ok_or_else(bad)?;
            if index.is_empty() || !index.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad());
            }
            out.push_str(index);
            rest = tail;
        } else {
            return Err(bad());
        }
    }
    Ok(out)
}

impl Extraction {
    fn compile(&self) -> Result<Rule<'_>, Error> {
        match self {
            Self::Header(s) if !s.is_empty() => Ok(Rule::Header(s)),
            Self::Cookie(s) if !s.is_empty() => Ok(Rule::Cookie(s)),
            Self::Regex { pattern, group } => {
                if pattern.len() > MAX_TOKEN_BYTES {
                    return Err(Error::Limit);
                }
                let re = Regex::new(pattern).map_err(|e| Error::Rule(e.to_string()))?;
                if *group >= re.captures_len() {
                    return Err(Error::Rule("capture group out of range".into()));
                }
                Ok(Rule::Regex(re, *group))
            }
            Self::JsonPath(path) => Ok(Rule::Pointer(pointer(path)?)),
            _ => Err(Error::Rule("empty name".into())),
        }
    }

    pub fn extract(&self, response: &ParsedResponse) -> Result<String, Error> {
        self.compile()?.extract(response)
    }
}

impl Rule<'_> {
    fn extract(&self, response: &ParsedResponse) -> Result<String, Error> {
        let body = || {
            if response.body.len() > MAX_SAMPLE_BYTES {
                Err(Error::Limit)
            } else {
                Ok(response.body.as_slice())
            }
        };
        let owned;
        let token = match self {
            Self::Header(name) => response.headers.get(name),
            Self::Cookie(name) => response.headers.get_all("set-cookie").find_map(|s| {
                let pair = s.split(';').next()?;
                let (key, value) = pair.split_once('=')?;
                let v = value.trim();
                (key.trim() == *name).then(|| {
                    v.strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .unwrap_or(v)
                })
            }),
            Self::Regex(regex, group) => regex
                .captures(std::str::from_utf8(body()?).map_err(|_| Error::Response)?)
                .and_then(|caps| caps.get(*group))
                .map(|m| m.as_str()),
            Self::Pointer(p) => {
                owned = serde_json::from_slice::<Value>(body()?).map_err(|_| Error::Response)?;
                match owned.pointer(p) {
                    Some(Value::String(s)) => Some(s.as_str()),
                    Some(Value::Number(n)) => return Ok(n.to_string()),
                    _ => None,
                }
            }
        }
        .filter(|s| !s.is_empty())
        .ok_or(Error::Missing)?;
        if token.len() > MAX_TOKEN_BYTES {
            return Err(Error::Limit);
        }
        Ok(token.to_owned())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub extraction: Extraction,
    pub count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub completed: usize,
    pub requested: usize,
    pub cancelled: bool,
    pub finished: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    pub tokens: Vec<String>,
    pub progress: Progress,
    /// The first failure stops the sample without discarding earlier tokens.
    pub error: Option<Error>,
}

#[derive(Clone)]
pub struct Control {
    cancel: watch::Sender<bool>,
    pub progress: watch::Receiver<Progress>,
}

impl Control {
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }

    pub fn snapshot(&self) -> Progress {
        *self.progress.borrow()
    }
}

/// Prepare a sequential sample of a caller-supplied request. Poll or spawn the
/// returned future on the existing runtime. Cancel (or drop every control)
/// to interrupt an in-flight send and keep completed samples. No retries.
pub fn collect(
    sender: Arc<dyn RequestSender>,
    mut request: OutboundRequest,
    config: Config,
) -> (Control, impl Future<Output = Sample> + Send) {
    request.source = RequestSource::Sequencer;
    request.options.max_response_bytes = request.options.max_response_bytes.min(MAX_SAMPLE_BYTES);
    let mut state = Progress {
        completed: 0,
        requested: config.count,
        cancelled: false,
        finished: false,
    };
    let (progress_tx, progress) = watch::channel(state);
    let (cancel, mut cancelled) = watch::channel(false);
    let task = async move {
        let mut tokens = Vec::new();
        let result = async {
            if !(1..=MAX_TOKENS).contains(&config.count) {
                return Err(Error::Limit);
            }
            let rule = config.extraction.compile()?;
            let mut size = 0;
            for _ in 0..config.count {
                let response = tokio::select! {
                    biased;
                    _ = cancelled.changed() => {
                        state.cancelled = true;
                        break;
                    }
                    // Delay even constructing the send until after the cancellation check.
                    result = async { sender.send(request.clone()).await } => {
                        result.map_err(|e| Error::Send(e.to_string()))?
                    }
                };
                let token = rule.extract(&response.parsed().ok_or(Error::Response)?)?;
                size += token.len();
                if size > MAX_SAMPLE_BYTES {
                    return Err(Error::Limit);
                }
                tokens.push(token);
                state.completed = tokens.len();
                progress_tx.send_replace(state);
                tokio::task::yield_now().await;
            }
            Ok(())
        }
        .await;
        state.finished = true;
        progress_tx.send_replace(state);
        Sample {
            tokens,
            progress: state,
            error: result.err(),
        }
    };
    (Control { cancel, progress }, task)
}
