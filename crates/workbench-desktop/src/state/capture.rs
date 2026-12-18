//! Capture listener start/stop, committed capture events and live history
//! refresh. This is the only place the desktop calls the core's capture API.

#[cfg(test)]
use std::time::Duration;

use gpui_kit::*;
use workbench_core::browse::{self, LiveRefreshRequest};
use workbench_core::{CaptureConfig, ExchangeId, ListenerState};

use super::history::run_read;
use super::{AppState, ToastLevel};

impl AppState {
    /// Parses the listener address and the HTTPS inspection selection, then
    /// starts the capture listener off the UI thread. An invalid selection
    /// refuses the start.
    pub fn start_capture(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested || self.inspect_resolving {
            return;
        }
        match CaptureConfig::parse_loopback(&self.listener_addr_input) {
            Ok(config) => self.start_capture_with_selection(config, cx),
            Err(err) => {
                self.core.record_listener_error(&err);
                self.refresh(cx);
            }
        }
    }

    /// Starts the capture listener with an explicit [`CaptureConfig`].
    pub fn start_capture_with(&mut self, config: CaptureConfig, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        let job = self.core.begin_start_capture(config);
        self.refresh(cx);
        let Ok(job) = job else {
            return;
        };
        let work = cx.background_executor().spawn(async move { job.run() });
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                let result = this.core.finish_start_capture(outcome);
                if let Ok(info) = &result {
                    this.listener_addr_input = info.bind_addr.to_string();
                    this.start_capture_watcher(cx);
                }
                this.refresh(cx);
                match result {
                    Ok(info) => this.toast(
                        ToastLevel::Success,
                        format!("Proxy listening on http://{}", info.bind_addr),
                        cx,
                    ),
                    Err(err) => this.toast(
                        ToastLevel::Error,
                        format!("Could not start the proxy: {err}"),
                        cx,
                    ),
                }
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Stops the listener off the UI thread, flushing committed evidence and
    /// releasing the port while keeping the project open.
    pub fn stop_capture(&mut self, cx: &mut Context<Self>) {
        let job = self.core.begin_stop_capture();
        self.refresh(cx);
        let Ok(Some(job)) = job else {
            return;
        };
        self.capture_wake_task = None;
        let work = cx.background_executor().spawn(async move { job.run() });
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                let report = this.core.finish_stop_capture(outcome);
                this.live_refresh_needed = true;
                this.refresh(cx);
                match report.notice() {
                    Some(notice) => this.toast(ToastLevel::Warning, notice, cx),
                    None => this.toast(ToastLevel::Info, "Proxy stopped.", cx),
                }
                this.maybe_spawn_live_refresh(cx);
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Toggles the listener between stopped and listening.
    pub fn toggle_capture(&mut self, cx: &mut Context<Self>) {
        match self.core.listener_state() {
            ListenerState::Stopped => self.start_capture(cx),
            ListenerState::Listening { .. } | ListenerState::Failed { .. } => {
                self.stop_capture(cx);
            }
            ListenerState::Starting { .. } | ListenerState::Stopping { .. } => {}
        }
    }

    /// Applies committed capture events. A session that failed on its own
    /// is finished right away so its unfinished exchanges are finalized.
    pub(crate) fn on_capture_wake(&mut self, cx: &mut Context<Self>) {
        let had_events = self.core.poll_capture_events();
        if had_events {
            self.refresh(cx);
            self.maybe_spawn_live_refresh(cx);
        }
        if self.core.listener_state().is_failed() && !self.core.project_busy() {
            self.stop_capture(cx);
        }
    }

    /// Spawns a foreground watcher on the capture session so newly committed
    /// traffic updates history without busy-polling.
    ///
    /// Under the single-threaded test scheduler, OS threads may not wake a
    /// scheduler task, so test builds drive the same path with GPUI timers.
    #[cfg(not(test))]
    fn start_capture_watcher(&mut self, cx: &mut Context<Self>) {
        let Some(mut wake) = self.core.take_capture_wake() else {
            return;
        };
        self.capture_wake_task = Some(cx.spawn(async move |this, cx| {
            while wake.changed().await {
                let updated = this.update(cx, |this, cx| this.on_capture_wake(cx)).is_ok();
                if !updated {
                    break;
                }
            }
        }));
    }

    #[cfg(test)]
    fn start_capture_watcher(&mut self, cx: &mut Context<Self>) {
        self.capture_wake_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(10))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        this.on_capture_wake(cx);
                        this.core.listener_state().is_listening()
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }

    /// Issues a coalesced live history refresh when capture commits have
    /// arrived and no refresh is in flight.
    pub(crate) fn maybe_spawn_live_refresh(&mut self, cx: &mut Context<Self>) {
        if !self.live_refresh_needed {
            return;
        }
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        let updated_ids: Vec<_> = self.pending_updated_ids.iter().copied().collect();
        let Some(request) = browse.session.live_refresh_request(&updated_ids) else {
            return;
        };
        let recheck_selection = browse.selection.filter(|id| {
            self.history_filter != browse::HistoryFilter::default()
                && self.pending_updated_ids.contains(id)
        });
        self.live_refresh_needed = false;
        self.pending_updated_ids.clear();
        self.spawn_live_refresh(request, recheck_selection, cx);
    }

    fn spawn_live_refresh(
        &mut self,
        request: LiveRefreshRequest,
        recheck_selection: Option<ExchangeId>,
        cx: &mut Context<Self>,
    ) {
        let Some(browse) = self.browse.as_ref() else {
            return;
        };
        let reader = browse.history_reader.clone();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let req_for_read = request.clone();
            let Some((result, stats)) =
                run_read(executor, reader, move |r| req_for_read.run(r)).await
            else {
                return;
            };
            this.update(cx, |this, cx| {
                let Some(browse) = this.browse.as_mut() else {
                    return;
                };
                if browse.session.session() != request.session {
                    return;
                }
                browse.history_stats = stats;
                let prev_top = this.history_top;
                let (accepted, outcome) = browse.session.accept_live_refresh(request, result);
                if accepted == browse::Accepted::Applied {
                    if outcome.requery {
                        this.requery_filtered_history(cx);
                        cx.notify();
                        return;
                    }
                    if outcome.prepended > 0 && prev_top > 0 {
                        // Keep a user who scrolled away anchored on the same rows.
                        this.scroll_request = Some(prev_top + outcome.prepended);
                    }
                    if (recheck_selection.is_some() && recheck_selection == browse.selection)
                        || (outcome.updated_selected
                            && this.history_filter != browse::HistoryFilter::default())
                    {
                        this.check_filtered_selection(cx);
                    } else if outcome.updated_selected
                        && let Some(detail_req) = browse.session.refresh_selected_detail()
                    {
                        this.spawn_detail(detail_req, cx);
                    }
                    if outcome.has_more {
                        this.live_refresh_needed = true;
                    }
                }
                this.refresh(cx);
                this.maybe_spawn_live_refresh(cx);
            })
            .ok();
        })
        .detach();
    }
}
