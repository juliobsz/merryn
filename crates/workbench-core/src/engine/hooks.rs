//! Request and response hook points in the proxy pipeline.
//!
//! Intercept, match & replace and similar tools implement [`ProxyHooks`] and
//! register it with [`EngineHandle::register_hook`](super::EngineHandle::register_hook).
//! Hooks run in registration order on every proxied exchange that starts
//! after registration:
//!
//! - **Request:** after the request head and its body (buffered up to
//!   [`HOOK_BODY_LIMIT`]) are recorded, before anything is sent upstream.
//! - **Response:** after the upstream response head and body (same limit)
//!   are recorded, before anything is forwarded to the client.
//!
//! A hook edits the message in place. When the message changed, the engine
//! stores the edited version as a derived revision (`applied_by` names the
//! hooks that changed it) and forwards the edit; the captured original stays
//! as evidence. [`HookAction::Drop`] ends the exchange as interrupted with
//! category `other`: a dropped request is never sent upstream and the client
//! receives a `502`, a dropped response is replaced by a `502`.
//!
//! A hook may wait indefinitely (for example for a user decision). The wait
//! is abandoned, and the hook future dropped, when the client disconnects or
//! the listener stops, so pausing never blocks shutdown. Messages whose body
//! exceeds [`HOOK_BODY_LIMIT`] and `text/event-stream` responses, which may
//! never end, stream through unchanged without the hook.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use crate::net::{ParsedRequest, ParsedResponse};
use crate::project::ExchangeId;

/// Largest body handed to hooks; larger messages stream through unhooked.
pub const HOOK_BODY_LIMIT: usize = 8 * 1024 * 1024;

/// What to do with a message after a hook ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookAction {
    /// Forward the (possibly edited) message.
    Continue,
    /// Drop the message: the exchange ends as interrupted.
    Drop,
}

/// Where a hooked message is going.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookContext {
    pub listener_id: u64,
    pub exchange_id: ExchangeId,
    pub client_addr: SocketAddr,
    /// `http` or `https`.
    pub scheme: &'static str,
    /// Upstream host and port the request is routed to. Editing the `Host`
    /// header does not reroute it.
    pub host: String,
    pub port: u16,
    /// Authority as recorded with the exchange; keeps an explicit default
    /// port.
    pub authority: String,
}

pub type HookFuture<'a> = Pin<Box<dyn Future<Output = HookAction> + Send + 'a>>;

/// Hook points of the proxy pipeline. Every method has a no-op default.
pub trait ProxyHooks: Send + Sync {
    /// Short name stored as `applied_by` on derived revisions.
    fn name(&self) -> &str;

    /// Whether `on_request` should run (buffering requests costs memory).
    fn wants_requests(&self) -> bool {
        true
    }

    /// Whether `on_response` reads the request's body, which is otherwise
    /// only kept for hooks that want requests.
    fn wants_request_body(&self) -> bool {
        false
    }

    /// Whether `on_response` should run.
    fn wants_responses(&self) -> bool {
        true
    }

    /// Whether `on_response` should run for one exchange. Asked after the
    /// request hooks ran, so a decision on the request can opt in.
    fn wants_response_to(&self, _ctx: &HookContext) -> bool {
        self.wants_responses()
    }

    /// Called with the request as received (origin-form target, original
    /// headers including hop-by-hop ones, decoded transfer framing).
    fn on_request<'a>(
        &'a self,
        _ctx: &'a HookContext,
        _request: &'a mut ParsedRequest,
    ) -> HookFuture<'a> {
        Box::pin(async { HookAction::Continue })
    }

    /// Called with the response as received; `request` is what was sent.
    fn on_response<'a>(
        &'a self,
        _ctx: &'a HookContext,
        _request: &'a ParsedRequest,
        _response: &'a mut ParsedResponse,
    ) -> HookFuture<'a> {
        Box::pin(async { HookAction::Continue })
    }
}

/// Registration handle returned by `register_hook`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HookId(pub(crate) u64);

/// Snapshot of registered hooks taken when an exchange starts.
pub(crate) type HookList = Arc<Vec<(HookId, Arc<dyn ProxyHooks>)>>;

/// Outcome of running every hook on a message.
pub(crate) struct HookRun {
    pub(crate) action: HookAction,
    /// Names of hooks that changed the message, comma separated; `None` if
    /// unchanged.
    pub(crate) applied_by: Option<String>,
    /// Name of the hook that dropped it.
    pub(crate) dropped_by: Option<String>,
}

pub(crate) async fn run_request_hooks(
    hooks: &HookList,
    ctx: &HookContext,
    request: &mut ParsedRequest,
) -> HookRun {
    let mut changed = Vec::new();
    for (_, hook) in hooks.iter().filter(|(_, h)| h.wants_requests()) {
        let before = request.clone();
        let action = hook.on_request(ctx, request).await;
        if *request != before {
            changed.push(hook.name().to_string());
        }
        if action == HookAction::Drop {
            return HookRun {
                action,
                applied_by: (!changed.is_empty()).then(|| changed.join(",")),
                dropped_by: Some(hook.name().to_string()),
            };
        }
    }
    HookRun {
        action: HookAction::Continue,
        applied_by: (!changed.is_empty()).then(|| changed.join(",")),
        dropped_by: None,
    }
}

pub(crate) async fn run_response_hooks(
    hooks: &HookList,
    ctx: &HookContext,
    request: &ParsedRequest,
    response: &mut ParsedResponse,
) -> HookRun {
    let mut changed = Vec::new();
    for (_, hook) in hooks.iter().filter(|(_, h)| h.wants_response_to(ctx)) {
        let before = response.clone();
        let action = hook.on_response(ctx, request, response).await;
        if *response != before {
            changed.push(hook.name().to_string());
        }
        if action == HookAction::Drop {
            return HookRun {
                action,
                applied_by: (!changed.is_empty()).then(|| changed.join(",")),
                dropped_by: Some(hook.name().to_string()),
            };
        }
    }
    HookRun {
        action: HookAction::Continue,
        applied_by: (!changed.is_empty()).then(|| changed.join(",")),
        dropped_by: None,
    }
}
