# Proxy engine design

Analysis of the M0–M4 capture core and the plan to grow it into a full proxy. File and line references are to `crates/workbench-core/src` at commit 4b5e5f1.

## Today's pipeline

- **Start** (`capture/mod.rs:507-656`): validate config, `prepare_inspection` (one leaf per selected host), build a 2-worker tokio runtime, bind the `TcpListener`, spawn the `WriterThread` that takes ownership of the `Project`, build `ServerContext`, spawn `http1::run_accept_loop`.
- **Accept** (`capture/http1.rs:198-279`): one task per connection in a `JoinSet`; stop drains then aborts.
- **Per connection** (`http1.rs:281-360`): records a connection row, wraps the socket in `SharedTcp`/`HalfCloseIo`, serves hyper h1 with upgrades. `handle_request` (`:511`) → `tunnel::handle_connect` for CONNECT, else `resolve_target` → `forward_exchange` (`:547`).
- **CONNECT decision** (`capture/tunnel.rs:89-96`): matching selected `InspectionTarget` → `intercept::handle_inspected_connect` (TLS with per-host leaf, inner h1, 421 on host mismatch, forwards to configured loopback upstream). Otherwise an opaque relay storing metadata only.
- **Streaming** (`forward_started`, `http1.rs:652-941`): records the exchange first, dials plain or TLS (`:1248-1306`), hyper h1 client, pumps request and response bodies through `writer.append_body`, and `finish_exchange(wait_for_commit=true)` before the client sees EOF.
- **Writer** (`capture/writer.rs`): bounded mpsc with a byte semaphore, stall detection, one transaction per command, global `finalize_active_records` sweep when the last sender drops.
- **Events**: `CaptureEvent::{ExchangeRecorded, ExchangeUpdated, SessionFailed}` on a coalescing bus; `CaptureWake` is executor-agnostic; `WorkbenchCore::poll_capture_events` (`lib.rs:1159`).

## The blocker: ownership

Each capture session owns its own runtime, writer thread and the `Project`. While a listener runs nothing else can write, so Replay, the Fuzzer and a second listener can't coexist. Fix this first with an `engine/` module:

- `Engine` owns one tokio runtime, one long-lived writer thread and one event bus per open project, and hands out a cloneable `EngineHandle(Arc<…>)`.
- `WorkbenchCore` replaces `capture: Option<ActiveCapture>` with `engine: Option<Engine>`, started lazily on first network use and stopped on project close (keeps the direct `core.begin_exchange` test APIs working).
- Handle methods return `oneshot::Receiver`s or futures that don't need a tokio context, so GPUI can await them.
- Each tool adds its own `impl EngineHandle` block in its own module, so `lib.rs` doesn't become a merge hotspot.
- Scope `finalize_active_records` to the records a listener created; a global sweep would mark in-flight replay or fuzz rows interrupted when one listener stops.
- Tool metadata (rules, sessions, environments) writes through short-lived side connections, as annotations (`project/mod.rs:1010-1050`) and scope changes already do. Relax `project_mut` refusing during capture (`lib.rs:1764-1768`).

## Feature changes

- **Inspect every CONNECT host by default.** Replace `Inspection { hosts }` (`capture/intercept.rs:55-110`) with a session-wide `LeafIssuer` plus a bounded cache of per-host `Arc<ServerConfig>`. `tunnel.rs:89` becomes "unless the host is on the pass-through list". The upstream is the CONNECT authority dialled through the `Dialer`. Remove the 421 host check; keep `InspectionTarget` only as an optional host→address override. The CA key must stay loaded for the session.
- **Upstream trust.** `rustls-native-certs 0.8.5` is already in `Cargo.lock`. Add `UpstreamTlsConnector::system(extra_roots)` and an "ignore errors" verifier that runs `WebPkiServerVerifier`, records the failure category and accepts. Testing tools default to ignoring errors and record the category.
- **Listeners.** Delete the loopback-only checks (`capture/mod.rs:117-168`) behind an `allow_remote` flag. `is_self_target` (`http1.rs:497`) must treat `0.0.0.0`/`::` binds as matching. Several listeners share the engine's writer and runtime; each keeps its own shutdown, accept handle, drain and address.
- **Intercept and match & replace hook points.** Request: after `begin_exchange`, before building the upstream request (`http1.rs:731-760`). Response: after `send_request` returns (`:763`), before streaming (`:824`). Buffer bodies up to about 8 MiB for hooks that need them, and stream unchanged above that. Await intercept decisions with `select!` against shutdown and client reset; one `oneshot` per paused item makes a double decision impossible.
- **Derived revisions.** `message_revisions.source_revision_id` exists, but both inserts hard-code `NULL` (`project/exchange.rs:1316-1321`, `:1413-1418`). Add a derived-revision insert, a reader that lists every revision, and `method`, `target`, `applied_by` columns. Edited bodies use the existing `synthetic_unframed` layer. A dropped message is `interrupted` with category `other` and a reason (don't touch the CHECK constraints).
- **Dialer.** Only two dial sites exist: `http1.rs:1253-1257` and `tunnel.rs:160-163`. `Dialer::connect(host, port)` applies DNS overrides, then an HTTP (CONNECT) or SOCKS5 upstream proxy (`tokio-socks 0.5.3` is in the lockfile), and returns a `TcpStream`.
- **Invisible mode.** Plain HTTP already falls back to `Host`. For TLS: peek for `0x16`, read SNI/ALPN with `tokio_rustls::LazyConfigAcceptor`, issue a leaf for the SNI and reuse the inspected serve path with target `SNI:443`.
- **Outbound sends.** Nothing reusable exists. Add `outbound/raw.rs` (write the bytes exactly as given, parse the response with `httparse`: content-length, chunked and close-delimited) and a normalized path, and implement [`crate::net::RequestSender`] on the engine handle. Store a fully buffered exchange in one transaction with `Project::record_complete_exchange`; the current path costs about six transactions per exchange, which is too many for the fuzzer.
- **HTTP/2.** Enable hyper `http2` and hyper-util `server-auto` (`h2` is already locked). Advertise `h2, http/1.1` on the leaf config and serve with the auto builder; keep the upstream on h1 at first. Skip `HalfCloseIo` for h2 and record a per-connection ordinal as the stream ID.
- **WebSocket.** Detect `Upgrade: websocket`, stop stripping `Upgrade`/`Connection` for it (`http1.rs:46-56`) and stop forcing `Connection: close` (`:738`). After the 101, relay both upgraded streams through a small RFC 6455 frame parser and store frames and messages. Strip `Sec-WebSocket-Extensions` so permessage-deflate is never negotiated.

## Storage

- One **v5** migration (`PROJECT_FORMAT_VERSION`, `migrate_to_current` in `project/mod.rs:1477-1524`) for existing tables: `exchanges.source TEXT NOT NULL DEFAULT 'proxy'`, `source_ref`, `origin_exchange_id`, `scheme` (backfilled from the connection protocol), the three revision columns, and an index on `(source, seq DESC)`. Validate enum-like values in Rust; no new CHECK constraints.
- New tool tables use the additive `CREATE TABLE IF NOT EXISTS` pattern (`project/saved_filters.rs:8-18`), one file per feature under `project/`, registered in one list. Derive the sitemap from `exchanges`; don't store it.

## Tests that conflict with the new behavior

| Invariant | Location | Decision |
| --- | --- | --- |
| Loopback-only bind | `capture/mod.rs:117-168`; `tests/http1_capture.rs` near line 803; desktop `capture.rs:24` | Relax behind `allow_remote` |
| Inspection only for `.test`/`.localhost`/loopback, mandatory roots, never platform store | `capture/inspect.rs:9-16, 228-295`; `tests/selected_host_inspection.rs` near line 748; `upstream_tls.rs:6-10, 267` | Relax; keep the explicit-roots matrix as one mode |
| Opaque by default | `tests/selected_host_inspection.rs` near line 687 | Flip; keep "pass-through stores zero content" (`tests/opaque_tunnel.rs`) for the pass-through list |
| Global finalize sweep | `writer.rs:858-870`, `exchange.rs:1069` | Scope it per listener |
| Strip `Upgrade`, force `Connection: close` | `http1.rs:46-56, 738` | Relax for WebSocket; reuse one upstream connection per client connection |
| `is_opaque_tunnel` = any CONNECT | `browse.rs:1583` | Fix the label for inspected rows |

## Engine API

Implemented on branch `ws/f-engine`. Everything below lives in `workbench-core`; pages and tools use it through `WorkbenchCore` or an `EngineHandle`.

### Lifecycle and ownership

- `engine::Engine` owns one multi-threaded Tokio runtime, one long-lived writer thread that owns the `Project`, and one event bus. `WorkbenchCore::engine()` starts it on first use (`start_capture` does too) and returns a cloneable `EngineHandle`; `WorkbenchCore::engine_handle()` returns it only if running. Closing or switching the project stops it (`Engine::shutdown(StopCause)` stops every listener, cancels outbound sends, sweeps anything still active and returns the project).
- While the engine runs, core write APIs (`begin_exchange`, `save_history_filter`, …) run on the writer thread, and reads go through WAL reader connections, so nothing is refused during capture. Trust jobs (create/regenerate CA) still require every listener to be stopped; they retire an idle engine, so tools must fetch a fresh handle afterwards (`EngineHandle::is_stopped()` tells).
- After a storage failure every listener stops admission (`EngineEvent::StorageFailed`); stopping the primary listener retires the whole engine so the next start gets a fresh writer.
- Each listener owns the records it creates. Stopping one listener drains or cancels only its streams and finalizes only its records (`Project::finalize_records`); outbound sends and other listeners are untouched.

### Handle

| Method | Purpose |
| --- | --- |
| `start_listener(CaptureConfig)` / `start_listener_blocking` | Bind a listener; returns `ListenerInfo { listener_id, bind_addr, invisible, .. }`. Non-loopback binds need `allow_remote`; `invisible` serves non-proxy-aware clients (plain HTTP by `Host`, TLS by SNI to `invisible_tls_port`). |
| `stop_listener(id, StopCause)` / `stop_listener_blocking` | Stop one listener; returns its `CaptureStopReport`. |
| `listeners()` | Running listeners. |
| `settings()` / `set_settings(ProxySettings)` / `apply_settings` | Read, validate + persist + apply, or apply without persisting. New connections and sends use the new snapshot; bound listeners are not rebound. |
| `register_hook(Arc<dyn ProxyHooks>) -> HookId` / `unregister_hook` | Hook points (below). |
| `subscribe() -> EngineEvents` / `wake()` | Event subscription (`recv().await` on any executor) and the core's coalescing wake. |
| `send_with(OutboundRequest, SendMeta)` and `impl RequestSender` | Outbound sends (below). |
| `record_derived_revision(DerivedRevision)` | Store an edited message from a tool. |
| `tool_store()` / `open_reader()` | Tool documents and snapshot reads. |
| `reload_ca()` | Forget the cached interception CA. |

Async methods return `tokio::sync::oneshot::Receiver`s or boxed futures that need no Tokio context (GPUI can await them). The `*_blocking` variants must not be called from the engine runtime. Tools can add their own `impl EngineHandle` block in their module.

### Settings (`engine::ProxySettings`, serde, persisted at tool-store `proxy.settings/current`)

- `listeners: Vec<ListenerSpec { bind, allow_remote, invisible, invisible_tls_port, auto_start }>` — what the UI offers; `CaptureConfig::from_spec` turns one into a runtime config (the UI decides when to start them).
- `pass_through: Vec<String>` — host patterns (`example.test`, `*.example.test`, `*`) whose `CONNECT` tunnels are relayed opaquely, storing no content.
- `upstream_proxy: Option<UpstreamProxy { kind: Http | Socks5, host, port, username, password, bypass }>` — every upstream socket (proxied, tunnels, sends) goes through it; HTTP proxies are always used with `CONNECT` (+ basic auth), SOCKS5 resolves names itself.
- `dns_overrides: Vec<DnsOverride { host, address }>` — host pattern → IP, applied before connecting (and before the upstream proxy).
- `client_certificates: Vec<ClientCertificate { host, cert_pem, key_pem }>` — mTLS identity for matching upstream hosts.
- `tls: TlsOptions { intercept (true), trust_native_roots (true), extra_roots_pem, ignore_upstream_errors (false) }`.

Interception: every `CONNECT` host is intercepted with a leaf from the project CA (bounded per-host cache), unless it matches `pass_through`, `intercept` is off, or the project has no usable CA (then tunnels pass through). Plain HTTP inside a tunnel is served too. Requests in an intercepted session always go to the `CONNECT` authority (the `Host` header does not reroute). `CaptureConfig::inspect` keeps the explicit host → local-origin overrides with their own roots. One upstream connection per client connection is reused for bodiless requests.

Upstream TLS validates against the OS roots plus `extra_roots_pem`. With `ignore_upstream_errors` (proxy) or `SendOptions::ignore_tls_errors` (sends, default on), invalid certificates are accepted and the failure category (`unknown_issuer`, `hostname_mismatch`, `expired`, …) is written into the exchange's terminal reason.

### Events (`engine::EngineEvent`)

`ExchangeRecorded { exchange_id, seq, listener_id, source }`, `ExchangeUpdated { exchange_id }` (response, body bytes, terminal state, derived revision), `ListenerStarted`, `ListenerStopped`, `StorageFailed { message }`, `Error { message }`. `EngineEvents::recv()` yields `Event`, `Lagged(n)` (re-read state) or `Closed`.

### Hooks (`engine::ProxyHooks`)

```rust
impl ProxyHooks for MyTool {
    fn name(&self) -> &str { "match-replace" }        // stored as applied_by
    fn wants_requests(&self) -> bool { true }
    fn wants_responses(&self) -> bool { false }
    fn on_request<'a>(&'a self, ctx: &'a HookContext, req: &'a mut ParsedRequest) -> HookFuture<'a> {
        Box::pin(async move { req.headers.set("X-Test", "1"); HookAction::Continue })
    }
}
```

- Hooks run in registration order on exchanges that start after registration. The request hook runs after the request (body buffered up to `HOOK_BODY_LIMIT` = 8 MiB) is recorded and before anything goes upstream; the response hook after the upstream response is recorded and before anything reaches the client. Larger bodies stream through unhooked.
- `HookContext { listener_id, exchange_id, client_addr, scheme, host, port }`. Requests have an origin-form target and the original headers (hop-by-hop included); edits are forwarded with hop-by-hop headers stripped and `Content-Length` recomputed. Editing `Host` does not reroute.
- An edited message is stored as a derived revision (`source_revision_id` → original, `applied_by` = names of the hooks that changed it); the original stays as evidence. `HookAction::Drop` ends the exchange as interrupted with category `other` and answers `502`.
- A hook may wait forever (intercept). The wait is abandoned and its future dropped when the client disconnects (recorded as `client_cancelled`) or the listener stops (`503`, then the listener's sweep records `shutdown`). Use one `oneshot` per paused item so a decision can only be made once.

### Outbound sender (`outbound`)

`EngineHandle` implements `net::RequestSender`; `send_with(request, SendMeta { source_ref, origin_exchange_id })` adds provenance. Sends run on the engine runtime with or without listeners, through the dialer and upstream TLS settings. Raw mode writes the bytes exactly; normalized mode rewrites absolute-form targets to origin form, adds `Host` and fixes `Content-Length`. Responses are read by `Content-Length`, chunked coding or connection close (interim 1xx skipped), bounded by `max_response_bytes` (then `truncated`/`limit_exceeded`). With `record` set, the exchange (or the failure: connect, TLS, timeout, I/O, protocol) is stored in one transaction with `source = RequestSource::as_str()` and `OutboundResponse::exchange_id` is set (`ExchangeId::from_i64`).

### Storage (schema v5)

- `exchanges.source` (`proxy` by default), `source_ref`, `origin_exchange_id`, `scheme` (`http`/`https`; `NULL` marks an opaque `CONNECT`, an intercepted one carries `https`), index `(source, seq DESC)`. `ExchangeSummary` gains `source` and `scheme`; `browse::is_opaque_tunnel` / `is_inspected_tunnel` label `CONNECT` rows.
- `message_revisions.method`, `target`, `applied_by` for derived revisions. `Project::record_derived_revision`, `list_revisions(exchange_id)` (also on `ProjectReader` and `WorkbenchCore`).
- `Project::record_complete_exchange(CompleteExchange)` stores a buffered exchange in one transaction; `begin_exchange_with_origin` sets provenance on streamed ones; `list_exchanges_by_source` and `read_exchange_origin` read it back.
- Tool store: additive table `tool_documents(collection, id, json, updated_at_ms)`. `ToolStore` (`WorkbenchCore::tool_store()`, `EngineHandle::tool_store()`, `Project::tool_store()`) offers typed `get/put/list/delete/clear` (serde_json) and raw JSON variants, each through a short-lived side connection, so tools can save while capture runs. Name collections after the tool (`intercept.rules`, `fuzzer.attacks`).
