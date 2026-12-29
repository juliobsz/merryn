//! Active scanner task state and request dispatch.

use std::sync::{Arc, Mutex};

use gpui_kit::Context;
use url::Url;
use workbench_core::{
    net::{OutboundRequest, RequestSource, SendOptions, Target},
    tasks::{TaskId, TaskKind},
    tools::active::{
        ActiveFinding, CheckKind, InsertionPoint, ResponseObservation, decode_response, evaluate,
        mutate_request, normalize_request,
    },
};

use super::AppState;

/// A live active-scan run. The task worker updates this value while the page
/// observes AppState task notifications and renders the latest snapshot.
pub(crate) struct ActiveRun {
    pub payloads: Vec<String>,
    pub completed: usize,
    pub findings: Vec<ActiveFinding>,
    pub error: Option<String>,
    pub cancelled: bool,
    pub baseline: Option<ResponseObservation>,
    pub task_id: Option<TaskId>,
}

impl ActiveRun {
    fn new(payloads: Vec<String>) -> Self {
        Self {
            payloads,
            completed: 0,
            findings: Vec::new(),
            error: None,
            cancelled: false,
            baseline: None,
            task_id: None,
        }
    }
}

/// Per-project state, replaced by the default when the project changes.
#[derive(Default)]
pub(crate) struct ActiveScanState {
    pub(crate) run: Option<Arc<Mutex<ActiveRun>>>,
}

impl ActiveScanState {
    pub(crate) fn snapshot(run: &Arc<Mutex<ActiveRun>>) -> ActiveRunSnapshot {
        let run = run.lock().unwrap_or_else(|e| e.into_inner());
        ActiveRunSnapshot {
            total: run.payloads.len(),
            completed: run.completed,
            findings: run.findings.clone(),
            error: run.error.clone(),
            cancelled: run.cancelled,
            task_id: run.task_id,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ActiveRunSnapshot {
    pub total: usize,
    pub completed: usize,
    pub findings: Vec<ActiveFinding>,
    pub error: Option<String>,
    pub cancelled: bool,
    pub task_id: Option<TaskId>,
}

impl AppState {
    /// Loads stored state after a project opens.
    pub(crate) fn load_active_scan(&mut self, _cx: &mut Context<Self>) {
        self.tools.active_scan = ActiveScanState::default();
    }

    /// Starts a bounded active scan against the configured sender.
    pub(crate) fn start_active_scan(
        &mut self,
        raw_request: String,
        url: String,
        point: InsertionPoint,
        payloads: Vec<String>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if let InsertionPoint::QueryParameter(name) | InsertionPoint::Header(name) = &point
            && (name.trim().is_empty() || name.contains(['\r', '\n']))
        {
            return Err("Enter a nonempty parameter or header name on one line.".into());
        }
        if payloads.is_empty() {
            return Err("Add at least one payload.".into());
        }
        if self.tools.active_scan.run.as_ref().is_some_and(|run| {
            let run = run.lock().unwrap_or_else(|e| e.into_inner());
            run.task_id.is_some()
                && run.completed < run.payloads.len()
                && !run.cancelled
                && run.error.is_none()
        }) {
            return Err("An active scan is already running.".into());
        }
        let request = normalize_request(&raw_request)?;
        let parsed_url = Url::parse(&url).map_err(|e| format!("Invalid target URL: {e}"))?;
        let host = parsed_url
            .host_str()
            .ok_or_else(|| "The target URL needs a host.".to_string())?;
        let target = Target::new(
            host,
            parsed_url
                .port_or_known_default()
                .ok_or_else(|| "The target URL needs a port.".to_string())?,
            parsed_url.scheme() == "https",
        );
        let Some(sender) = self.tool_sender() else {
            return Err("Open a project before starting an active scan.".into());
        };
        let payloads = payloads
            .into_iter()
            .filter(|payload| !payload.is_empty())
            .take(1_000)
            .collect::<Vec<_>>();
        if payloads.is_empty() {
            return Err("Add at least one non-empty payload.".into());
        }
        let run = Arc::new(Mutex::new(ActiveRun::new(payloads.clone())));
        let shared = run.clone();
        let baseline_request = request.clone();
        let task_id = self.spawn_task(
            TaskKind::ActiveScan,
            "Active scanner",
            Some(payloads.len() as u64),
            move |handle| async move {
                let result = async {
                    if handle.checkpoint().await.is_err() {
                        shared.lock().unwrap_or_else(|e| e.into_inner()).cancelled = true;
                        return Ok::<(), String>(());
                    }
                    handle.set_detail("Sending baseline request");
                    // Cancellation stops waiting and prevents any further requests.
                    // An already dispatched transport operation can still finish.
                    let baseline = tokio::select! {
                        biased;
                        _ = handle.cancelled() => {
                            shared.lock().unwrap_or_else(|e| e.into_inner()).cancelled = true;
                            return Ok::<(), String>(());
                        }
                        response = sender.send(OutboundRequest {
                            target: target.clone(),
                            raw: baseline_request.to_bytes(),
                            source: RequestSource::Scanner,
                            options: SendOptions::default(),
                        }) => response.map_err(|e| e.to_string())?,
                    };
                    let baseline = baseline
                        .parsed()
                        .ok_or_else(|| "The baseline response could not be parsed.".to_string())?;
                    let baseline = decode_response(&baseline);
                    let baseline = ResponseObservation::from_response(&baseline);
                    shared.lock().unwrap_or_else(|e| e.into_inner()).baseline = Some(baseline);
                    for (index, payload) in payloads.iter().enumerate() {
                        if handle.checkpoint().await.is_err() {
                            shared.lock().unwrap_or_else(|e| e.into_inner()).cancelled = true;
                            return Ok::<(), String>(());
                        }
                        handle.set_detail(format!(
                            "Testing payload {} of {}",
                            index + 1,
                            payloads.len()
                        ));
                        let mutated = mutate_request(&request, &point, payload);
                        let response = tokio::select! {
                            biased;
                            _ = handle.cancelled() => {
                                shared.lock().unwrap_or_else(|e| e.into_inner()).cancelled = true;
                                return Ok::<(), String>(());
                            }
                            response = sender.send(OutboundRequest {
                                target: target.clone(),
                                raw: mutated.to_bytes(),
                                source: RequestSource::Scanner,
                                options: SendOptions::default(),
                            }) => response.map_err(|e| e.to_string())?,
                        };
                        let parsed = response
                            .parsed()
                            .ok_or_else(|| "A scan response could not be parsed.".to_string())?;
                        let parsed = decode_response(&parsed);
                        let findings = evaluate(baseline, &parsed, payload, &CheckKind::ALL);
                        let mut run = shared.lock().unwrap_or_else(|e| e.into_inner());
                        run.findings.extend(findings);
                        run.completed = index + 1;
                        handle.set_done(run.completed as u64);
                    }
                    Ok::<(), String>(())
                }
                .await;
                if let Err(error) = &result {
                    shared.lock().unwrap_or_else(|e| e.into_inner()).error = Some(error.clone());
                }
                handle.finish(result);
            },
            cx,
        );
        run.lock().unwrap_or_else(|e| e.into_inner()).task_id = Some(task_id);
        self.tools.active_scan.run = Some(run);
        cx.notify();
        Ok(())
    }

    pub(crate) fn active_scan_cancel(&mut self, cx: &mut Context<Self>) {
        let task_id = self
            .tools
            .active_scan
            .run
            .as_ref()
            .and_then(|run| run.lock().unwrap_or_else(|e| e.into_inner()).task_id);
        if let Some(task_id) = task_id {
            self.cancel_task(task_id, cx);
        }
    }
}
