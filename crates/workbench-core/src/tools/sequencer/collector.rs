use super::{Error, MAX_SAMPLE_BYTES, MAX_TOKEN_BYTES, MAX_TOKENS};
use crate::net::{OutboundRequest, ParsedResponse, RequestSender, RequestSource};
use crate::tasks::TaskHandle;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

pub const MAX_CONCURRENCY: usize = 32;
pub const MAX_DELAY_MS: u64 = 60_000;

fn default_concurrency() -> usize {
    1
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Extraction {
    Cookie(String),
    Header(String),
    /// UTF-8 response body. Group zero is the whole match.
    Regex {
        pattern: String,
        group: usize,
    },
    /// Substring between `start` and `end` delimiters in the UTF-8 response body.
    Delimiters {
        start: String,
        end: String,
    },
    /// RFC 6901 pointer or a simple path such as $.items[0].token.
    JsonPath(String),
}

enum Rule {
    Cookie(String),
    Header(String),
    Regex(Regex, usize),
    Delimiters { start: String, end: String },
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
    fn compile(&self) -> Result<Rule, Error> {
        match self {
            Self::Header(s) if !s.is_empty() => Ok(Rule::Header(s.clone())),
            Self::Cookie(s) if !s.is_empty() => Ok(Rule::Cookie(s.clone())),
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
            Self::Delimiters { start, end } => {
                if start.is_empty() && end.is_empty() {
                    return Err(Error::Rule("at least one delimiter is required".into()));
                }
                if start.len() > MAX_TOKEN_BYTES || end.len() > MAX_TOKEN_BYTES {
                    return Err(Error::Limit);
                }
                Ok(Rule::Delimiters {
                    start: start.clone(),
                    end: end.clone(),
                })
            }
            Self::JsonPath(path) => Ok(Rule::Pointer(pointer(path)?)),
            _ => Err(Error::Rule("empty name".into())),
        }
    }

    pub fn extract(&self, response: &ParsedResponse) -> Result<String, Error> {
        self.compile()?.extract(response)
    }
}

impl Rule {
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
                (key.trim() == name.as_str()).then(|| {
                    v.strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .unwrap_or(v)
                })
            }),
            Self::Regex(regex, group) => regex
                .captures(std::str::from_utf8(body()?).map_err(|_| Error::Response)?)
                .and_then(|caps| caps.get(*group))
                .map(|m| m.as_str()),
            Self::Delimiters { start, end } => {
                let text = std::str::from_utf8(body()?).map_err(|_| Error::Response)?;
                let after = if start.is_empty() {
                    text
                } else {
                    text.split_once(start.as_str())
                        .map(|(_, rest)| rest)
                        .ok_or(Error::Missing)?
                };
                if end.is_empty() {
                    Some(after)
                } else {
                    after.split_once(end.as_str()).map(|(tok, _)| tok)
                }
            }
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
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default)]
    pub delay_ms: u64,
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

async fn run_collect<F>(
    sender: Arc<dyn RequestSender>,
    mut request: OutboundRequest,
    config: Config,
    mut cancel: watch::Receiver<bool>,
    task: Option<&TaskHandle>,
    progress_tx: Option<&watch::Sender<Progress>>,
    mut on_token: F,
) -> Sample
where
    F: FnMut(&str, Progress) + Send,
{
    request.source = RequestSource::Sequencer;
    request.options.max_response_bytes = request.options.max_response_bytes.min(MAX_SAMPLE_BYTES);
    let mut state = Progress {
        completed: 0,
        requested: config.count,
        cancelled: false,
        finished: false,
    };
    if let Some(t) = task {
        t.set_total(Some(config.count as u64));
    }
    let mut tokens = Vec::new();
    let result = async {
        if !(1..=MAX_TOKENS).contains(&config.count)
            || !(1..=MAX_CONCURRENCY).contains(&config.concurrency)
            || config.delay_ms > MAX_DELAY_MS
        {
            return Err(Error::Limit);
        }
        let rule = Arc::new(config.extraction.compile()?);
        let delay = Duration::from_millis(config.delay_ms);
        let mut size = 0usize;
        let mut launched = 0usize;
        let mut join_set = tokio::task::JoinSet::new();

        loop {
            while join_set.len() < config.concurrency && launched < config.count {
                if *cancel.borrow() || task.is_some_and(TaskHandle::is_cancelled) {
                    state.cancelled = true;
                    break;
                }
                if let Some(t) = task
                    && t.checkpoint().await.is_err()
                {
                    state.cancelled = true;
                    break;
                }
                if launched > 0 && !delay.is_zero() {
                    let aborted = tokio::select! {
                        biased;
                        _ = cancel.changed() => true,
                        _ = async {
                            match task {
                                Some(t) => t.cancelled().await,
                                None => std::future::pending().await,
                            }
                        } => true,
                        _ = tokio::time::sleep(delay) => false,
                    };
                    if aborted {
                        state.cancelled = true;
                        break;
                    }
                    if let Some(t) = task
                        && t.checkpoint().await.is_err()
                    {
                        state.cancelled = true;
                        break;
                    }
                }
                let sender = sender.clone();
                let req = request.clone();
                let rule = rule.clone();
                launched += 1;
                join_set.spawn(async move {
                    let response = sender
                        .send(req)
                        .await
                        .map_err(|e| Error::Send(e.to_string()))?;
                    let parsed = response.parsed().ok_or(Error::Response)?;
                    rule.extract(&parsed)
                });
            }

            if state.cancelled {
                join_set.abort_all();
                break;
            }
            if join_set.is_empty() {
                break;
            }

            let next = tokio::select! {
                biased;
                _ = cancel.changed() => {
                    state.cancelled = true;
                    join_set.abort_all();
                    break;
                }
                _ = async {
                    match task {
                        Some(t) => t.cancelled().await,
                        None => std::future::pending().await,
                    }
                } => {
                    state.cancelled = true;
                    join_set.abort_all();
                    break;
                }
                res = join_set.join_next() => res,
            };

            match next {
                Some(Ok(Ok(token))) => {
                    size += token.len();
                    if size > MAX_SAMPLE_BYTES {
                        join_set.abort_all();
                        return Err(Error::Limit);
                    }
                    state.completed = tokens.len() + 1;
                    on_token(&token, state);
                    tokens.push(token);
                    if let Some(tx) = progress_tx {
                        tx.send_replace(state);
                    }
                    if let Some(t) = task {
                        t.set_done(tokens.len() as u64);
                        t.set_detail(format!("{} of {} tokens", tokens.len(), config.count));
                    }
                    tokio::task::yield_now().await;
                }
                Some(Ok(Err(err))) => {
                    join_set.abort_all();
                    return Err(err);
                }
                Some(Err(join_err)) => {
                    join_set.abort_all();
                    if !join_err.is_cancelled() {
                        return Err(Error::Send(join_err.to_string()));
                    }
                    break;
                }
                None => break,
            }
        }
        Ok(())
    }
    .await;
    state.finished = true;
    if let Some(tx) = progress_tx {
        tx.send_replace(state);
    }
    Sample {
        tokens,
        progress: state,
        error: result.err(),
    }
}

/// Prepare a sample of a caller-supplied request, respecting `config.concurrency`
/// and `config.delay_ms`. Poll or spawn the returned future on the existing
/// runtime. Cancel (or drop every control) to interrupt in-flight sends and keep
/// completed samples. No retries.
pub fn collect(
    sender: Arc<dyn RequestSender>,
    request: OutboundRequest,
    config: Config,
) -> (Control, impl Future<Output = Sample> + Send) {
    let initial = Progress {
        completed: 0,
        requested: config.count,
        cancelled: false,
        finished: false,
    };
    let (progress_tx, progress) = watch::channel(initial);
    let (cancel, cancelled) = watch::channel(false);
    let task = async move {
        run_collect(
            sender,
            request,
            config,
            cancelled,
            None,
            Some(&progress_tx),
            |_, _| {},
        )
        .await
    };
    (Control { cancel, progress }, task)
}

/// Collect tokens while reporting progress and honoring pause/resume/cancel
/// through a [`TaskHandle`]. Calls `on_token` as each token is extracted.
pub async fn collect_with_task<F>(
    sender: Arc<dyn RequestSender>,
    request: OutboundRequest,
    config: Config,
    task: &TaskHandle,
    on_token: F,
) -> Sample
where
    F: FnMut(&str, Progress) + Send,
{
    let (_tx, cancel) = watch::channel(false);
    run_collect(sender, request, config, cancel, Some(task), None, on_token).await
}
