//! Request and response bodies of the selected exchange for the message
//! editors.
//!
//! The browse session holds one bounded body window of one direction; the
//! editors show both messages side by side, so their bodies are read here,
//! on a read connection of their own (the history and detail connections
//! keep their read counters for the smoke checks). Each body is read up to
//! [`EDITOR_BODY_LIMIT`] bytes; the editor labels a longer body as cut.

use std::sync::Arc;

use gpui_kit::*;
use workbench_core::browse::DetailPane;
use workbench_core::{
    BodyCompleteness, BodyId, ExchangeDetail, ExchangeId, MessageRevision, ProjectError,
    ProjectReader,
};

use super::AppState;
use super::history::{SharedReader, run_read, shared};

/// Body bytes read for one editor.
pub(crate) const EDITOR_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// A body read for an editor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedBody {
    pub bytes: Arc<Vec<u8>>,
    pub committed_len: u64,
    pub completeness: BodyCompleteness,
}

impl LoadedBody {
    pub fn truncated(&self) -> bool {
        (self.bytes.len() as u64) < self.committed_len
    }
}

/// What an editor shows for one direction's body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum BodyLoad {
    /// No message or no body.
    #[default]
    None,
    Loading,
    Ready(Arc<LoadedBody>),
    Failed(String),
}

/// Identity of the bodies a read was for: exchange and, per direction, the
/// body and its committed length then.
type BodiesKey = (ExchangeId, Option<(BodyId, u64)>, Option<(BodyId, u64)>);

#[derive(Default)]
pub(crate) struct Messages {
    reader: Option<SharedReader>,
    key: Option<BodiesKey>,
    pub(crate) request: BodyLoad,
    pub(crate) response: BodyLoad,
    /// Bumped whenever either body changes, so editors know to re-sync.
    pub(crate) generation: u64,
    task: Option<Task<()>>,
}

impl Messages {
    pub(crate) fn open(&mut self, reader: Option<ProjectReader>) {
        self.reader = reader.map(shared);
    }

    pub(crate) fn take_reader(&mut self) -> Option<SharedReader> {
        self.reader.take()
    }

    pub(crate) fn reader(&self) -> Option<SharedReader> {
        self.reader.clone()
    }

    pub(crate) fn reset(&mut self) {
        self.clear();
    }

    /// Forgets the bodies of the previous selection.
    pub(crate) fn clear(&mut self) {
        self.key = None;
        self.request = BodyLoad::None;
        self.response = BodyLoad::None;
        self.task = None;
        self.generation += 1;
    }
}

fn body_key(revision: Option<&MessageRevision>) -> Option<(BodyId, u64)> {
    let body = revision?.body.as_ref()?;
    Some((body.id, body.committed_len))
}

/// Reads up to [`EDITOR_BODY_LIMIT`] bytes of a revision's body.
pub(crate) fn read_body(
    reader: &ProjectReader,
    revision: Option<&MessageRevision>,
) -> Result<Option<LoadedBody>, ProjectError> {
    let Some(meta) = revision.and_then(|r| r.body.as_ref()) else {
        return Ok(None);
    };
    if meta.committed_len == 0 {
        return Ok(Some(LoadedBody {
            bytes: Arc::new(Vec::new()),
            committed_len: 0,
            completeness: meta.completeness,
        }));
    }
    let len = (meta.committed_len as usize).min(EDITOR_BODY_LIMIT);
    let range = reader.read_body_range(meta.id, 0, len)?;
    Ok(Some(LoadedBody {
        bytes: Arc::new(range.bytes),
        committed_len: range.committed_len,
        completeness: range.completeness,
    }))
}

fn to_load(result: Result<Option<LoadedBody>, ProjectError>) -> BodyLoad {
    match result {
        Ok(Some(body)) => BodyLoad::Ready(Arc::new(body)),
        Ok(None) => BodyLoad::None,
        Err(err) => BodyLoad::Failed(err.to_string()),
    }
}

impl AppState {
    /// The loaded detail of the selection, if any.
    pub fn loaded_detail(&self) -> Option<&ExchangeDetail> {
        match self.detail()? {
            DetailPane::Loaded(loaded) => Some(&loaded.detail),
            _ => None,
        }
    }

    /// Reads both bodies of the selected exchange when they changed.
    pub(crate) fn load_messages(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.loaded_detail().cloned() else {
            return;
        };
        let key: BodiesKey = (
            detail.summary.id,
            body_key(Some(&detail.request)),
            body_key(detail.response.as_ref()),
        );
        if self.messages.key.as_ref() == Some(&key) {
            return;
        }
        let Some(reader) = self.messages.reader() else {
            return;
        };
        let first = self
            .messages
            .key
            .as_ref()
            .is_none_or(|k| k.0 != detail.summary.id);
        self.messages.key = Some(key.clone());
        if first {
            self.messages.request = if key.1.is_some() {
                BodyLoad::Loading
            } else {
                BodyLoad::None
            };
            self.messages.response = if key.2.is_some() {
                BodyLoad::Loading
            } else {
                BodyLoad::None
            };
            self.messages.generation += 1;
        }
        let executor = cx.background_executor().clone();
        self.messages.task = Some(cx.spawn(async move |this, cx| {
            let read = run_read(executor, reader, move |r| {
                (
                    read_body(r, Some(&detail.request)),
                    read_body(r, detail.response.as_ref()),
                )
            });
            let Some(((request, response), _)) = read.await else {
                return;
            };
            this.update(cx, |this, cx| {
                if this.messages.key.as_ref() != Some(&key) {
                    return;
                }
                this.messages.request = to_load(request);
                this.messages.response = to_load(response);
                this.messages.generation += 1;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }
}
