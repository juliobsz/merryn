//! Held HTTP and WebSocket messages of the open project.

use std::sync::Arc;

use gpui_kit::*;
use workbench_core::EngineHandle;
use workbench_core::intercept::{
    Decision, FullBehavior, InterceptMessage, InterceptQueue, PendingItem,
};
use workbench_core::net::{ParsedRequest, ParsedResponse};
use workbench_core::websocket::{Opcode, PendingMessage, WsInterceptQueue, WsMessage};

use super::AppState;

/// A held message of either queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HeldId {
    Http(u64),
    WebSocket(u64),
}

#[derive(Default)]
pub(crate) struct InterceptState {
    pub queue: Option<Arc<InterceptQueue>>,
    pub websocket: Arc<WsInterceptQueue>,
    /// Engine both queues are registered on; a retired one is replaced.
    engine: Option<EngineHandle>,
    pub selected: Option<HeldId>,
    pub filter: String,
    /// Why the filter is not applied.
    pub filter_error: Option<String>,
    /// Why the last decision failed.
    pub error: Option<String>,
    /// Re-renders when a message is held, decided or abandoned.
    watchers: Vec<Task<()>>,
}

impl AppState {
    /// The project's intercept queues, registered on its current engine.
    pub(crate) fn ensure_intercept(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Option<Arc<InterceptQueue>> {
        // Rules rewrite a message before it is held, whichever page is
        // opened first: hooks run in registration order.
        self.ensure_match_replace();
        if self
            .intercept
            .engine
            .as_ref()
            .is_none_or(EngineHandle::is_stopped)
        {
            let engine = self.engine()?;
            let queue = match &self.intercept.queue {
                Some(queue) => queue.clone(),
                None => {
                    let queue = Arc::new(InterceptQueue::default());
                    // More held messages than fit wait their turn instead of
                    // slipping past the user.
                    queue.set_full_behavior(FullBehavior::Wait);
                    self.watch_intercepts(&queue, cx);
                    self.intercept.queue = Some(queue.clone());
                    queue
                }
            };
            if let Some(rules) = self.active_scope_rules() {
                queue.set_scope(rules.clone());
            }
            engine.register_intercept(queue);
            engine.register_websocket_hook(self.intercept.websocket.clone());
            self.intercept.engine = Some(engine);
        }
        self.intercept.queue.clone()
    }

    /// Under the single-threaded test scheduler engine threads may not wake a
    /// task; there the capture watcher's timer re-renders instead.
    #[cfg(test)]
    fn watch_intercepts(&mut self, _: &InterceptQueue, _: &mut Context<Self>) {
        self.intercept.watchers.clear();
    }

    #[cfg(not(test))]
    fn watch_intercepts(&mut self, queue: &InterceptQueue, cx: &mut Context<Self>) {
        use tokio::sync::broadcast::error::RecvError;
        let mut http = queue.subscribe();
        let mut websocket = self.intercept.websocket.subscribe();
        self.intercept.watchers = vec![
            cx.spawn(async move |this, cx| {
                while !matches!(http.recv().await, Err(RecvError::Closed)) {
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }),
            cx.spawn(async move |this, cx| {
                while websocket.changed().await.is_ok() {
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }),
        ];
    }

    /// Gives the live filters and rule conditions the current scope.
    pub(crate) fn share_scope(&self) {
        let rules = self.active_scope_rules().cloned().unwrap_or_default();
        if let Some(queue) = &self.intercept.queue {
            queue.set_scope(rules.clone());
        }
        if let Some(hook) = &self.match_replace.hook {
            hook.set_scope(rules);
        }
    }

    pub(crate) fn toggle_intercept_requests(&mut self, cx: &mut Context<Self>) {
        if let Some(queue) = self.ensure_intercept(cx) {
            queue.set_requests(!queue.requests_enabled());
            cx.notify();
        }
    }

    pub(crate) fn toggle_intercept_responses(&mut self, cx: &mut Context<Self>) {
        if let Some(queue) = self.ensure_intercept(cx) {
            queue.set_responses(!queue.responses_enabled());
            cx.notify();
        }
    }

    pub(crate) fn set_intercept_websockets(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.ensure_intercept(cx).is_some() {
            self.intercept.websocket.set_enabled(enabled);
            cx.notify();
        }
    }

    pub(crate) fn set_intercept_filter(&mut self, value: String, cx: &mut Context<Self>) {
        self.intercept.filter = value.clone();
        if let Some(queue) = self.ensure_intercept(cx) {
            self.intercept.filter_error = queue.set_filter(value).err().map(|e| e.to_string());
        }
        cx.notify();
    }

    fn finish_decision(&mut self, id: HeldId, result: Result<(), String>, cx: &mut Context<Self>) {
        self.intercept.error = result.err();
        if self.intercept.error.is_none() && self.intercept.selected == Some(id) {
            // Continue with the oldest message still held.
            self.intercept.selected = self.held_ids().first().copied();
        }
        cx.notify();
    }

    pub(crate) fn decide_intercept(&mut self, id: u64, decision: Decision, cx: &mut Context<Self>) {
        if let Some(queue) = self.ensure_intercept(cx) {
            let result = queue.decide(id, decision);
            self.finish_decision(HeldId::Http(id), result, cx);
        }
    }

    /// Forwards, edits (`Some(Some(text))`) or drops (`None`) a held
    /// WebSocket message.
    pub(crate) fn decide_websocket(
        &mut self,
        id: u64,
        forward: Option<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        let queue = self.intercept.websocket.clone();
        let done = match forward {
            None => queue.drop_message(id),
            Some(None) => queue.forward(id),
            Some(Some(text)) => queue.edit(
                id,
                WsMessage {
                    opcode: Opcode::Text,
                    payload: text.into_bytes(),
                },
            ),
        };
        let result = done
            .then_some(())
            .ok_or_else(|| "The message is no longer held or the edit is too large.".to_string());
        self.finish_decision(HeldId::WebSocket(id), result, cx);
    }

    pub(crate) fn forward_all_intercepts(&mut self, cx: &mut Context<Self>) {
        if let Some(queue) = self.ensure_intercept(cx) {
            queue.forward_all();
        }
        for message in self.intercept.websocket.pending() {
            self.intercept.websocket.forward(message.id);
        }
        self.intercept.selected = None;
        self.intercept.error = None;
        cx.notify();
    }

    pub(crate) fn drop_all_intercepts(&mut self, cx: &mut Context<Self>) {
        if let Some(queue) = self.ensure_intercept(cx) {
            queue.drop_all();
        }
        for message in self.intercept.websocket.pending() {
            self.intercept.websocket.drop_message(message.id);
        }
        self.intercept.selected = None;
        self.intercept.error = None;
        cx.notify();
    }

    pub(crate) fn held_http(&self) -> Vec<PendingItem> {
        self.intercept
            .queue
            .as_ref()
            .map(|q| q.pending())
            .unwrap_or_default()
    }

    pub(crate) fn held_websocket(&self) -> Vec<PendingMessage> {
        self.intercept.websocket.pending()
    }

    fn held_ids(&self) -> Vec<HeldId> {
        let http = self.held_http().into_iter().map(|i| HeldId::Http(i.id));
        let ws = self.held_websocket();
        http.chain(ws.into_iter().map(|m| HeldId::WebSocket(m.id)))
            .collect()
    }

    /// The selected message, or the oldest held one when the selection is
    /// gone or nothing was selected.
    pub(crate) fn selected_held(&self) -> Option<HeldId> {
        let held = self.held_ids();
        self.intercept
            .selected
            .filter(|id| held.contains(id))
            .or_else(|| held.first().copied())
    }

    pub(crate) fn set_intercept_response(
        &mut self,
        id: u64,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(queue) = self.ensure_intercept(cx) {
            self.intercept.error = queue.set_intercept_response(id, enabled).err();
        }
        cx.notify();
    }

    /// Parses the edited text of a held message. The editor shows LF line
    /// ends and lossy text, so an untouched body keeps its original bytes and
    /// an edited CRLF body (such as multipart) keeps its line ends.
    pub(crate) fn edited_decision(raw: &str, item: &PendingItem) -> Result<Decision, String> {
        fn restore_body(edited: &mut Vec<u8>, original: &[u8]) {
            let shown = String::from_utf8_lossy(original).replace("\r\n", "\n");
            let text = String::from_utf8_lossy(edited).replace("\r\n", "\n");
            if text == shown {
                *edited = original.to_vec();
            } else if original.windows(2).any(|w| w == b"\r\n") {
                *edited = text.replace('\n', "\r\n").into_bytes();
            }
        }
        let message = match &item.message {
            InterceptMessage::Request(original) => {
                let mut request =
                    ParsedRequest::parse(raw.as_bytes()).map_err(|e| e.to_string())?;
                restore_body(&mut request.body, &original.body);
                InterceptMessage::Request(request)
            }
            InterceptMessage::Response(original) => {
                let mut response =
                    ParsedResponse::parse(raw.as_bytes()).map_err(|e| e.to_string())?;
                restore_body(&mut response.body, &original.body);
                InterceptMessage::Response(response)
            }
        };
        Ok(Decision::ForwardEdited(message))
    }
}
