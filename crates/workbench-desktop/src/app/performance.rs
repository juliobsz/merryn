use super::{WorkbenchView, browse::wait_until};
use gpui_kit::{prelude::*, *};
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};
use workbench_core::{
    ExchangeId, ListenerState,
    browse::{DetailPane, HistoryFilter},
};

#[derive(Clone, Copy)]
enum Event {
    Scroll,
    Detail(ExchangeId),
    Filter,
    Switch,
}

#[derive(Default)]
pub(super) struct Probe {
    pending: Rc<Cell<Option<(Event, Instant)>>>,
}

impl Probe {
    pub(super) fn marker(&self, view: &WorkbenchView) -> impl IntoElement + use<> {
        let pending = self.pending.clone();
        let sample = pending.get().and_then(|(event, start)| {
            let browse = view.browse.as_ref()?;
            let label = match event {
                Event::Scroll => "scroll",
                Event::Switch => "switch",
                Event::Filter if browse.session.row(0).is_some() => "filter",
                Event::Detail(id) if browse.selection == Some(id) && matches!(browse.session.detail(), DetailPane::Loaded(detail) if detail.detail.summary.id == id) => "detail",
                _ => return None,
            };
            Some((label, start))
        });
        canvas(
            |_, _, _| (),
            move |_, _, _, _| {
                if let Some((label, start)) = sample
                    && pending.take().is_some()
                {
                    eprintln!("perf {label} {}", start.elapsed().as_micros());
                }
            },
        )
        .absolute()
        .size_1()
    }
}

pub(super) async fn run(view: WeakEntity<WorkbenchView>, cx: &mut AsyncApp) -> (Vec<String>, bool) {
    let timeout = Duration::from_secs(15);
    let failed = || (vec!["performance check failed".into()], false);
    if !wait_until(&view, cx, timeout, |this| {
        this.browse
            .as_ref()
            .is_some_and(|browse| browse.session.row(150).is_some())
    })
    .await
    {
        return failed();
    }
    let _ = view.update(cx, |this, cx| {
        this.listener_addr_input = "127.0.0.1:0".into();
        this.start_capture(cx);
    });
    if !wait_until(&view, cx, timeout, |this| {
        matches!(this.core.listener_state(), ListenerState::Listening { .. })
    })
    .await
    {
        return failed();
    }
    let _ = view.read_with(cx, |this, _| {
        eprintln!("perf listener {}", this.listener_addr_input)
    });
    let start = Instant::now();
    let mut step = 0usize;
    let mut sample = Duration::ZERO;
    while start.elapsed().as_secs() < 630 {
        if start.elapsed() >= sample {
            let _ = view.read_with(cx, |this, _| {
                if let Some(browse) = &this.browse {
                    eprintln!(
                        "perf gauge {} {} {}",
                        start.elapsed().as_millis(),
                        this.core.capture_queued_bytes().unwrap_or_default(),
                        browse.session.resident_rows()
                    );
                }
            });
            sample += Duration::from_secs(5);
        }
        if start.elapsed().as_secs() >= 600 {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            continue;
        }
        let result = view.update(cx, |this, cx| {
            let now = Instant::now();
            let row = 10 + (step * 7) % 120;
            let event = match step % 40 {
                0 => {
                    this.filter_query = if step.is_multiple_of(80) {
                        "method=GET"
                    } else {
                        "status=200"
                    }
                    .into();
                    this.history_filter = HistoryFilter::parse(&this.filter_query).ok()?;
                    this.reload_filtered_history(true, cx);
                    Event::Filter
                }
                1 | 11 | 21 | 31 => {
                    let id = this.browse.as_ref()?.session.row(row)?.id;
                    this.select_row(row, cx);
                    Event::Detail(id)
                }
                2 | 12 | 22 | 32 => {
                    this.toggle_body_view(cx);
                    Event::Switch
                }
                _ => {
                    this.list_scroll
                        .scroll_to_item_strict(row, ScrollStrategy::Top);
                    Event::Scroll
                }
            };
            this.probe.pending.set(Some((event, now)));
            cx.notify();
            Some(())
        });
        if !matches!(result, Ok(Some(())))
            || !wait_until(&view, cx, timeout, |this| {
                this.probe.pending.get().is_none()
            })
            .await
        {
            eprintln!("perf failed step {step}");
            return failed();
        }
        step += 1;
    }
    let _ = view.update(cx, |this, cx| this.stop_capture(cx));
    let stopped = wait_until(&view, cx, timeout, |this| {
        matches!(this.core.listener_state(), ListenerState::Stopped)
    })
    .await;
    (
        vec![format!("performance steps={step} stopped={stopped}")],
        stopped,
    )
}
