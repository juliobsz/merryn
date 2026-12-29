//! Request and response interception queues.
//!
//! The queue is deliberately independent of a UI executor. A page owns an
//! `Arc<InterceptQueue>`, observes its broadcast events, and makes decisions
//! with `decide`. The proxy hook waits on a one-shot decision for each item.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{Notify, broadcast, oneshot};

use crate::ScopeRules;
use crate::engine::{HookAction, HookContext, HookFuture, ProxyHooks};
use crate::net::encoding::decode_in_place;
use crate::net::{ParsedRequest, ParsedResponse};
use crate::project::{ExchangeId, MessageDirection};
use crate::tools::query::{LiveView, Query};

const EVENT_CAPACITY: usize = 128;

/// Unique across queues: an editor that outlives a project must not take a
/// message of the next one for the message it shows.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A message paused by the interceptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InterceptMessage {
    Request(ParsedRequest),
    Response(ParsedResponse),
}

impl InterceptMessage {
    pub fn direction(&self) -> MessageDirection {
        match self {
            Self::Request(_) => MessageDirection::Request,
            Self::Response(_) => MessageDirection::Response,
        }
    }
}

/// An item visible to the workbench while it is pending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingItem {
    pub id: u64,
    pub exchange_id: ExchangeId,
    pub direction: MessageDirection,
    pub context: HookContext,
    pub message: InterceptMessage,
    /// Request items can opt in to holding the corresponding response too.
    pub intercept_response: bool,
}

/// A user's decision for a pending item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Forward,
    ForwardEdited(InterceptMessage),
    Drop,
}

/// What happens when the pending queue reaches its bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullBehavior {
    PassThrough,
    Wait,
}

/// Changes emitted after a pending item is added, decided or released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingEvent {
    Changed { pending: usize },
}

#[derive(Debug)]
struct Entry {
    item: PendingItem,
    tx: oneshot::Sender<Decision>,
}

#[derive(Debug)]
struct State {
    requests: bool,
    responses: bool,
    filter: Option<(String, Query)>,
    scope: ScopeRules,
    max_pending: usize,
    full_behavior: FullBehavior,
    timeout: Option<Duration>,
    pending: HashMap<u64, Entry>,
    response_for: HashSet<ExchangeId>,
}

/// Removes a held message that nobody waits for any more.
struct Waiting<'a>(&'a InterceptQueue, u64);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self.0.lock().pending.remove(&self.1).is_some() {
            self.0.capacity.notify_waiters();
            self.0.emit_changed();
        }
    }
}

/// A bounded, independently toggleable intercept queue.
pub struct InterceptQueue {
    state: Mutex<State>,
    changed: broadcast::Sender<PendingEvent>,
    capacity: Notify,
}

impl std::fmt::Debug for InterceptQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InterceptQueue")
            .field("pending", &self.pending().len())
            .finish()
    }
}

impl Default for InterceptQueue {
    fn default() -> Self {
        Self::new(64)
    }
}

impl InterceptQueue {
    pub fn new(max_pending: usize) -> Self {
        let (changed, _) = broadcast::channel(EVENT_CAPACITY);
        Self {
            state: Mutex::new(State {
                requests: false,
                responses: false,
                filter: None,
                scope: ScopeRules::default(),
                max_pending: max_pending.max(1),
                full_behavior: FullBehavior::PassThrough,
                timeout: None,
                pending: HashMap::new(),
                response_for: HashSet::new(),
            }),
            changed,
            capacity: Notify::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn set_requests(&self, enabled: bool) {
        self.lock().requests = enabled;
        if !enabled {
            self.release_direction(MessageDirection::Request);
        }
    }

    pub fn set_responses(&self, enabled: bool) {
        self.lock().responses = enabled;
        if !enabled {
            self.release_direction(MessageDirection::Response);
        }
    }

    pub fn requests_enabled(&self) -> bool {
        self.lock().requests
    }

    pub fn request_enabled(&self) -> bool {
        self.requests_enabled()
    }
    pub fn response_enabled(&self) -> bool {
        self.responses_enabled()
    }
    pub fn set_request_enabled(&self, enabled: bool) {
        self.set_requests(enabled);
    }
    pub fn set_response_enabled(&self, enabled: bool) {
        self.set_responses(enabled);
    }

    pub fn responses_enabled(&self) -> bool {
        self.lock().responses
    }

    pub fn set_max_pending(&self, max_pending: usize) {
        self.lock().max_pending = max_pending.max(1);
        self.capacity.notify_waiters();
    }

    pub fn set_full_behavior(&self, behavior: FullBehavior) {
        self.lock().full_behavior = behavior;
        self.capacity.notify_waiters();
    }

    pub fn set_auto_forward_timeout(&self, timeout: Option<Duration>) {
        self.lock().timeout = timeout;
    }

    /// Compiles and stores a query-language filter. Empty input clears it.
    pub fn set_filter(
        &self,
        expression: impl Into<String>,
    ) -> Result<(), crate::tools::query::QueryError> {
        let expression = expression.into();
        let filter = if expression.trim().is_empty() {
            None
        } else {
            let query = Query::compile(&expression)?;
            Some((expression, query))
        };
        self.lock().filter = filter;
        // Messages waiting for room may no longer need to be held.
        self.capacity.notify_waiters();
        Ok(())
    }

    /// Rules behind `scope` terms of the filter.
    pub fn set_scope(&self, scope: ScopeRules) {
        self.lock().scope = scope;
        self.capacity.notify_waiters();
    }

    pub fn filter(&self) -> Option<String> {
        self.lock().filter.as_ref().map(|(text, _)| text.clone())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PendingEvent> {
        self.changed.subscribe()
    }

    pub fn pending(&self) -> Vec<PendingItem> {
        let mut items: Vec<_> = self
            .lock()
            .pending
            .values()
            .map(|e| e.item.clone())
            .collect();
        items.sort_by_key(|item| item.id);
        items
    }

    pub fn pending_items(&self) -> Vec<PendingItem> {
        self.pending()
    }

    pub fn set_intercept_response(&self, id: u64, enabled: bool) -> Result<(), String> {
        let mut state = self.lock();
        let item = state
            .pending
            .get_mut(&id)
            .ok_or_else(|| "pending item is no longer available".to_string())?;
        if item.item.direction != MessageDirection::Request {
            return Err("only request items can intercept their response".into());
        }
        item.item.intercept_response = enabled;
        Ok(())
    }

    pub fn decide(&self, id: u64, decision: Decision) -> Result<(), String> {
        let mut state = self.lock();
        let direction = state
            .pending
            .get(&id)
            .ok_or_else(|| "pending item was already decided or is unknown".to_string())?
            .item
            .direction;
        if let Decision::ForwardEdited(message) = &decision
            && message.direction() != direction
        {
            return Err("edited message direction does not match pending item".into());
        }
        let entry = state.pending.remove(&id).expect("entry checked above");
        drop(state);
        if entry.item.direction == MessageDirection::Request && entry.item.intercept_response {
            self.lock().response_for.insert(entry.item.exchange_id);
        }
        let _ = entry.tx.send(decision);
        self.emit_changed();
        self.capacity.notify_one();
        Ok(())
    }

    pub fn forward_all(&self) {
        self.release_direction_any(Decision::Forward, None);
    }
    pub fn drop_all(&self) {
        self.release_direction_any(Decision::Drop, None);
    }

    fn release_direction(&self, direction: MessageDirection) {
        self.release_direction_any(Decision::Forward, Some(direction));
    }

    fn release_direction_any(&self, decision: Decision, direction: Option<MessageDirection>) {
        let entries = {
            let mut state = self.lock();
            let ids: Vec<_> = state
                .pending
                .iter()
                .filter(|(_, entry)| direction.is_none_or(|d| entry.item.direction == d))
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| state.pending.remove(&id))
                .collect::<Vec<_>>()
        };
        for entry in entries {
            let _ = entry.tx.send(decision.clone());
        }
        self.emit_changed();
        self.capacity.notify_waiters();
    }

    fn emit_changed(&self) {
        let _ = self.changed.send(PendingEvent::Changed {
            pending: self.pending().len(),
        });
    }

    /// Keeps one row per held message: dropping the hook future (client gone,
    /// listener stopped) or an auto-forward timeout removes it. The filter
    /// sees `request` and `response` as received, not the shown `message`.
    async fn pause(
        &self,
        ctx: &HookContext,
        request: &ParsedRequest,
        response: Option<&ParsedResponse>,
        message: InterceptMessage,
        requested: bool,
    ) -> Option<Decision> {
        let direction = message.direction();
        let (rx, waiting) = loop {
            // Created before the check, so a release in between still wakes it.
            let released = self.capacity.notified();
            {
                let mut state = self.lock();
                let enabled = requested
                    || match direction {
                        MessageDirection::Request => state.requests,
                        MessageDirection::Response => state.responses,
                    };
                if !enabled {
                    return None;
                }
                if !requested
                    && let Some((_, query)) = &state.filter
                    && !query.matches_live(LiveView::new(
                        Some(ctx),
                        Some(request),
                        response,
                        &state.scope,
                    ))
                {
                    return None;
                }
                if state.pending.len() < state.max_pending {
                    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                    let (tx, rx) = oneshot::channel();
                    let item = PendingItem {
                        id,
                        exchange_id: ctx.exchange_id,
                        direction,
                        context: ctx.clone(),
                        message: message.clone(),
                        intercept_response: false,
                    };
                    state.pending.insert(id, Entry { item, tx });
                    break (rx, Waiting(self, id));
                }
                if state.full_behavior == FullBehavior::PassThrough {
                    return None;
                }
            }
            released.await;
        };
        self.emit_changed();
        let timeout = self.lock().timeout;
        let decision = match timeout {
            Some(duration) => tokio::time::timeout(duration, rx)
                .await
                .ok()
                .and_then(Result::ok),
            None => rx.await.ok(),
        };
        drop(waiting);
        decision.or(Some(Decision::Forward))
    }

    fn response_requested(&self, exchange_id: ExchangeId) -> bool {
        self.lock().response_for.remove(&exchange_id)
    }
}

impl ProxyHooks for InterceptQueue {
    fn name(&self) -> &str {
        "intercept"
    }
    fn wants_requests(&self) -> bool {
        self.requests_enabled()
    }
    fn wants_responses(&self) -> bool {
        self.responses_enabled()
    }
    fn wants_request_body(&self) -> bool {
        let state = self.lock();
        state.responses
            && state
                .filter
                .as_ref()
                .is_some_and(|(_, q)| q.reads_request_body())
    }
    fn wants_response_to(&self, ctx: &HookContext) -> bool {
        let state = self.lock();
        state.responses || state.response_for.contains(&ctx.exchange_id)
    }

    fn on_request<'a>(
        &'a self,
        ctx: &'a HookContext,
        request: &'a mut ParsedRequest,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            // Held as text people can read; an untouched message goes out as
            // it was received.
            let mut shown = request.clone();
            decode_in_place(&mut shown.headers, &mut shown.body);
            let Some(decision) = self
                .pause(ctx, request, None, InterceptMessage::Request(shown), false)
                .await
            else {
                return HookAction::Continue;
            };
            match decision {
                Decision::Forward => HookAction::Continue,
                Decision::Drop => HookAction::Drop,
                Decision::ForwardEdited(InterceptMessage::Request(edited)) => {
                    *request = edited;
                    HookAction::Continue
                }
                Decision::ForwardEdited(_) => HookAction::Drop,
            }
        })
    }

    fn on_response<'a>(
        &'a self,
        ctx: &'a HookContext,
        request: &'a ParsedRequest,
        response: &'a mut ParsedResponse,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            let requested = self.response_requested(ctx.exchange_id);
            let mut shown = response.clone();
            decode_in_place(&mut shown.headers, &mut shown.body);
            let Some(decision) = self
                .pause(
                    ctx,
                    request,
                    Some(response),
                    InterceptMessage::Response(shown),
                    requested,
                )
                .await
            else {
                return HookAction::Continue;
            };
            match decision {
                Decision::Forward => HookAction::Continue,
                Decision::Drop => HookAction::Drop,
                Decision::ForwardEdited(InterceptMessage::Response(edited)) => {
                    *response = edited;
                    HookAction::Continue
                }
                Decision::ForwardEdited(_) => HookAction::Drop,
            }
        })
    }
}

impl crate::engine::EngineHandle {
    pub fn register_intercept(&self, queue: Arc<InterceptQueue>) -> crate::engine::HookId {
        self.register_hook(queue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ProxyHooks;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn context() -> HookContext {
        HookContext {
            listener_id: 1,
            exchange_id: ExchangeId::from_raw(1),
            client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234),
            scheme: "http",
            host: "example.test".into(),
            port: 80,
            authority: "example.test".into(),
        }
    }

    #[tokio::test]
    async fn pause_edit_forward_and_second_decision_fails() {
        let queue = Arc::new(InterceptQueue::new(2));
        queue.set_requests(true);
        let ctx = context();
        let request =
            ParsedRequest::parse(b"GET / HTTP/1.1\r\nHost: example.test\r\n\r\n").unwrap();
        let queue_task = queue.clone();
        let future = tokio::spawn(async move {
            let mut request = request;
            let result = queue_task.on_request(&ctx, &mut request).await;
            (result, request)
        });
        tokio::task::yield_now().await;
        let item = queue.pending().pop().unwrap();
        let edited =
            ParsedRequest::parse(b"GET /changed HTTP/1.1\r\nHost: example.test\r\n\r\n").unwrap();
        queue
            .decide(
                item.id,
                Decision::ForwardEdited(InterceptMessage::Request(edited)),
            )
            .unwrap();
        assert!(queue.decide(item.id, Decision::Forward).is_err());
        let (action, request) = future.await.unwrap();
        assert_eq!(action, HookAction::Continue);
        assert_eq!(request.target, "/changed");
    }

    #[tokio::test]
    async fn disabling_requests_releases_pending() {
        let queue = Arc::new(InterceptQueue::new(1));
        queue.set_requests(true);
        let ctx = context();
        let request = ParsedRequest::parse(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        let queue_task = queue.clone();
        let future = tokio::spawn(async move {
            let mut request = request;
            queue_task.on_request(&ctx, &mut request).await
        });
        tokio::task::yield_now().await;
        assert_eq!(queue.pending().len(), 1);
        queue.set_requests(false);
        assert_eq!(future.await.unwrap(), HookAction::Continue);
    }

    async fn hold(queue: &Arc<InterceptQueue>, raw: &[u8]) -> tokio::task::JoinHandle<HookAction> {
        let (queue, mut request) = (queue.clone(), ParsedRequest::parse(raw).unwrap());
        let task = tokio::spawn(async move { queue.on_request(&context(), &mut request).await });
        tokio::task::yield_now().await;
        task
    }

    #[tokio::test]
    async fn abandoned_and_timed_out_messages_leave_the_queue() {
        let queue = Arc::new(InterceptQueue::new(2));
        queue.set_requests(true);
        let task = hold(&queue, b"GET / HTTP/1.1\r\n\r\n").await;
        assert_eq!(queue.pending().len(), 1);
        task.abort();
        let _ = task.await;
        assert!(queue.pending().is_empty());
        queue.set_auto_forward_timeout(Some(Duration::from_millis(5)));
        let task = hold(&queue, b"GET / HTTP/1.1\r\n\r\n").await;
        assert_eq!(task.await.unwrap(), HookAction::Continue);
        assert!(queue.pending().is_empty());
    }

    #[tokio::test]
    async fn filters_use_the_query_language() {
        let queue = Arc::new(InterceptQueue::new(2));
        queue.set_requests(true);
        for (filter, held) in [
            ("req.host eq example.test", true),
            ("req.ext eq js", true),
            ("req.path ~ \"^/a.*s$\"", true),
            ("not req.method eq GET", false),
            (
                "req.method eq POST or (req.query cont \"q=1\" and req.port eq 80)",
                false,
            ),
            ("req.header[\"x-t\"] eq 1", true),
            ("resp.status gte 200", false),
        ] {
            queue.set_filter(filter).unwrap();
            let task = hold(&queue, b"GET /app.js?q=1 HTTP/1.1\r\nX-T: 1\r\n\r\n").await;
            assert_eq!(queue.pending().len(), usize::from(held), "{filter}");
            queue.forward_all();
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn one_request_can_ask_for_its_response() {
        let queue = Arc::new(InterceptQueue::new(2));
        queue.set_requests(true);
        let task = hold(&queue, b"GET / HTTP/1.1\r\n\r\n").await;
        let id = queue.pending()[0].id;
        queue.set_intercept_response(id, true).unwrap();
        queue.decide(id, Decision::Forward).unwrap();
        task.await.unwrap();
        assert!(!queue.wants_responses() && queue.wants_response_to(&context()));
        let request = ParsedRequest::parse(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        let mut response = ParsedResponse::parse(b"HTTP/1.1 200 OK\r\n\r\nx").unwrap();
        let ctx = context();
        let held = queue.on_response(&ctx, &request, &mut response);
        tokio::select! {
            _ = held => panic!("response was not held"),
            _ = tokio::task::yield_now() => {}
        }
        assert!(!queue.wants_response_to(&context()));
    }

    #[tokio::test]
    async fn a_changed_filter_lets_every_waiting_message_go() {
        let queue = Arc::new(InterceptQueue::new(1));
        queue.set_requests(true);
        queue.set_full_behavior(FullBehavior::Wait);
        let held = hold(&queue, b"GET /held HTTP/1.1\r\n\r\n").await;
        let waiting = [
            hold(&queue, b"GET /a HTTP/1.1\r\n\r\n").await,
            hold(&queue, b"GET /b HTTP/1.1\r\n\r\n").await,
        ];
        queue.set_filter("req.method eq POST").unwrap();
        for task in waiting {
            let done = tokio::time::timeout(Duration::from_secs(2), task).await;
            assert_eq!(done.expect("still waiting").unwrap(), HookAction::Continue);
        }
        assert_eq!(queue.pending().len(), 1);
        queue.forward_all();
        held.await.unwrap();
    }

    #[tokio::test]
    async fn response_filters_see_the_original_encoding_headers() {
        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), Default::default());
        gz.write_all(b"a needle").unwrap();
        let mut raw = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\n".to_vec();
        raw.extend(gz.finish().unwrap());
        let queue = InterceptQueue::new(2);
        queue.set_responses(true);
        let (ctx, request) = (
            context(),
            ParsedRequest::parse(b"GET / HTTP/1.1\r\n\r\n").unwrap(),
        );
        for filter in [
            "resp.header[\"content-encoding\"] eq gzip",
            "resp.body cont needle",
        ] {
            queue.set_filter(filter).unwrap();
            let mut response = ParsedResponse::parse(&raw).unwrap();
            tokio::select! {
                biased;
                _ = queue.on_response(&ctx, &request, &mut response) => panic!("not held: {filter}"),
                _ = tokio::task::yield_now() => {}
            }
        }
        assert!(!queue.wants_request_body());
        queue.set_filter("req.body cont x").unwrap();
        assert!(queue.wants_request_body() && !queue.wants_requests());
    }

    #[tokio::test]
    async fn a_changed_scope_lets_excluded_messages_go() {
        let rules = |pattern: &str| {
            ScopeRules::new(vec![crate::ScopeRule {
                id: crate::ScopeRuleId(1),
                kind: crate::ScopeKind::In,
                pattern: crate::ScopePattern::parse(pattern).unwrap(),
                created_at_ms: 0,
            }])
        };
        let queue = Arc::new(InterceptQueue::new(1));
        queue.set_requests(true);
        queue.set_full_behavior(FullBehavior::Wait);
        queue.set_scope(rules("example.test"));
        queue.set_filter("scope eq in").unwrap();
        let held = hold(&queue, b"GET /held HTTP/1.1\r\n\r\n").await;
        let waiting = hold(&queue, b"GET /a HTTP/1.1\r\n\r\n").await;
        assert!(!waiting.is_finished());
        queue.set_scope(rules("other.test"));
        let done = tokio::time::timeout(Duration::from_secs(2), waiting).await;
        assert_eq!(done.expect("still waiting").unwrap(), HookAction::Continue);
        queue.forward_all();
        held.await.unwrap();
    }

    #[test]
    fn an_explicit_default_port_matches_as_in_history() {
        let request = ParsedRequest::parse(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        let query = Query::compile("req.port eq 80").unwrap();
        for (authority, matches) in [("example.test:80", true), ("example.test", false)] {
            let ctx = HookContext {
                authority: authority.into(),
                ..context()
            };
            let view = LiveView::new(Some(&ctx), Some(&request), None, &ScopeRules::default());
            assert_eq!(query.matches_live(view), matches, "{authority}");
        }
    }

    #[tokio::test]
    async fn held_ids_differ_between_queues() {
        let mut ids = Vec::new();
        for _ in 0..2 {
            let queue = Arc::new(InterceptQueue::new(1));
            queue.set_requests(true);
            let task = hold(&queue, b"GET / HTTP/1.1\r\n\r\n").await;
            ids.push(queue.pending()[0].id);
            queue.forward_all();
            task.await.unwrap();
        }
        assert_ne!(ids[0], ids[1]);
    }
}
