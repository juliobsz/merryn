//! Non-interactive `--smoke-launch` runs used by CI and the packaged-install
//! checks.
//!
//! A smoke launch opens the real shell window, waits for its first painted
//! frame, prints diagnostics to stderr, drives the app state through the
//! same calls the pages use and exits. Every printed line is checked by
//! `.github/workflows/ci.yml` or `packaging/verify-installed.sh`; lines
//! carry sizes, counts and states only, never captured targets or bytes.

mod browse;
pub(crate) mod capture;
mod inspect;
mod trust;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::*;
use workbench_core::ProjectState;

use crate::state::AppState;
use crate::state::trust::TrustSmoke;

/// Capture smoke run by a `--smoke-launch` with a project.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CaptureSmoke {
    /// Browse the stored history only.
    #[default]
    Off,
    /// `--smoke-capture`: record one complete exchange (M2.1).
    Exchange,
    /// `--smoke-interrupt`: Stop the listener mid-stream (M2.2).
    Interrupt,
    /// `--smoke-inspect`: inspect an explicitly selected local HTTPS host (M3.2).
    Inspect,
    ExternalBrowser(PathBuf),
    BrowserReopen,
}

/// What a smoke launch checks after the first frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SmokePlan {
    pub capture: CaptureSmoke,
    pub trust: TrustSmoke,
    /// History row (0 = newest) the browse smoke selects.
    pub row: usize,
}

impl Default for TrustSmoke {
    fn default() -> Self {
        Self::Off
    }
}

/// Polls `view` every few milliseconds until `done` holds or `limit` passes.
pub(crate) async fn wait_until(
    view: &WeakEntity<AppState>,
    cx: &mut AsyncApp,
    limit: Duration,
    done: impl Fn(&AppState) -> bool,
) -> bool {
    let start = Instant::now();
    loop {
        match view.read_with(cx, |this, _| done(this)) {
            Ok(true) => return true,
            Ok(false) if start.elapsed() < limit => {}
            _ => return false,
        }
        cx.background_executor()
            .timer(Duration::from_millis(2))
            .await;
    }
}


fn project_line(project: &ProjectState) -> String {
    match project {
        ProjectState::Open(info) => format!(
            "project=open id={} format=v{} path={}",
            info.id,
            info.format_version,
            info.path.display()
        ),
        ProjectState::Closed => "project=closed".to_string(),
        ProjectState::Busy(activity) => format!("project=busy ({activity})"),
    }
}

/// Prints the first-frame diagnostics, then runs `plan` on a foreground task
/// and quits through the normal close path (an open project is closed off
/// the UI thread first). Exits 1 if the startup project action or a check
/// failed.
pub fn start(plan: SmokePlan, window: &mut Window, cx: &mut App) {
    let scale = window.scale_factor();
    let viewport = window.viewport_size();
    let gpu = window.gpu_specs().map_or_else(
        || "unknown".to_string(),
        |g| format!("{} (software={})", g.device_name, g.is_software_emulated),
    );
    eprintln!(
        "workbench-desktop: window ready (os={}, arch={}, scale={scale:.2}, viewport={:.0}x{:.0}, gpu={gpu}, first_frame_painted=true)",
        std::env::consts::OS,
        std::env::consts::ARCH,
        viewport.width.as_f32(),
        viewport.height.as_f32(),
    );
    let view = AppState::global(cx).downgrade();
    // Quit from a foreground task rather than `cx.defer`: the first frame is
    // painted before Linux's event loop starts, and a foreground task runs
    // once the loop is active on every platform.
    cx.spawn(async move |cx| {
        let mut ticks = 0u32;
        while view
            .read_with(cx, |this, _| this.core.project_busy())
            .unwrap_or(false)
        {
            cx.background_executor()
                .timer(Duration::from_millis(5))
                .await;
            ticks += 1;
        }
        let Ok((project_line, status_line, failed)) = view.read_with(cx, |this, _| {
            let snapshot = this.core.snapshot();
            (
                project_line(&snapshot.project),
                snapshot.status_line,
                this.startup_failed,
            )
        }) else {
            return;
        };
        eprintln!("workbench-desktop: {project_line}");
        eprintln!("workbench-desktop: status: {status_line}");
        eprintln!("workbench-desktop: foreground ticks during startup project job: {ticks}");
        if failed {
            // A failed startup action leaves nothing open.
            std::process::exit(1);
        }
        let open = view
            .read_with(cx, |this, _| this.core.project_info().is_some())
            .unwrap_or(false);
        if open {
            let (lines, ok) = if plan.trust != TrustSmoke::Off {
                trust::smoke_trust(view.clone(), plan.trust.clone(), cx).await
            } else {
                match plan.capture.clone() {
                    CaptureSmoke::Exchange => capture::smoke_capture(view.clone(), cx).await,
                    CaptureSmoke::Interrupt => capture::smoke_interrupt(view.clone(), cx).await,
                    CaptureSmoke::Inspect => inspect::smoke_inspect(view.clone(), None, cx).await,
                    CaptureSmoke::ExternalBrowser(dir) => {
                        inspect::smoke_inspect(view.clone(), Some(dir), cx).await
                    }
                    CaptureSmoke::BrowserReopen => {
                        browse::smoke_browser_reopen(view.clone(), plan.row, cx).await
                    }
                    CaptureSmoke::Off => browse::smoke_browse(view.clone(), plan.row, cx).await,
                }
            };
            for line in lines {
                eprintln!("workbench-desktop: {line}");
            }
            if !ok {
                std::process::exit(1);
            }
        }
        let close_now = view
            .update(cx, |this, cx| this.request_quit(cx))
            .unwrap_or(true);
        if close_now {
            cx.update(|cx| cx.quit());
        }
    })
    .detach();
}

