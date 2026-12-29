//! Greedy request reduction. Supply an existing baseline and an outbound
//! request with the desired target and send options. Each attempt sends one
//! candidate, so only use this with requests that are safe to repeat.
//!
//! Accepted changes are retained on budget exhaustion or cancellation.
//! The search stops when a pass removes nothing. It does not guarantee a
//! globally minimal request. Framing and routing headers are preserved.

use super::inspector::{self, EditError, FieldKind};
use crate::net::{OutboundRequest, ParsedResponse, RequestSender, SendError};
use crate::tasks::TaskHandle;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::watch;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SameResponse {
    pub status_equal: bool,
    /// Maximum absolute body length difference in bytes. None disables it.
    pub length_tolerance: Option<usize>,
    /// Case-sensitive substring of the response body.
    pub must_contain: Option<String>,
}

impl Default for SameResponse {
    fn default() -> Self {
        Self {
            status_equal: true,
            length_tolerance: Some(0),
            must_contain: None,
        }
    }
}

impl SameResponse {
    pub fn matches(&self, baseline: &ParsedResponse, response: &ParsedResponse) -> bool {
        (!self.status_equal || baseline.status == response.status)
            && self
                .length_tolerance
                .is_none_or(|t| baseline.body.len().abs_diff(response.body.len()) <= t)
            && self.must_contain.as_ref().is_none_or(|s| {
                s.is_empty() || response.body.windows(s.len()).any(|w| w == s.as_bytes())
            })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Config {
    pub predicate: SameResponse,
    pub budget: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            predicate: SameResponse::default(),
            budget: 100,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Outcome {
    Removed,
    Different,
    InvalidResponse,
    SendFailed(String),
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Attempt {
    pub kind: FieldKind,
    pub name: String,
    pub outcome: Outcome,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Stop {
    Complete,
    Budget,
    Cancelled,
    InvalidRequest,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Progress {
    pub budget: usize,
    pub sent: usize,
    pub removed: usize,
    pub stopped: Option<Stop>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Minimized {
    pub raw: Vec<u8>,
    pub log: Vec<Attempt>,
    pub stopped: Stop,
}

#[derive(Clone)]
pub struct Handle {
    cancel: watch::Sender<bool>,
    progress: watch::Receiver<Progress>,
}

impl Handle {
    /// Stops scheduling attempts and drops any in-flight sender future.
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }
    pub fn progress(&self) -> Progress {
        *self.progress.borrow()
    }
    pub fn subscribe(&self) -> watch::Receiver<Progress> {
        self.progress.clone()
    }
}

pub struct Minimizer {
    sender: Arc<dyn RequestSender>,
    config: Config,
    progress: watch::Sender<Progress>,
    cancel: watch::Receiver<bool>,
    handle: Handle,
}

impl Minimizer {
    pub fn new(sender: Arc<dyn RequestSender>, config: Config) -> Self {
        let (progress, receiver) = watch::channel(Progress {
            budget: config.budget,
            ..Default::default()
        });
        let (tx, cancel) = watch::channel(false);
        Self {
            sender,
            config,
            cancel,
            progress,
            handle: Handle {
                cancel: tx,
                progress: receiver,
            },
        }
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    /// Run once. Sender errors and unparseable responses are logged as
    /// rejected attempts. All attempts, including these failures, cost budget.
    pub async fn run(
        self,
        request: OutboundRequest,
        baseline: &ParsedResponse,
    ) -> Result<Minimized, EditError> {
        self.run_inner(request, baseline, None, &mut |_, _| {})
            .await
    }

    /// Run while reporting progress and honoring pause/cancel on `task`,
    /// invoking `on_attempt` after each candidate with the latest reduced
    /// request bytes.
    pub async fn run_with_task<F>(
        self,
        request: OutboundRequest,
        baseline: &ParsedResponse,
        task: &TaskHandle,
        mut on_attempt: F,
    ) -> Result<Minimized, EditError>
    where
        F: FnMut(&Attempt, &[u8]) + Send,
    {
        task.set_total(Some(self.config.budget as u64));
        self.run_inner(request, baseline, Some(task), &mut on_attempt)
            .await
    }

    async fn run_inner(
        mut self,
        mut request: OutboundRequest,
        baseline: &ParsedResponse,
        task: Option<&TaskHandle>,
        on_attempt: &mut (impl FnMut(&Attempt, &[u8]) + Send),
    ) -> Result<Minimized, EditError> {
        let mut log = vec![];
        let result = self
            .reduce(&mut request, baseline, &mut log, task, on_attempt)
            .await;
        self.progress
            .send_modify(|p| p.stopped = Some(result.unwrap_or(Stop::InvalidRequest)));
        Ok(Minimized {
            raw: request.raw,
            log,
            stopped: result?,
        })
    }

    async fn reduce(
        &mut self,
        request: &mut OutboundRequest,
        baseline: &ParsedResponse,
        log: &mut Vec<Attempt>,
        task: Option<&TaskHandle>,
        on_attempt: &mut (impl FnMut(&Attempt, &[u8]) + Send),
    ) -> Result<Stop, EditError> {
        loop {
            if *self.cancel.borrow() || task.is_some_and(TaskHandle::is_cancelled) {
                return Ok(Stop::Cancelled);
            }
            if let Some(t) = task
                && t.checkpoint().await.is_err()
            {
                return Ok(Stop::Cancelled);
            }
            let mut candidates = collect_candidates(&request.raw)?;
            let mut changed = false;
            // Work backwards. An accepted deletion leaves preceding fields
            // in the same order. Refresh ranges for separators and length.
            let mut remaining = candidates.len();
            while remaining > 0 {
                if *self.cancel.borrow() || task.is_some_and(TaskHandle::is_cancelled) {
                    return Ok(Stop::Cancelled);
                }
                if let Some(t) = task
                    && t.checkpoint().await.is_err()
                {
                    return Ok(Stop::Cancelled);
                }
                if log.len() >= self.config.budget {
                    return Ok(Stop::Budget);
                }
                remaining -= 1;
                let (kind, name, range) = candidates[remaining].clone();
                let raw = inspector::splice(&request.raw, range, b"")?;
                let candidate = OutboundRequest {
                    raw: raw.clone(),
                    target: request.target.clone(),
                    options: request.options.clone(),
                    source: request.source,
                };
                self.progress.send_modify(|p| p.sent += 1);
                let outcome = tokio::select! {
                    biased;
                    _=self.cancel.changed()=>Outcome::Cancelled,
                    _=async {
                        match task {
                            Some(t) => t.cancelled().await,
                            None => std::future::pending().await,
                        }
                    }=>Outcome::Cancelled,
                    reply=self.sender.send(candidate)=>match reply{
                        Err(SendError::Cancelled)=>Outcome::Cancelled,
                        Err(err)=>Outcome::SendFailed(err.to_string()),
                        Ok(reply)=>match reply.parsed(){
                            None=>Outcome::InvalidResponse,
                            Some(res) if self.config.predicate.matches(baseline,&res)=>Outcome::Removed,
                            Some(_)=>Outcome::Different,
                        }
                    }
                };
                let removed = outcome == Outcome::Removed;
                let cancelled = outcome == Outcome::Cancelled;
                log.push(Attempt {
                    kind,
                    name,
                    outcome,
                });
                if removed {
                    request.raw = raw;
                    changed = true;
                    self.progress.send_modify(|p| p.removed += 1);
                }
                if let Some(attempt) = log.last() {
                    on_attempt(attempt, &request.raw);
                    if let Some(t) = task {
                        t.set_done(log.len() as u64);
                        t.set_detail(format!(
                            "{:?} {} ({} removed)",
                            attempt.kind,
                            attempt.name,
                            self.handle.progress().removed
                        ));
                    }
                }
                if cancelled {
                    return Ok(Stop::Cancelled);
                }
                if removed {
                    candidates = collect_candidates(&request.raw)?;
                    remaining = remaining.min(candidates.len());
                }
            }
            if !changed {
                return Ok(Stop::Complete);
            }
        }
    }
}

type Candidate = (FieldKind, String, std::ops::Range<usize>);
fn collect_candidates(raw: &[u8]) -> Result<Vec<Candidate>, EditError> {
    let fields = inspector::removable_fields(raw)?;
    let mut result = Vec::new();
    for field in fields {
        if field.kind == FieldKind::Header
            && ["host", "content-length", "transfer-encoding"]
                .iter()
                .any(|n| field.name.eq_ignore_ascii_case(n))
        {
            continue;
        }
        if let Some(range) = field.removal {
            result.push((field.kind, field.name, range));
        }
    }
    // Try individual parameters and cookies before metadata such as Content-Type.
    result.sort_by_key(|(kind, _, _)| *kind != FieldKind::Header);
    Ok(result)
}

#[cfg(test)]
mod tests;
