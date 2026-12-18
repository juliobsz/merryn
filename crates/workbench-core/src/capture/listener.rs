//! Listener lifecycle on the shared engine: bind, accept, drain, cancel and
//! per-listener finalization.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinHandle};

use super::http1::{self, DrainOutcome, ServerContext};
use super::writer::{ListenerScope, sweep_finish};
use super::{CaptureConfig, CaptureError, CaptureStopReport, InspectionConfigError, StopCause};
use crate::engine::events::EngineEvent;
use crate::engine::{EngineCore, ListenerInfo};

/// How long cancelled tasks get to unwind after the drain period expired.
const CANCEL_GRACE: Duration = Duration::from_secs(2);

/// Every task a listener spawns, so a stop can cancel them all.
#[derive(Default)]
pub(crate) struct TaskRegistry {
    handles: Mutex<Vec<AbortHandle>>,
}

impl TaskRegistry {
    pub(crate) fn register(&self, handle: AbortHandle) {
        let mut handles = self.handles.lock().unwrap_or_else(|p| p.into_inner());
        if handles.len() >= 64 {
            handles.retain(|h| !h.is_finished());
        }
        handles.push(handle);
    }

    pub(crate) fn abort_all(&self) {
        for handle in self
            .handles
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
        {
            handle.abort();
        }
    }
}

/// A running listener as the engine tracks it.
pub(crate) struct ListenerEntry {
    pub(crate) info: ListenerInfo,
    shutdown_tx: watch::Sender<bool>,
    scope: Arc<ListenerScope>,
    accept: Option<JoinHandle<DrainOutcome>>,
    drain_timeout: Duration,
}

fn validate(config: &CaptureConfig) -> Result<(), CaptureError> {
    config.validate()
}

/// Binds and starts serving one listener.
pub(crate) async fn start(
    core: Arc<EngineCore>,
    config: CaptureConfig,
) -> Result<ListenerInfo, CaptureError> {
    if core.is_stopped() {
        return Err(CaptureError::NoOpenProject);
    }
    validate(&config)?;
    if core.health.is_failed() {
        return Err(CaptureError::RuntimeInit {
            source: std::io::Error::other(
                "project storage failed; close and reopen the project before capturing again",
            ),
        });
    }
    if !config.inspect.is_empty() {
        core.mitm()
            .map_err(|reason| CaptureError::InspectionCaUnavailable { reason })?;
    }
    let writer = core.writer().ok_or(CaptureError::NoOpenProject)?;
    let listener = TcpListener::bind(config.bind_addr)
        .await
        .map_err(|source| CaptureError::BindFailed {
            addr: config.bind_addr,
            kind: source.kind(),
            source,
        })?;
    let bind_addr = listener
        .local_addr()
        .map_err(|source| CaptureError::BindFailed {
            addr: config.bind_addr,
            kind: source.kind(),
            source,
        })?;
    for target in &config.inspect {
        if target.upstream_addr() == bind_addr {
            return Err(CaptureError::Inspection(
                InspectionConfigError::InvalidUpstream {
                    input: target.upstream_addr().to_string(),
                    reason: "the upstream origin cannot be the capture listener itself"
                        .to_string(),
                },
            ));
        }
    }

    let listener_id = core.next_listener_id();
    let scope = ListenerScope::new(listener_id);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    // A storage failure stops every listener's admission.
    let mut failed_rx = core.health.watch_failed();
    let forward_tx = shutdown_tx.clone();
    core.runtime.spawn(async move {
        loop {
            if *failed_rx.borrow_and_update() {
                forward_tx.send_replace(true);
                return;
            }
            tokio::select! {
                changed = failed_rx.changed() => if changed.is_err() { return },
                () = forward_tx.closed() => return,
            }
        }
    });

    let (drain_guard, drain_rx) = mpsc::channel::<()>(1);
    let tasks = Arc::new(TaskRegistry::default());
    let info = ListenerInfo {
        listener_id,
        bind_addr,
        invisible: config.invisible,
        inspected_hosts: config
            .inspect
            .iter()
            .map(super::InspectionTarget::authority)
            .collect(),
        failed: false,
    };
    let ctx = Arc::new(ServerContext {
        listener_id,
        listener_addr: bind_addr,
        invisible: config.invisible,
        writer: writer.with_scope(Arc::clone(&scope)),
        shutdown_rx,
        drain_guard,
        tasks: Arc::clone(&tasks),
        engine: Arc::clone(&core),
        overrides: Arc::new(config.inspect.clone()),
    });
    let accept = core.runtime.spawn(http1::run_accept_loop(
        listener,
        ctx,
        config.drain_timeout,
        drain_rx,
        tasks,
    ));
    core.listeners
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(
            listener_id,
            ListenerEntry {
                info: info.clone(),
                shutdown_tx,
                scope,
                accept: Some(accept),
                drain_timeout: config.drain_timeout,
            },
        );
    core.events.push(EngineEvent::ListenerStarted {
        listener_id,
        bind_addr,
    });
    Ok(info)
}

/// Stops one listener; `None` if it is not running.
pub(crate) async fn stop(
    core: &Arc<EngineCore>,
    listener_id: u64,
    cause: StopCause,
) -> Option<CaptureStopReport> {
    let mut entry = core
        .listeners
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&listener_id)?;
    entry.scope.set_stop_cause(cause);
    entry.shutdown_tx.send_replace(true);
    let drain = match entry.accept.take() {
        Some(handle) => handle.await.unwrap_or(DrainOutcome {
            clean: false,
            cancelled_connections: 0,
        }),
        None => DrainOutcome {
            clean: true,
            cancelled_connections: 0,
        },
    };
    let failed = core.health.is_failed();
    let finish = sweep_finish(
        failed,
        cause,
        entry.scope.is_cancelled(),
        http1::now_ms(),
    );
    let mut write_error = core.health.first_error();
    let finalized = match core.writer() {
        Some(writer) => match writer.finalize_owner(listener_id, finish).await {
            Ok(report) => report,
            Err(err) => {
                let message = format!(
                    "Could not record the final state of unfinished exchanges: {err}. \
                     They will be marked interrupted when the project is next opened."
                );
                write_error = Some(match write_error {
                    Some(first) => format!("{first} {message}"),
                    None => message,
                });
                Default::default()
            }
        },
        None => Default::default(),
    };
    core.events.push(EngineEvent::ListenerStopped {
        listener_id,
        bind_addr: entry.info.bind_addr,
    });
    Some(CaptureStopReport {
        session_id: listener_id,
        bind_addr: entry.info.bind_addr,
        cause,
        drained_cleanly: drain.clean && !failed,
        cancelled_connections: drain.cancelled_connections,
        drain_timeout: entry.drain_timeout,
        write_error,
        finalized,
        peak_queued_bytes: core.health.peak_queued_bytes(),
    })
}

/// Waits (bounded) until every task holding a drain guard has ended;
/// returns whether they all did.
pub(crate) async fn await_cancelled(drain_rx: &mut mpsc::Receiver<()>) -> bool {
    tokio::time::timeout(CANCEL_GRACE, async {
        while drain_rx.recv().await.is_some() {}
    })
    .await
    .is_ok()
}
