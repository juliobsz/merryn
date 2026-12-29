//! Request Minimizer state: runs `workbench_core::tools::minimizer` against
//! the active Replay session through [`AppState::spawn_task`] and
//! [`AppState::tool_sender`], streaming live attempts and the reduced request.

use std::sync::{Arc, Mutex};

use gpui_kit::*;
use workbench_core::net::{OutboundRequest, ParsedResponse, RequestSource, SendOptions};
use workbench_core::tasks::{TaskId, TaskKind, TaskState};
use workbench_core::tools::minimizer::{Attempt, Config, Minimizer, Outcome, Stop};

use super::replay::{SendOutcome, SendSettings, editor_text, prepare_request, resolve_target};
use super::{AppState, ToastLevel};

pub(crate) const MAX_BUDGET: usize = 1000;

/// Shared progress, attempts and latest reduced request of one minimizer run.
#[derive(Clone, Debug, Default)]
pub(crate) struct MinimizerRun {
    pub(crate) session_id: String,
    pub(crate) original_len: usize,
    pub(crate) reduced_raw: Vec<u8>,
    pub(crate) log: Vec<Attempt>,
    pub(crate) budget: usize,
    pub(crate) sent: usize,
    pub(crate) removed: usize,
    pub(crate) baseline_status: Option<u16>,
    pub(crate) baseline_body_len: Option<usize>,
    pub(crate) capturing_baseline: bool,
    pub(crate) finished: bool,
    pub(crate) stopped: Option<Stop>,
    pub(crate) error: Option<String>,
}

/// Per-project minimizer state, reset when the project changes.
#[derive(Default)]
pub(crate) struct MinimizerState {
    pub(crate) task_id: Option<TaskId>,
    pub(crate) run: Option<Arc<Mutex<MinimizerRun>>>,
}

impl MinimizerState {
    pub(crate) fn snapshot(&self) -> Option<MinimizerRun> {
        self.run
            .as_ref()
            .map(|r| r.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }
}

impl AppState {
    /// Baseline status and body byte length from the session's shown Replay send, if any.
    pub(crate) fn minimizer_baseline_info(&self, session_id: &str) -> Option<(u16, usize)> {
        let (_, entry) = self.replay.shown_entry(session_id)?;
        let SendOutcome::Response { raw, .. } = &entry.outcome else {
            return None;
        };
        let parsed = ParsedResponse::parse(raw).ok()?;
        Some((parsed.status, parsed.body.len()))
    }

    pub(crate) fn minimizer_task_state(&self) -> Option<TaskState> {
        let id = self.tools.minimizer.task_id?;
        self.task_list()
            .into_iter()
            .find(|t| t.id == id)
            .map(|t| t.state)
    }

    pub(crate) fn minimizer_start(
        &mut self,
        session_id: &str,
        config: Config,
        cx: &mut Context<Self>,
    ) -> Result<TaskId, String> {
        if config.budget == 0 || config.budget > MAX_BUDGET {
            return Err(format!(
                "Request budget must be between 1 and {MAX_BUDGET}."
            ));
        }
        let Some(sender) = self.tool_sender() else {
            return Err("Open a project first to run the request minimizer.".into());
        };
        let session = self
            .replay
            .session(session_id)
            .ok_or_else(|| "No active Replay session to minimize.".to_string())?
            .clone();

        // Substitute active environment variables across target and request.
        let mut missing = Vec::new();
        let mut sub = |text: &str| {
            let res = self.environment.substitute(text.as_bytes());
            for u in res.unknown {
                if !missing.contains(&u.name) {
                    missing.push(u.name);
                }
            }
            String::from_utf8_lossy(&res.bytes).into_owned()
        };
        let host = sub(&session.target.host);
        let port = sub(&session.target.port);
        let sni = sub(&session.target.sni);
        let request_text = sub(&session.request);
        if !missing.is_empty() {
            let list = missing
                .iter()
                .map(|n| format!("{{{{{n}}}}}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "Cannot minimize while variables are undefined: {list}."
            ));
        }

        let target = resolve_target(session.target.tls, &host, &port, &sni)?;
        let wire = prepare_request(
            request_text.as_bytes(),
            SendSettings {
                raw: false,
                ..session.settings
            },
            &target,
        )?;
        let existing_baseline =
            self.replay
                .shown_entry(session_id)
                .and_then(|(_, entry)| match &entry.outcome {
                    SendOutcome::Response { raw, .. } => ParsedResponse::parse(raw).ok(),
                    SendOutcome::Failed { .. } => None,
                });

        if let Some(prev) = self.tools.minimizer.task_id {
            self.cancel_task(prev, cx);
        }

        let outbound = OutboundRequest {
            target,
            raw: wire.clone(),
            source: RequestSource::Replay,
            options: SendOptions::default(),
        };
        let run = Arc::new(Mutex::new(MinimizerRun {
            session_id: session.id.clone(),
            original_len: wire.len(),
            reduced_raw: wire,
            log: Vec::new(),
            budget: config.budget,
            sent: 0,
            removed: 0,
            baseline_status: existing_baseline.as_ref().map(|b| b.status),
            baseline_body_len: existing_baseline.as_ref().map(|b| b.body.len()),
            capturing_baseline: existing_baseline.is_none(),
            finished: false,
            stopped: None,
            error: None,
        }));
        self.tools.minimizer.run = Some(run.clone());

        let title = format!("Minimize {}", session.name);
        let budget = config.budget as u64;
        let id = self.spawn_task(
            TaskKind::Minimizer,
            title,
            Some(budget),
            move |task| async move {
                let baseline = match existing_baseline {
                    Some(b) => b,
                    None => {
                        task.set_detail("Capturing baseline response…");
                        let reply = tokio::select! {
                            biased;
                            _ = task.cancelled() => {
                                let mut g = run.lock().unwrap_or_else(|e| e.into_inner());
                                g.capturing_baseline = false;
                                g.finished = true;
                                g.stopped = Some(Stop::Cancelled);
                                task.finish(Ok(()));
                                return;
                            }
                            res = sender.send(outbound.clone()) => res,
                        };
                        match reply {
                            Ok(resp) => match resp.parsed() {
                                Some(parsed) => {
                                    let mut g = run.lock().unwrap_or_else(|e| e.into_inner());
                                    g.baseline_status = Some(parsed.status);
                                    g.baseline_body_len = Some(parsed.body.len());
                                    g.capturing_baseline = false;
                                    parsed
                                }
                                None => {
                                    let msg = "Baseline response could not be parsed.".to_string();
                                    let mut g = run.lock().unwrap_or_else(|e| e.into_inner());
                                    g.capturing_baseline = false;
                                    g.finished = true;
                                    g.error = Some(msg.clone());
                                    task.finish(Err(msg));
                                    return;
                                }
                            },
                            Err(err) => {
                                let msg = format!("Baseline send failed: {err}");
                                let mut g = run.lock().unwrap_or_else(|e| e.into_inner());
                                g.capturing_baseline = false;
                                g.finished = true;
                                g.error = Some(msg.clone());
                                task.finish(Err(msg));
                                return;
                            }
                        }
                    }
                };

                let job = Minimizer::new(sender, config);
                let result = job
                    .run_with_task(outbound, &baseline, &task, |attempt, current_raw| {
                        let mut g = run.lock().unwrap_or_else(|e| e.into_inner());
                        g.log.push(attempt.clone());
                        g.sent = g.log.len();
                        if attempt.outcome == Outcome::Removed {
                            g.removed += 1;
                            g.reduced_raw = current_raw.to_vec();
                        }
                    })
                    .await;

                match result {
                    Ok(minimized) => {
                        let mut g = run.lock().unwrap_or_else(|e| e.into_inner());
                        g.reduced_raw = minimized.raw;
                        g.log = minimized.log;
                        g.sent = g.log.len();
                        g.removed = g
                            .log
                            .iter()
                            .filter(|a| a.outcome == Outcome::Removed)
                            .count();
                        g.stopped = Some(minimized.stopped);
                        g.finished = true;
                        task.finish(Ok(()));
                    }
                    Err(err) => {
                        let msg = format!("Could not minimize request: {err}");
                        let mut g = run.lock().unwrap_or_else(|e| e.into_inner());
                        g.finished = true;
                        g.stopped = Some(Stop::InvalidRequest);
                        g.error = Some(msg.clone());
                        task.finish(Err(msg));
                    }
                }
            },
            cx,
        );
        self.tools.minimizer.task_id = Some(id);
        cx.notify();
        Ok(id)
    }

    pub(crate) fn minimizer_pause(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.tools.minimizer.task_id {
            self.pause_task(id, cx);
        }
    }

    pub(crate) fn minimizer_resume(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.tools.minimizer.task_id {
            self.resume_task(id, cx);
        }
    }

    pub(crate) fn minimizer_cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.tools.minimizer.task_id {
            self.cancel_task(id, cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn minimizer_reset(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.tools.minimizer.task_id.take() {
            self.cancel_task(id, cx);
        }
        self.tools.minimizer.run = None;
        cx.notify();
    }

    /// Replaces the Replay session's request text with the reduced request.
    pub(crate) fn minimizer_apply(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(run) = self.tools.minimizer.snapshot() else {
            return Err("No minimized request to apply.".into());
        };
        if run.reduced_raw.is_empty() {
            return Err("Minimized request is empty.".into());
        }
        if self.replay.session(&run.session_id).is_none() {
            return Err("The Replay session no longer exists.".into());
        }
        let text = editor_text(&String::from_utf8_lossy(&run.reduced_raw));
        self.replay_replace_request(&run.session_id, text, cx);
        self.toast(
            ToastLevel::Success,
            format!(
                "Applied minimized request ({} fields removed).",
                run.removed
            ),
            cx,
        );
        Ok(())
    }
}
