//! M1.3 history browse smoke and the browser-fixture reopen check.

use std::time::{Duration, Instant};

use gpui_kit::{AsyncApp, WeakEntity};
use workbench_core::browse::{self, BodyPane, DetailPane, LoadedDetail};
use workbench_core::{
    BodyCompleteness, ExchangeState, ExchangeSummary, MessageDirection, ReadStats,
};

use super::wait_until;
use crate::state::AppState;

fn state_text(summary: &ExchangeSummary) -> String {
    match (summary.state, summary.has_response) {
        (ExchangeState::Complete, _) => "complete".to_string(),
        (ExchangeState::Active, _) => "in progress".to_string(),
        (state, false) => format!("{}, no response", browse::exchange_state_label(state)),
        (state, true) => browse::exchange_state_label(state).to_string(),
    }
}

pub(crate) async fn smoke_browser_reopen(
    view: WeakEntity<AppState>,
    row: usize,
    cx: &mut AsyncApp,
) -> (Vec<String>, bool) {
    let (mut lines, ok) = smoke_browse(view.clone(), row, cx).await;
    let verified = ok && wait_until(&view, cx, Duration::from_secs(5), |this| {
        let Some(key) = this.annotation_key() else { return false };
        let Some(session) = this.browse.as_ref().map(|browse| &browse.session) else { return false };
        let DetailPane::Loaded(detail) = session.detail() else { return false };
        let summary = &detail.detail.summary;
        let expected: &[u8] = match summary.path.as_str() {
            "/m43/http" if summary.authority.starts_with("127.0.0.1:") => b"m43 local http",
            "/m43/https" if summary.authority == "app.m32.test:8443" => workbench_core::https_fixture::FIXTURE_RESPONSE_BODY,
            _ => return false,
        };
        session.row(row).is_some_and(|item| item.id == summary.id)
            && detail.direction == MessageDirection::Response
            && matches!(&detail.body, BodyPane::Ready(body) if body.offset == 0 && body.completeness == BodyCompleteness::Complete && body.committed_len == expected.len() as u64 && body.bytes == expected)
            && this.annotate.shown(&key).is_some_and(|annotation| annotation.note == format!("fixture {}", summary.path))
    }).await;
    lines.push(
        if verified {
            "browser: reopened fixture body and note verified"
        } else {
            "CHECK FAILED: browser fixture not visible or mismatched"
        }
        .into(),
    );
    (lines, verified)
}

const fn completeness_tag(completeness: BodyCompleteness) -> &'static str {
    match completeness {
        BodyCompleteness::InProgress => "in_progress",
        BodyCompleteness::Complete => "complete",
        BodyCompleteness::Interrupted => "interrupted",
        BodyCompleteness::Truncated => "truncated",
        BodyCompleteness::Failed => "failed",
    }
}

/// One diagnostic line for the selected body's metadata, without body bytes or
/// raw terminal reasons that could include request targets.
fn smoke_body_line(loaded: &LoadedDetail) -> String {
    let direction = browse::direction_label(loaded.direction);
    match &loaded.body {
        BodyPane::Absent(reason) => format!("direction={direction} state=absent ({reason})"),
        BodyPane::Empty => {
            let completeness = loaded
                .body_meta()
                .map_or("unknown", |meta| completeness_tag(meta.completeness));
            format!("direction={direction} state=empty completeness={completeness}")
        }
        BodyPane::Loading { offset } => {
            format!("direction={direction} state=loading offset={offset:#x}")
        }
        BodyPane::Failed(err) => format!("direction={direction} state=failed error={err}"),
        BodyPane::Ready(window) => {
            let body_id = loaded
                .body_meta()
                .map_or_else(|| "none".to_string(), |meta| meta.id.to_string());
            let completeness = completeness_tag(window.completeness);
            let layer = browse::capture_layer_label(window.capture_layer);
            let expected = window
                .expected_len
                .map_or_else(|| "unknown".to_string(), |n| n.to_string());
            format!(
                "direction={direction} body_id={body_id} completeness={completeness} committed_len={} expected_len={expected} layer={layer:?}",
                window.committed_len
            )
        }
    }
}

fn stats_text(stats: &ReadStats) -> String {
    format!(
        "summary_queries={} summary_rows={} detail_reads={} body_range_reads={} body_chunk_rows={} body_bytes={}",
        stats.summary_queries,
        stats.summary_rows,
        stats.detail_reads,
        stats.body_range_reads,
        stats.body_chunk_rows,
        stats.body_bytes
    )
}

/// Smoke-launch evidence for M1.3 through the same controller calls the
/// table and keyboard use: pages the whole history by asking for the row
/// after the last paged one, selects `row`, waits for its headers and first
/// body window, and checks the read counters. Returns the log lines and
/// whether every check held.
pub(crate) async fn smoke_browse(
    view: WeakEntity<AppState>,
    row: usize,
    cx: &mut AsyncApp,
) -> (Vec<String>, bool) {
    let limit = Duration::from_secs(300);
    let mut lines = Vec::new();
    let mut ok = true;
    if !wait_until(&view, cx, limit, |this| {
        this.browse_error.is_some()
            || this
                .browse
                .as_ref()
                .is_some_and(|b| !b.session.page_loading())
    })
    .await
    {
        return (vec!["browse: history did not load".to_string()], false);
    }
    let start = Instant::now();
    loop {
        let state = view.read_with(cx, |this, _| {
            this.browse.as_ref().map(|b| {
                (
                    b.session.row_count(),
                    b.session.exhausted() || b.session.page_error().is_some(),
                    b.session.page_loading(),
                )
                // A failed page is never read again without a retry, so a
                // failure ends paging; it fails the smoke below.
            })
        });
        let Ok(Some((rows, done, loading))) = state else {
            let error = view
                .read_with(cx, |this, _| this.browse_error.clone())
                .ok()
                .flatten();
            return (
                vec![format!(
                    "browse: no history ({})",
                    error.unwrap_or_default()
                )],
                false,
            );
        };
        if done && !loading {
            break;
        }
        if start.elapsed() > limit {
            return (vec!["browse: paging timed out".to_string()], false);
        }
        if !loading {
            view.update(cx, |this, cx| this.show_history_rows(rows..rows + 1, cx))
                .ok();
        }
        cx.background_executor()
            .timer(Duration::from_millis(1))
            .await;
    }
    let paged_ms = start.elapsed().as_secs_f64() * 1e3;
    let Ok(Some(history)) = view.read_with(cx, |this, _| {
        this.browse.as_ref().map(|b| {
            (
                b.session.pages_loaded(),
                b.session.row_count(),
                b.session.resident_pages(),
                b.session.resident_rows(),
                b.session.high_water(),
                b.session.page_error().map(str::to_string),
                b.history_stats,
                b.detail_stats,
            )
        })
    }) else {
        return (vec!["browse: closed while paging".to_string()], false);
    };
    let (pages, rows, resident_pages, resident_rows, high_water, page_error, hist, det) = history;
    lines.push(format!(
        "history paged: pages={pages} rows={rows} resident_pages={resident_pages} resident_rows={resident_rows} high_water={} elapsed_ms={paged_ms:.1}{}",
        high_water.map_or_else(|| "none".to_string(), |h| h.to_string()),
        page_error.map_or_else(String::new, |e| format!(" error={e}"))
    ));
    lines.push(format!(
        "history connection after paging: {}",
        stats_text(&hist)
    ));
    lines.push(format!(
        "detail connection before selection: {}",
        stats_text(&det)
    ));
    if hist.body_chunk_rows != 0 || hist.body_range_reads != 0 || det != ReadStats::default() {
        lines.push("CHECK FAILED: paging read body data or touched the detail connection".into());
        ok = false;
    }
    let complete = view
        .read_with(cx, |this, _| {
            this.browse.as_ref().is_some_and(|b| b.session.complete())
        })
        .unwrap_or(false);
    if !complete {
        lines.push(
            "CHECK FAILED: paging did not read the whole history (a page failed or the end was not reached)"
                .into(),
        );
        return (lines, false);
    }
    if rows == 0 {
        lines.push("no exchanges to select".to_string());
        return (lines, ok);
    }

    view.update(cx, |this, cx| {
        this.scroll_request = Some(row);
        this.select_row(row, cx);
    })
    .ok();
    let settled = wait_until(&view, cx, limit, |this| {
        this.browse
            .as_ref()
            .is_some_and(|b| match b.session.detail() {
                DetailPane::Loaded(d) => !matches!(d.body, BodyPane::Loading { .. }),
                DetailPane::Failed { .. } => true,
                // The row's evicted page failed to read again.
                _ => b.session.row_error(row).is_some(),
            })
    })
    .await;
    if !settled {
        lines.push("CHECK FAILED: the selected detail did not load".into());
        return (lines, false);
    }
    let report = view.read_with(cx, |this, _| {
        let b = this.browse.as_ref()?;
        let DetailPane::Loaded(d) = b.session.detail() else {
            return Some(vec![format!("detail failed: {:?}", b.session.detail())]);
        };
        let s = &d.detail.summary;
        let mut out = vec![
            format!(
                "selected row={row} seq={} exchange={} method={} authority_bytes={} path_bytes={} status={} state={}",
                s.seq,
                s.id,
                s.method,
                s.authority.len(),
                s.path.len(),
                s.status_code.map_or_else(|| "none".to_string(), |c| c.to_string()),
                state_text(s)
            ),
            format!(
                "detail: request_headers={} response_headers={} headers_ms={:.1}",
                d.detail.request.headers.len(),
                d.detail
                    .response
                    .as_ref()
                    .map_or_else(|| "none".to_string(), |r| r.headers.len().to_string()),
                b.headers_ms.unwrap_or(f64::NAN)
            ),
            format!("body: {}", smoke_body_line(d)),
        ];
        if let BodyPane::Ready(w) = &d.body {
            out.push(format!(
                "body window: offset={:#x} len={} (bound {}) hex_rows={} window_ms={:.1}",
                w.offset,
                w.bytes.len(),
                browse::BODY_WINDOW_LEN,
                w.hex_row_count(),
                b.window_ms.unwrap_or(f64::NAN),
            ));
        }
        out.push(format!(
            "history connection after selection: {}",
            stats_text(&b.history_stats)
        ));
        out.push(format!(
            "detail connection after selection: {}",
            stats_text(&b.detail_stats)
        ));
        let expect_window = matches!(d.body, BodyPane::Ready(_));
        let det = b.detail_stats;
        let hist = b.history_stats;
        let pass = hist.body_chunk_rows == 0
            && det.detail_reads == 1
            && det.body_range_reads == u64::from(expect_window)
            && (det.body_chunk_rows > 0) == expect_window
            && det.body_bytes <= browse::BODY_WINDOW_LEN as u64;
        out.push(if pass {
            format!(
                "check: paging read 0 body chunks; selection read headers, then {} bounded body window(s)",
                det.body_range_reads
            )
        } else {
            "CHECK FAILED: unexpected body reads around selection".to_string()
        });
        Some(out)
    });
    match report {
        Ok(Some(more)) => {
            ok &= !more
                .iter()
                .any(|l| l.starts_with("CHECK FAILED") || l.starts_with("detail failed"));
            lines.extend(more);
        }
        _ => {
            lines.push("browse closed before the report".to_string());
            ok = false;
        }
    }
    (lines, ok)
}
