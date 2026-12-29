//! The engine's `RequestSender` (raw and normalized sends recorded by
//! source, concurrently with capture) and the proxy hook points (edits stored
//! as derived revisions, paused hooks that never hang).

mod engine_support;

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use engine_support::*;
use workbench_core::engine::{DnsOverride, HookFuture, TlsOptions};
use workbench_core::net::{
    OutboundRequest, ParsedRequest, ParsedResponse, RequestSender, RequestSource, SendError,
    SendOptions, Target,
};
use workbench_core::{
    CaptureConfig, ErrorCategory, ExchangeId, ExchangeState, HookAction, HookContext, ListOrder,
    MessageDirection, ProxyHooks, ProxySettings, SendMeta,
};

fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(fut)
}

fn outbound(target: Target, raw: &[u8], source: RequestSource, raw_mode: bool) -> OutboundRequest {
    OutboundRequest {
        target,
        raw: raw.to_vec(),
        source,
        options: SendOptions {
            raw: raw_mode,
            ..SendOptions::default()
        },
    }
}

/// Raw and normalized sends work while a listener captures, are recorded
/// with their source in one exchange each, and hundreds can run at once.
#[test]
fn sender_records_raw_and_normalized_sends_while_capturing() {
    let mut env = Env::new("sender");
    let origin = Origin::plain();
    let listener = env
        .core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;
    let engine = env.core.engine().unwrap();
    let sender: Arc<dyn RequestSender> = Arc::new(engine.clone());
    let target = Target::new("127.0.0.1", origin.addr.port(), false);

    // Capture keeps working alongside the sends.
    let proxied = thread::spawn(move || {
        proxy_request(
            listener,
            &format!(
                "GET http://{0}/proxied HTTP/1.1\r\nHost: {0}\r\nConnection: close\r\n\r\n",
                origin.addr
            ),
        )
    });

    // Raw: bytes exactly as written, even with a lying Content-Length.
    let raw =
        b"POST /raw HTTP/1.1\r\nHost: raw.test\r\nX-Odd:  spaced \r\nContent-Length: 3\r\n\r\nabc";
    let response =
        block_on(sender.send(outbound(target.clone(), raw, RequestSource::Replay, true))).unwrap();
    let parsed = response.parsed().unwrap();
    assert_eq!(parsed.status, 200);
    assert_eq!(parsed.body, b"echo:/raw");
    let raw_id = ExchangeId::from_i64(response.exchange_id.expect("recorded"));

    // Normalized: absolute-form target, no Host, no Content-Length.
    let response = block_on(
        sender.send(outbound(
            target.clone(),
            format!(
                "PUT http://127.0.0.1:{}/norm?x=1 HTTP/1.1\r\nX-A: 1\r\n\r\nbody",
                origin.addr.port()
            )
            .as_bytes(),
            RequestSource::Replay,
            false,
        )),
    )
    .unwrap();
    assert_eq!(response.parsed().unwrap().body, b"echo:/norm?x=1");
    let norm_id = ExchangeId::from_i64(response.exchange_id.unwrap());
    assert_eq!(proxied.join().unwrap().body, b"echo:/proxied");

    let seen = origin.seen();
    let raw_seen = seen
        .iter()
        .find(|s| s.head.starts_with("POST /raw"))
        .unwrap();
    assert!(raw_seen.head.contains("X-Odd:  spaced \r\n"), "byte exact");
    assert_eq!(raw_seen.body, b"abc");
    let norm_seen = seen
        .iter()
        .find(|s| s.head.starts_with("PUT /norm?x=1 HTTP/1.1"))
        .unwrap();
    assert_eq!(
        header(&norm_seen.head, "host").as_deref(),
        Some(&*format!("127.0.0.1:{}", origin.addr.port()))
    );
    assert_eq!(
        header(&norm_seen.head, "content-length").as_deref(),
        Some("4")
    );
    assert_eq!(norm_seen.body, b"body");

    for (id, method) in [(raw_id, "POST"), (norm_id, "PUT")] {
        let detail = env.core.read_exchange(id).unwrap();
        assert_eq!(detail.summary.source, "replay");
        assert_eq!(detail.summary.scheme.as_deref(), Some("http"));
        assert_eq!(detail.summary.method, method);
        assert_eq!(detail.summary.state, ExchangeState::Complete);
        assert_eq!(detail.summary.connection_id, None);
        let response = detail.response.unwrap();
        assert_eq!(response.status_code, Some(200));
        assert!(env.body(response.body.unwrap().id).starts_with(b"echo:/"));
    }
    let raw_detail = env.core.read_exchange(raw_id).unwrap();
    assert_eq!(env.body(raw_detail.request.body.unwrap().id), b"abc");

    // Hundreds of concurrent sends.
    const N: usize = 200;
    let started = Instant::now();
    let results = block_on(async {
        let mut set = tokio::task::JoinSet::new();
        for i in 0..N {
            let sender = Arc::clone(&sender);
            let target = target.clone();
            set.spawn(async move {
                sender
                    .send(outbound(
                        target,
                        format!("GET /fuzz/{i} HTTP/1.1\r\nHost: fuzz.test\r\n\r\n").as_bytes(),
                        RequestSource::Fuzzer,
                        false,
                    ))
                    .await
            });
        }
        let mut ok = 0;
        while let Some(result) = set.join_next().await {
            if result.unwrap().is_ok() {
                ok += 1;
            }
        }
        ok
    });
    assert_eq!(results, N);
    assert!(started.elapsed() < Duration::from_secs(30));
    let fuzz = env
        .core
        .list_exchanges_by_source("fuzzer", ListOrder::Descending, None, None)
        .unwrap();
    assert_eq!(fuzz.len(), N);
    assert!(fuzz.iter().all(|s| s.state == ExchangeState::Complete));
    assert_eq!(
        env.core
            .list_exchanges_by_source("replay", ListOrder::Descending, None, None)
            .unwrap()
            .len(),
        2
    );
    let proxied: Vec<_> = env
        .core
        .list_exchanges_by_source("proxy", ListOrder::Descending, None, None)
        .unwrap();
    assert_eq!(proxied.len(), 1);

    // Unrecorded sends leave no row; provenance is kept with `send_with`.
    let mut quiet = outbound(
        target.clone(),
        b"GET /quiet HTTP/1.1\r\nHost: q\r\n\r\n",
        RequestSource::Scanner,
        false,
    );
    quiet.options.record = false;
    assert_eq!(block_on(sender.send(quiet)).unwrap().exchange_id, None);
    let replayed = block_on(engine.send_with(
        outbound(
            target,
            b"GET /again HTTP/1.1\r\nHost: q\r\n\r\n",
            RequestSource::Replay,
            false,
        ),
        SendMeta {
            source_ref: Some("tab-3".into()),
            origin_exchange_id: Some(raw_id),
        },
    ))
    .unwrap()
    .unwrap();
    let origin_row = env
        .core
        .open_reader()
        .unwrap()
        .read_exchange_origin(ExchangeId::from_i64(replayed.exchange_id.unwrap()))
        .unwrap();
    assert_eq!(origin_row.source_ref.as_deref(), Some("tab-3"));
    assert_eq!(origin_row.origin_exchange_id, Some(raw_id));

    let report = env.core.stop_capture().unwrap().unwrap();
    assert!(report.is_clean(), "{report:?}");
}

/// TLS sends validate upstream certificates unless told to ignore errors,
/// in which case the category is recorded. Failed sends are recorded too.
#[test]
fn sender_tls_strict_and_ignore_errors_and_failures() {
    let mut env = Env::new("sender-tls");
    let pki = Pki::new("sender origin root");
    let (chain, key) = pki.leaf(&["api.sender.test"]);
    let origin = Origin::tls(chain, key);
    let engine = env.core.engine().unwrap();
    engine
        .set_settings(ProxySettings {
            dns_overrides: vec![DnsOverride {
                host: "api.sender.test".into(),
                address: "127.0.0.1".parse().unwrap(),
            }],
            tls: TlsOptions {
                trust_native_roots: false,
                ..TlsOptions::default()
            },
            ..ProxySettings::default()
        })
        .unwrap();
    let target = Target::new("api.sender.test", origin.addr.port(), true);
    let request = b"GET /tls HTTP/1.1\r\n\r\n";

    let mut strict = outbound(target.clone(), request, RequestSource::Scanner, false);
    strict.options.ignore_tls_errors = false;
    match block_on(engine.send(strict)) {
        Err(SendError::Tls(detail)) => assert!(detail.contains("unknown_issuer"), "{detail}"),
        other => panic!("expected a TLS failure, got {other:?}"),
    }
    let ignoring = block_on(engine.send(outbound(
        target.clone(),
        request,
        RequestSource::Scanner,
        false,
    )))
    .unwrap();
    assert_eq!(ignoring.parsed().unwrap().body, b"echo:/tls");

    let unreachable = Target::new("127.0.0.1", 1, false);
    assert!(matches!(
        block_on(engine.send(outbound(
            unreachable,
            request,
            RequestSource::Scanner,
            false
        ))),
        Err(SendError::Connect(_))
    ));

    let rows = env
        .core
        .list_exchanges_by_source("scanner", ListOrder::Ascending, None, None)
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].state, ExchangeState::Failed);
    assert_eq!(
        rows[0].error_category,
        Some(ErrorCategory::UpstreamConnectFailed)
    );
    assert_eq!(rows[1].state, ExchangeState::Complete);
    assert_eq!(rows[1].scheme.as_deref(), Some("https"));
    assert!(
        rows[1]
            .terminal_reason
            .as_deref()
            .unwrap()
            .contains("unknown_issuer accepted"),
        "{:?}",
        rows[1].terminal_reason
    );
    assert_eq!(
        rows[2].error_category,
        Some(ErrorCategory::UpstreamConnectFailed)
    );
    // Normalized mode added the Host header for the TLS target.
    let host = header(&origin.seen()[0].head, "host").unwrap();
    assert_eq!(host, format!("api.sender.test:{}", origin.addr.port()));
}

/// Rewrites the request and the response.
struct EditHook;

impl ProxyHooks for EditHook {
    fn name(&self) -> &str {
        "test-edit"
    }

    fn on_request<'a>(
        &'a self,
        ctx: &'a HookContext,
        request: &'a mut ParsedRequest,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            assert_eq!(ctx.scheme, "http");
            if request.target == "/drop" {
                return HookAction::Drop;
            }
            request.target = "/edited?by=hook".to_string();
            request.headers.set("X-Edited", "yes");
            request.body = b"rewritten body".to_vec();
            HookAction::Continue
        })
    }

    fn on_response<'a>(
        &'a self,
        _ctx: &'a HookContext,
        request: &'a ParsedRequest,
        response: &'a mut ParsedResponse,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            assert_eq!(request.target, "/edited?by=hook");
            response.headers.set("X-Response-Edited", "1");
            response.body.extend_from_slice(b" +hooked");
            HookAction::Continue
        })
    }
}

/// A hook's edits reach the origin and the client; the captured originals
/// stay and the edits are stored as derived revisions.
#[test]
fn hook_edits_are_forwarded_and_stored_as_derived_revisions() {
    let mut env = Env::new("hook-edit");
    let origin = Origin::plain();
    let listener = env
        .core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;
    let engine = env.core.engine().unwrap();
    let id = engine.register_hook(Arc::new(EditHook));

    let reply = proxy_request(
        listener,
        &format!(
            "POST http://{0}/original HTTP/1.1\r\nHost: {0}\r\nContent-Length: 13\r\nConnection: close\r\n\r\noriginal body",
            origin.addr
        ),
    );
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, b"echo:/edited?by=hook +hooked");
    assert_eq!(
        header(&reply.head, "x-response-edited").as_deref(),
        Some("1")
    );
    let seen = origin.seen();
    assert!(
        seen[0].head.starts_with("POST /edited?by=hook HTTP/1.1"),
        "{}",
        seen[0].head
    );
    assert_eq!(header(&seen[0].head, "x-edited").as_deref(), Some("yes"));
    assert_eq!(
        header(&seen[0].head, "content-length").as_deref(),
        Some("14")
    );
    assert_eq!(seen[0].body, b"rewritten body");

    // Dropped requests never reach the origin.
    let dropped = proxy_request(
        listener,
        &format!(
            "GET http://{0}/drop HTTP/1.1\r\nHost: {0}\r\nConnection: close\r\n\r\n",
            origin.addr
        ),
    );
    assert_eq!(dropped.status, 502);
    assert_eq!(origin.seen().len(), 1);

    let rows = env.wait_settled(2);
    let detail = env.core.read_exchange(rows[0].id).unwrap();
    assert_eq!(detail.summary.path, "/original", "the original stays");
    assert_eq!(
        env.body(detail.request.body.as_ref().unwrap().id),
        b"original body"
    );
    assert_eq!(
        env.body(detail.response.as_ref().unwrap().body.as_ref().unwrap().id),
        b"echo:/edited?by=hook"
    );
    let revisions = env.core.list_revisions(rows[0].id).unwrap();
    assert_eq!(revisions.len(), 4, "{revisions:#?}");
    let edited_request = &revisions[1];
    assert_eq!(edited_request.direction, MessageDirection::Request);
    assert_eq!(edited_request.source_revision_id, Some(detail.request.id));
    assert_eq!(edited_request.applied_by.as_deref(), Some("test-edit"));
    assert_eq!(edited_request.method.as_deref(), Some("POST"));
    assert_eq!(edited_request.target.as_deref(), Some("/edited?by=hook"));
    assert_eq!(
        env.body(edited_request.body.as_ref().unwrap().id),
        b"rewritten body"
    );
    let edited_response = &revisions[3];
    assert_eq!(edited_response.direction, MessageDirection::Response);
    assert_eq!(edited_response.applied_by.as_deref(), Some("test-edit"));
    assert_eq!(
        env.body(edited_response.body.as_ref().unwrap().id),
        b"echo:/edited?by=hook +hooked"
    );
    assert_eq!(rows[1].state, ExchangeState::Interrupted);
    assert_eq!(rows[1].error_category, Some(ErrorCategory::Other));
    assert!(
        rows[1]
            .terminal_reason
            .as_deref()
            .unwrap()
            .contains("dropped by test-edit")
    );

    // Unregistered hooks no longer run.
    assert!(engine.unregister_hook(id));
    let plain = proxy_request(
        listener,
        &format!(
            "GET http://{0}/after HTTP/1.1\r\nHost: {0}\r\nConnection: close\r\n\r\n",
            origin.addr
        ),
    );
    assert_eq!(plain.body, b"echo:/after");
    env.core.stop_capture().unwrap();
}

/// Marks responses to requests whose body says so, without editing requests,
/// and removes the length of HEAD responses.
struct ResponseOnlyHook;

impl ProxyHooks for ResponseOnlyHook {
    fn name(&self) -> &str {
        "test-response-only"
    }
    fn wants_requests(&self) -> bool {
        false
    }
    fn wants_request_body(&self) -> bool {
        true
    }
    fn on_response<'a>(
        &'a self,
        _ctx: &'a HookContext,
        request: &'a ParsedRequest,
        response: &'a mut ParsedResponse,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            if request.method == "HEAD" {
                response.headers.remove("content-length");
            }
            if request.body == b"needle" {
                response.headers.set("X-Matched", "1");
            }
            HookAction::Continue
        })
    }
}

#[test]
fn response_hooks_can_read_the_request_body_and_remove_a_head_length() {
    let mut env = Env::new("hook-response-only");
    let origin = Origin::plain();
    let addr = origin.addr;
    let listener = env
        .core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;
    env.core
        .engine()
        .unwrap()
        .register_hook(Arc::new(ResponseOnlyHook));
    let reply = proxy_request(
        listener,
        &format!(
            "POST http://{addr}/ HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 6\r\nConnection: close\r\n\r\nneedle"
        ),
    );
    assert_eq!(header(&reply.head, "x-matched").as_deref(), Some("1"));
    assert_eq!(origin.seen()[0].body, b"needle");

    let bare = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = bare.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = bare.accept().unwrap();
        read_head(&mut stream).unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1234\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    let mut client = connect(listener);
    write!(
        client,
        "HEAD http://{addr}/ HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let head = read_head(&mut client).unwrap();
    assert_ne!(
        header(&head, "content-length").as_deref(),
        Some("1234"),
        "{head}"
    );
    server.join().unwrap();
    env.core.stop_capture().unwrap();
}

/// Holds every request until its future is dropped.
struct PauseHook {
    entered: Mutex<mpsc::Sender<()>>,
    dropped: Arc<AtomicBool>,
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl ProxyHooks for PauseHook {
    fn name(&self) -> &str {
        "intercept"
    }

    fn on_request<'a>(
        &'a self,
        _ctx: &'a HookContext,
        _request: &'a mut ParsedRequest,
    ) -> HookFuture<'a> {
        let flag = DropFlag(Arc::clone(&self.dropped));
        let _ = self.entered.lock().unwrap().send(());
        Box::pin(async move {
            let _flag = flag;
            std::future::pending::<()>().await;
            HookAction::Continue
        })
    }
}

/// A request paused by a hook is released (and recorded as cancelled by the
/// client) when the client disconnects, and a paused hook never holds up a
/// listener stop.
#[test]
fn paused_hook_survives_client_disconnect_and_stop() {
    let mut env = Env::new("hook-pause");
    let origin = Origin::plain();
    let mut config = CaptureConfig::loopback(0);
    config.drain_timeout = Duration::from_secs(5);
    let listener = env.core.start_capture(config).unwrap().bind_addr;
    let (entered_tx, entered) = mpsc::channel();
    let dropped = Arc::new(AtomicBool::new(false));
    env.core
        .engine()
        .unwrap()
        .register_hook(Arc::new(PauseHook {
            entered: Mutex::new(entered_tx),
            dropped: Arc::clone(&dropped),
        }));

    // Client disconnect while paused.
    let mut client = connect(listener);
    write!(
        client,
        "GET http://{0}/held HTTP/1.1\r\nHost: {0}\r\n\r\n",
        origin.addr
    )
    .unwrap();
    entered.recv_timeout(IO_TIMEOUT).expect("hook entered");
    drop(client);
    assert!(
        wait_until(|| dropped.load(Ordering::Acquire)),
        "hook future dropped"
    );
    let rows = env.wait_settled(1);
    assert_eq!(rows[0].state, ExchangeState::Interrupted);
    assert_eq!(rows[0].error_category, Some(ErrorCategory::ClientCancelled));
    assert!(origin.seen().is_empty(), "never forwarded");

    // Stop while paused: prompt, well inside the drain timeout.
    dropped.store(false, Ordering::Release);
    let mut client = connect(listener);
    write!(
        client,
        "GET http://{0}/held-at-stop HTTP/1.1\r\nHost: {0}\r\n\r\n",
        origin.addr
    )
    .unwrap();
    entered
        .recv_timeout(IO_TIMEOUT)
        .expect("hook entered again");
    let started = Instant::now();
    let report = env.core.stop_capture().unwrap().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert!(dropped.load(Ordering::Acquire));
    assert!(report.drained_cleanly, "{report:?}");
    let reply = read_reply(&mut client);
    assert_eq!(reply.status, 503);
    let rows = env.wait_settled(2);
    assert_eq!(rows[1].state, ExchangeState::Interrupted);
    assert_eq!(rows[1].error_category, Some(ErrorCategory::Shutdown));
    assert!(origin.seen().is_empty());
}
