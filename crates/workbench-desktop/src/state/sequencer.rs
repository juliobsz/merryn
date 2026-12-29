//! Sequencer state: manual/imported token analysis and live token capture
//! through [`AppState::spawn_task`] and [`AppState::tool_sender`].

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gpui_kit::*;
use workbench_core::net::{OutboundRequest, RequestSource, SendOptions};
use workbench_core::tasks::{TaskId, TaskKind, TaskState};
use workbench_core::tools::sequencer::{
    self, Analysis, Config, Extraction, MAX_CONCURRENCY, MAX_DELAY_MS, MAX_SAMPLE_BYTES,
    MAX_TOKENS, Representation,
};

use super::replay::{SendSettings, prepare_request, resolve_target};
use super::{AppState, ToastLevel};
use crate::widgets::target_bar::TargetSpec;

/// Shared progress and token buffer updated by the background capture task.
#[derive(Clone, Debug, Default)]
pub(crate) struct LiveCapture {
    pub(crate) tokens: Vec<String>,
    pub(crate) requested: usize,
    pub(crate) completed: usize,
    pub(crate) finished: bool,
    pub(crate) cancelled: bool,
    pub(crate) error: Option<String>,
}

/// What a live capture run needs from the UI.
#[derive(Clone, Debug)]
pub(crate) struct CaptureRequest {
    pub(crate) target: TargetSpec,
    pub(crate) request: String,
    pub(crate) extraction: Extraction,
    pub(crate) count: usize,
    pub(crate) concurrency: usize,
    pub(crate) delay_ms: u64,
    pub(crate) representation: Representation,
}

/// Per-project state, replaced by the default when the project changes.
#[derive(Default)]
pub(crate) struct SequencerState {
    pub(crate) tokens: Vec<String>,
    pub(crate) representation: Representation,
    pub(crate) analysis: Option<Analysis>,
    pub(crate) analyzing: bool,
    pub(crate) error: Option<String>,
    pub(crate) imported_revision: u64,
    pub(crate) imported_text: Option<String>,
    pub(crate) capture_task: Option<TaskId>,
    pub(crate) live: Option<Arc<Mutex<LiveCapture>>>,
    pub(crate) live_auto_analyzed: bool,
    analyze_task: Option<Task<()>>,
    import_picking: bool,
}

impl SequencerState {
    pub(crate) fn live_snapshot(&self) -> Option<LiveCapture> {
        self.live
            .as_ref()
            .map(|buf| buf.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }
}

/// Splits pasted or imported text into non-empty tokens (one per line).
pub(crate) fn parse_token_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

impl AppState {
    /// Loads stored state after a project opens.
    pub(crate) fn load_sequencer(&mut self, _cx: &mut Context<Self>) {}

    /// Runs statistical analysis on `tokens` on the background executor.
    pub(crate) fn sequencer_analyze(
        &mut self,
        tokens: Vec<String>,
        representation: Representation,
        cx: &mut Context<Self>,
    ) {
        self.tools.sequencer.tokens = tokens.clone();
        self.tools.sequencer.representation = representation;
        self.tools.sequencer.error = None;
        if tokens.is_empty() {
            self.tools.sequencer.analysis = None;
            self.tools.sequencer.analyzing = false;
            self.tools.sequencer.error = Some("Enter or capture at least one token first.".into());
            cx.notify();
            return;
        }
        self.tools.sequencer.analyzing = true;
        cx.notify();
        let job = cx
            .background_executor()
            .spawn(async move { sequencer::analyze(&tokens, representation) });
        self.tools.sequencer.analyze_task = Some(cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                this.tools.sequencer.analyzing = false;
                match result {
                    Ok(analysis) => {
                        this.tools.sequencer.analysis = Some(analysis);
                        this.tools.sequencer.error = None;
                    }
                    Err(err) => {
                        this.tools.sequencer.analysis = None;
                        this.tools.sequencer.error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        }));
    }

    /// Prompts for a token file (one token per line) and imports it.
    pub(crate) fn sequencer_prompt_import(&mut self, cx: &mut Context<Self>) {
        if self.tools.sequencer.import_picking {
            return;
        }
        self.tools.sequencer.import_picking = true;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import tokens (one per line)".into()),
        });
        cx.spawn(async move |this, cx| {
            let choice = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.tools.sequencer.import_picking = false;
                if let Ok(Ok(Some(paths))) = choice
                    && let Some(path) = paths.into_iter().next()
                {
                    this.sequencer_import_file(path, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Imports newline-separated tokens from `path` on the background executor.
    pub(crate) fn sequencer_import_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let representation = self.tools.sequencer.representation;
        let job = cx.background_executor().spawn(async move {
            let bytes = std::fs::read(&path).map_err(|e| format!("Could not read file: {e}"))?;
            if bytes.len() > MAX_SAMPLE_BYTES {
                return Err(format!(
                    "File exceeds the {} MB token import limit.",
                    MAX_SAMPLE_BYTES / (1024 * 1024)
                ));
            }
            let text = String::from_utf8(bytes)
                .map_err(|_| "Token file must be valid UTF-8.".to_string())?;
            let tokens = parse_token_lines(&text);
            if tokens.is_empty() {
                return Err("Token file contains no non-empty lines.".into());
            }
            if tokens.len() > MAX_TOKENS {
                return Err(format!("Token file exceeds the {MAX_TOKENS} token limit."));
            }
            Ok::<_, String>((text, tokens))
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok((text, tokens)) => {
                    let count = tokens.len();
                    this.tools.sequencer.imported_text = Some(text);
                    this.tools.sequencer.imported_revision += 1;
                    this.toast(ToastLevel::Success, format!("Imported {count} tokens."), cx);
                    this.sequencer_analyze(tokens, representation, cx);
                }
                Err(err) => {
                    this.tools.sequencer.error = Some(err.clone());
                    this.toast(ToastLevel::Error, err, cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Starts live token capture via [`AppState::spawn_task`] and [`AppState::tool_sender`].
    pub(crate) fn sequencer_start_capture(
        &mut self,
        req: CaptureRequest,
        cx: &mut Context<Self>,
    ) -> Result<TaskId, String> {
        let Some(sender) = self.tool_sender() else {
            let msg = "Open a project first to run live token capture.".to_string();
            self.tools.sequencer.error = Some(msg.clone());
            cx.notify();
            return Err(msg);
        };
        if !(1..=MAX_TOKENS).contains(&req.count) {
            let msg = format!("Token count must be between 1 and {MAX_TOKENS}.");
            self.tools.sequencer.error = Some(msg.clone());
            cx.notify();
            return Err(msg);
        }
        if !(1..=MAX_CONCURRENCY).contains(&req.concurrency) {
            let msg = format!("Concurrency must be between 1 and {MAX_CONCURRENCY}.");
            self.tools.sequencer.error = Some(msg.clone());
            cx.notify();
            return Err(msg);
        }
        if req.delay_ms > MAX_DELAY_MS {
            let msg = format!("Delay must be between 0 and {MAX_DELAY_MS} ms.");
            self.tools.sequencer.error = Some(msg.clone());
            cx.notify();
            return Err(msg);
        }
        let target = resolve_target(
            req.target.tls,
            &req.target.host,
            &req.target.port,
            &req.target.sni,
        )
        .inspect_err(|e| {
            self.tools.sequencer.error = Some(e.clone());
            cx.notify();
        })?;
        let raw = prepare_request(req.request.as_bytes(), SendSettings::default(), &target)
            .inspect_err(|e| {
                self.tools.sequencer.error = Some(e.clone());
                cx.notify();
            })?;
        // Cancel any previous capture still running.
        if let Some(prev) = self.tools.sequencer.capture_task {
            self.cancel_task(prev, cx);
        }

        let outbound = OutboundRequest {
            target: target.clone(),
            raw,
            source: RequestSource::Sequencer,
            options: SendOptions::default(),
        };
        let config = Config {
            extraction: req.extraction,
            count: req.count,
            concurrency: req.concurrency,
            delay_ms: req.delay_ms,
        };
        let buffer = Arc::new(Mutex::new(LiveCapture {
            tokens: Vec::with_capacity(req.count.min(4096)),
            requested: req.count,
            completed: 0,
            finished: false,
            cancelled: false,
            error: None,
        }));
        self.tools.sequencer.live = Some(buffer.clone());
        self.tools.sequencer.live_auto_analyzed = false;
        self.tools.sequencer.representation = req.representation;
        self.tools.sequencer.error = None;

        let title = format!("Sequencer: {} ({} tokens)", target.host, req.count);
        let id = self.spawn_task(
            TaskKind::Sequencer,
            title,
            Some(req.count as u64),
            move |task| async move {
                let sample = sequencer::collect_with_task(
                    sender,
                    outbound,
                    config,
                    &task,
                    |token, progress| {
                        let mut guard = buffer.lock().unwrap_or_else(|e| e.into_inner());
                        guard.tokens.push(token.to_string());
                        guard.completed = progress.completed;
                    },
                )
                .await;
                let err = sample.error.map(|e| e.to_string());
                {
                    let mut guard = buffer.lock().unwrap_or_else(|e| e.into_inner());
                    guard.tokens = sample.tokens;
                    guard.completed = sample.progress.completed;
                    guard.finished = true;
                    guard.cancelled = sample.progress.cancelled;
                    guard.error = err.clone();
                }
                task.finish(match err {
                    Some(e) => Err(e),
                    None => Ok(()),
                });
            },
            cx,
        );
        self.tools.sequencer.capture_task = Some(id);
        cx.notify();
        Ok(id)
    }

    /// Returns the live capture task state if one was started.
    pub(crate) fn sequencer_capture_state(&self) -> Option<TaskState> {
        let id = self.tools.sequencer.capture_task?;
        self.task_list()
            .into_iter()
            .find(|t| t.id == id)
            .map(|t| t.state)
    }

    pub(crate) fn sequencer_pause_capture(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.tools.sequencer.capture_task {
            self.pause_task(id, cx);
        }
    }

    pub(crate) fn sequencer_resume_capture(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.tools.sequencer.capture_task {
            self.resume_task(id, cx);
        }
    }

    pub(crate) fn sequencer_cancel_capture(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.tools.sequencer.capture_task {
            self.cancel_task(id, cx);
        }
    }

    /// Analyzes the tokens captured so far (or after completion).
    pub(crate) fn sequencer_analyze_live(
        &mut self,
        representation: Representation,
        cx: &mut Context<Self>,
    ) {
        let Some(live) = self.tools.sequencer.live_snapshot() else {
            return;
        };
        if !live.tokens.is_empty() {
            self.sequencer_analyze(live.tokens, representation, cx);
        } else if let Some(err) = live.error {
            self.tools.sequencer.error = Some(err);
            cx.notify();
        }
    }

    /// Automatically runs analysis once a live capture completes with tokens.
    pub(crate) fn sequencer_maybe_auto_analyze(&mut self, cx: &mut Context<Self>) {
        if self.tools.sequencer.live_auto_analyzed {
            return;
        }
        let Some(live) = self.tools.sequencer.live_snapshot() else {
            return;
        };
        if !live.finished {
            return;
        }
        self.tools.sequencer.live_auto_analyzed = true;
        if let Some(err) = &live.error {
            self.tools.sequencer.error = Some(err.clone());
        }
        if !live.tokens.is_empty() {
            let repr = self.tools.sequencer.representation;
            self.sequencer_analyze(live.tokens, repr, cx);
        } else {
            cx.notify();
        }
    }

    pub(crate) fn sequencer_clear(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.tools.sequencer.capture_task.take() {
            self.cancel_task(id, cx);
        }
        self.tools.sequencer = SequencerState::default();
        cx.notify();
    }
}
