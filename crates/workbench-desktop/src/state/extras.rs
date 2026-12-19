//! Per-row facts the history table shows beyond the stored summary: the
//! response length, its MIME type and the annotation markers.
//!
//! Summaries carry neither, so they are read for the rows on screen only,
//! in small batches on a read connection of their own, and cached by
//! exchange ID until the exchange or its annotation changes.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use gpui_kit::*;
use workbench_core::{AnnotationColor, ExchangeId, ProjectReader};

use super::AppState;
use super::history::{SharedReader, run_read, shared};

/// Facts of one row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowExtra {
    /// Committed response body length.
    pub length: Option<u64>,
    /// Response `Content-Type` without parameters.
    pub mime: Option<String>,
    pub color: Option<AnnotationColor>,
    /// First line of the note.
    pub note: Option<String>,
}

#[derive(Default)]
pub(crate) struct RowExtras {
    reader: Option<SharedReader>,
    rows: HashMap<ExchangeId, RowExtra>,
    in_flight: HashSet<ExchangeId>,
    /// Bumped when the project changes; older reads are discarded.
    epoch: u64,
}

impl RowExtras {
    pub(crate) fn open(&mut self, reader: Option<ProjectReader>) {
        self.reader = reader.map(shared);
    }

    pub(crate) fn take_reader(&mut self) -> Option<SharedReader> {
        self.reader.take()
    }

    pub(crate) fn reset(&mut self) {
        self.rows.clear();
        self.in_flight.clear();
        self.epoch += 1;
    }

    pub(crate) fn invalidate(&mut self, id: ExchangeId) {
        self.rows.remove(&id);
    }

    pub fn get(&self, id: ExchangeId) -> Option<&RowExtra> {
        self.rows.get(&id)
    }
}

/// Reads one row's facts. Reads headers and body metadata, never body bytes.
fn read_extra(reader: &ProjectReader, id: ExchangeId) -> RowExtra {
    let mut extra = RowExtra::default();
    if let Ok(detail) = reader.read_exchange(id)
        && let Some(response) = detail.response
    {
        extra.length = response.body.as_ref().map(|b| b.committed_len);
        extra.mime = response
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("content-type"))
            .and_then(|h| h.value_str())
            .map(|v| v.split(';').next().unwrap_or(v).trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty());
    }
    if let Ok(Some(stored)) = reader.read_annotation(id) {
        extra.color = stored.annotation.color;
        extra.note = stored
            .annotation
            .note
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .map(|l| l.chars().take(120).collect());
    }
    extra
}

impl AppState {
    /// Reads the facts of resident rows in `rows` that are not cached yet.
    pub(crate) fn load_row_extras(&mut self, rows: Range<usize>, cx: &mut Context<Self>) {
        let Some(reader) = self.extras.reader.clone() else {
            return;
        };
        let Some(browse) = self.browse.as_ref() else {
            return;
        };
        let ids: Vec<ExchangeId> = rows
            .filter_map(|row| browse.session.row(row).map(|s| s.id))
            .filter(|id| !self.extras.rows.contains_key(id) && !self.extras.in_flight.contains(id))
            .take(120)
            .collect();
        if ids.is_empty() {
            return;
        }
        self.extras.in_flight.extend(ids.iter().copied());
        let epoch = self.extras.epoch;
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let read_ids = ids.clone();
            let read = run_read(executor, reader, move |r| {
                read_ids
                    .into_iter()
                    .map(|id| (id, read_extra(r, id)))
                    .collect::<Vec<_>>()
            });
            let result = read.await;
            this.update(cx, |this, cx| {
                if this.extras.epoch != epoch {
                    return;
                }
                for id in &ids {
                    this.extras.in_flight.remove(id);
                }
                if let Some((rows, _)) = result {
                    this.extras.rows.extend(rows);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}
