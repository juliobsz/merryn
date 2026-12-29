//! End-to-end flows across tools: the real shell and pages, the real engine
//! and real local origins (plain HTTP, HTTPS with its own PKI, and a
//! WebSocket echo server), driven the way a user works and asserted on what
//! the pages show.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::table::TableDelegate;
use gpui_kit::test::{TestAppContextExt, TestWindowExt};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use workbench_core::https_fixture::{
    FIXTURE_RESPONSE_BODY, OriginLeaf, OriginPki, https_via_proxy,
};
use workbench_core::rules::{Matcher, Rule, RuleOperation, RulePart};
use workbench_core::{ExchangeState, ScopeKind, TrustStatus};

use super::replay::{Origin, json_ok};
use super::{Ui, WAIT, history_page, open, render, show, tool_page};
use crate::pages::PageId;
use crate::pages::findings::FindingsPage;
use crate::pages::intercept::InterceptPage;
use crate::pages::logger::LoggerPage;
use crate::pages::replay::ReplayPage;
use crate::pages::reports::ReportsPage;
use crate::pages::search::SearchPage;
use crate::pages::sitemap::SitemapPage;
use crate::pages::websockets::WebSocketsPage;
use crate::state::send_to::ExchangeAction;
use crate::state::{AppState, StartupProject};
use crate::test_support::Fixture;
use crate::widgets::message_editor::MessageBody;

/// Name the HTTPS origin's certificate is issued for; a DNS override
/// points it at the loopback origin.
const SECURE_HOST: &str = "secure.e2e.test";
const IO_TIMEOUT: Duration = Duration::from_secs(10);

// --- harness ----------------------------------------------------------------

async fn create(cx: &mut TestAppContext, name: &str) -> (Ui, Fixture) {
    let fixture = Fixture::empty(name);
    let ui = open(cx, Some(StartupProject::Create(fixture.path.clone())));
    until(&ui, cx, |s| s.project_open() && !s.project_busy()).await;
    (ui, fixture)
}

async fn until(ui: &Ui, cx: &mut TestAppContext, f: impl Fn(&AppState) -> bool + 'static) {
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| f(state.read(cx)))
        .await;
}

/// Starts the first listener on an ephemeral loopback port and returns it.
async fn start_listener(ui: &Ui, cx: &mut TestAppContext) -> SocketAddr {
    show(ui, cx, PageId::Proxy);
    ui.state.update(cx, |s, cx| {
        s.set_first_listener_bind("127.0.0.1:0");
        s.toggle_capture(cx);
    });
    until(ui, cx, |s| {
        s.running_listener_count() == 1 && !s.listeners_transitioning()
    })
    .await;
    ui.state
        .read_with(cx, |s, _| s.engine_listeners()[0].bind_addr)
}

async fn stop_listeners(ui: &Ui, cx: &mut TestAppContext) {
    ui.state.update(cx, |s, cx| s.stop_all_listeners(cx));
    until(ui, cx, |s| !s.any_listener_active()).await;
}

async fn close_and_reopen(ui: &Ui, cx: &mut TestAppContext, fixture: &Fixture) {
    ui.state.update(cx, |s, cx| s.close_project(cx));
    until(ui, cx, |s| !s.project_open() && !s.project_busy()).await;
    let path = fixture.path.clone();
    ui.state.update(cx, |s, cx| s.open_project(&path, cx));
    until(ui, cx, |s| {
        s.project_open() && !s.project_busy() && !s.history_loading()
    })
    .await;
}

/// Rows of the history table whose authority is `authority`.
fn row_index(s: &AppState, authority: &str) -> Option<usize> {
    (0..s.history_len()).find(|&i| s.history_row(i).is_some_and(|r| r.authority == authority))
}

fn complete_rows(s: &AppState, n: usize) -> bool {
    s.history_len() == n
        && (0..n).all(|i| {
            s.history_row(i)
                .is_some_and(|r| r.state == ExchangeState::Complete)
        })
}

// --- clients and origins ----------------------------------------------------

fn read_head(io: &mut impl Read) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match io.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => break,
        }
    }
    String::from_utf8_lossy(&head).into_owned()
}

fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (n, v) = line.split_once(':')?;
        n.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// Sends one absolute-form request through the proxy and returns the
/// response head and body.
pub(crate) fn http_via_proxy(
    proxy: SocketAddr,
    method: &str,
    origin: SocketAddr,
    path: &str,
    extra_headers: &str,
    body: &str,
) -> (String, String) {
    let mut io = TcpStream::connect_timeout(&proxy, IO_TIMEOUT).expect("connect proxy");
    io.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    write!(
        io,
        "{method} http://{origin}{path} HTTP/1.1\r\nHost: {origin}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    io.flush().unwrap();
    let head = read_head(&mut io);
    let len = header_value(&head, "content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    let _ = io.read_exact(&mut body);
    (head, String::from_utf8_lossy(&body).into_owned())
}

/// An HTTP origin that records every request it receives.
pub(crate) struct Recording {
    origin: Origin,
}

impl Recording {
    fn start() -> Self {
        Self {
            origin: Origin::start(json_ok),
        }
    }
    fn addr(&self) -> SocketAddr {
        self.origin.addr
    }
    fn requests(&self) -> Vec<String> {
        self.origin.requests()
    }
}

fn ws_accept(key: &str) -> String {
    use workbench_core::tools::codec::{Hash, Operation};
    let digest = Operation::Hash(Hash::Sha1)
        .apply(
            format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
            None,
        )
        .unwrap();
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// Reads one small frame; returns (opcode, payload).
fn read_frame(io: &mut impl Read) -> (u8, Vec<u8>) {
    let mut head = [0u8; 2];
    io.read_exact(&mut head).unwrap();
    let masked = head[1] & 0x80 != 0;
    let mut key = [0u8; 4];
    if masked {
        io.read_exact(&mut key).unwrap();
    }
    let mut payload = vec![0u8; (head[1] & 0x7f) as usize];
    io.read_exact(&mut payload).unwrap();
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= key[i % 4];
        }
    }
    (head[0] & 0x0f, payload)
}

fn write_frame(io: &mut impl Write, opcode: u8, payload: &[u8], mask: bool) {
    let key = [7u8, 1, 9, 3];
    io.write_all(&[
        0x80 | opcode,
        if mask { 0x80 } else { 0 } | payload.len() as u8,
    ])
    .unwrap();
    if mask {
        io.write_all(&key).unwrap();
        let masked: Vec<u8> = payload
            .iter()
            .enumerate()
            .map(|(i, b)| b ^ key[i % 4])
            .collect();
        io.write_all(&masked).unwrap();
    } else {
        io.write_all(payload).unwrap();
    }
    io.flush().unwrap();
}

/// A WebSocket origin that echoes every frame of one connection.
pub(crate) fn ws_echo_origin() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let Ok((mut io, _)) = listener.accept() else {
            return;
        };
        io.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let head = read_head(&mut io);
        let key = header_value(&head, "sec-websocket-key").unwrap_or_default();
        write!(
            io,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            ws_accept(key)
        )
        .unwrap();
        loop {
            let (op, payload) = read_frame(&mut io);
            write_frame(&mut io, op, &payload, false);
            if op == 8 {
                break;
            }
        }
    });
    addr
}

/// Opens a WebSocket through the proxy, exchanges `text` and closes.
pub(crate) fn websocket_via_proxy(proxy: SocketAddr, origin: SocketAddr, text: &str) -> String {
    let mut io = TcpStream::connect_timeout(&proxy, IO_TIMEOUT).unwrap();
    io.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    write!(
        io,
        "GET ws://{origin}/chat HTTP/1.1\r\nHost: {origin}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    )
    .unwrap();
    let head = read_head(&mut io);
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    write_frame(&mut io, 1, text.as_bytes(), true);
    let (op, echoed) = read_frame(&mut io);
    assert_eq!(op, 1);
    write_frame(&mut io, 8, &1000u16.to_be_bytes(), true);
    let (op, _) = read_frame(&mut io);
    assert_eq!(op, 8);
    String::from_utf8(echoed).unwrap()
}

fn header_rule(id: &str, name: &str, value: &str) -> Rule {
    Rule {
        id: id.into(),
        name: format!("Add {name}"),
        enabled: true,
        part: RulePart::RequestHeader,
        matcher: Matcher::Literal(String::new()),
        operation: RuleOperation::AddHeader {
            name: name.into(),
            value: value.into(),
        },
        case_insensitive: false,
        condition: None,
    }
}

// --- flows ------------------------------------------------------------------

/// Project → CA → listener → HTTP and HTTPS through the proxy → live rows,
/// message editors, a history query, the sitemap and body search.
#[gpui_kit::test]
async fn http_and_https_capture_flow_through_history_sitemap_and_search(cx: &mut TestAppContext) {
    let (ui, _fixture) = create(cx, "e2e-capture").await;
    let plain = Recording::start();
    let pki = OriginPki::generate("e2e").unwrap();
    let secure = pki.spawn_origin(SECURE_HOST, OriginLeaf::Valid).unwrap();
    let secure_authority = format!("{SECURE_HOST}:{}", secure.addr().port());

    // Create the project CA from the Proxy page.
    show(&ui, cx, PageId::Proxy);
    ui.state.update(cx, |s, cx| s.create_project_ca(cx));
    until(&ui, cx, |s| {
        matches!(s.snapshot().trust, TrustStatus::Ready { .. }) && !s.core.trust_busy()
    })
    .await;
    let ca_der = ui.state.read_with(cx, |s, _| {
        s.core
            .project_ca_identity()
            .unwrap()
            .unwrap()
            .certificate_der
    });

    // The HTTPS origin has its own root; its name resolves to loopback.
    ui.state.update(cx, |s, cx| {
        s.edit_proxy_draft(cx, |d| {
            d.dns = vec![(SECURE_HOST.into(), "127.0.0.1".into())];
            d.extra_roots_pem = pki.root_pem();
        });
        s.save_proxy_settings(cx);
    });
    until(&ui, cx, |s| !s.proxy.saving && !s.proxy.dirty()).await;
    ui.state.read_with(cx, |s, _| {
        assert!(s.proxy.errors.is_empty(), "{:?}", s.proxy.errors)
    });
    let proxy = start_listener(&ui, cx).await;

    let page = history_page(&ui, cx);
    let origin = plain.addr();
    let (head, body) = std::thread::spawn(move || {
        http_via_proxy(
            proxy,
            "GET",
            origin,
            "/plain?e2e=1",
            "Accept: application/json\r\n",
            "",
        )
    })
    .join()
    .unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(body.contains("\"path\":\"/plain?e2e=1\""), "{body}");
    let authority = secure_authority.clone();
    let reply = std::thread::spawn(move || {
        https_via_proxy(
            proxy,
            &authority,
            SECURE_HOST,
            &authority,
            &ca_der,
            "/secure/area?id=7",
        )
    })
    .join()
    .unwrap()
    .expect("HTTPS through the proxy");
    assert_eq!((reply.connect_status, reply.status), (200, 200));
    assert!(reply.body_matches_origin);
    assert_eq!(secure.requests(), 1);
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();

    // Both rows arrive live, newest first, with method, host and status.
    // HTTPS contributes the CONNECT inspection row as well as the decrypted
    // GET, so the live history contains three complete exchanges.
    until(&ui, cx, |s| complete_rows(s, 3)).await;
    render(&ui, cx);
    let (http_row, https_row) = ui.state.read_with(cx, |s, _| {
        let http = row_index(s, &origin.to_string()).expect("HTTP row");
        let https = row_index(s, &secure_authority).expect("HTTPS row");
        let r = s.history_row(http).unwrap();
        assert_eq!((r.method.as_str(), r.status_code), ("GET", Some(200)));
        assert_eq!(r.scheme.as_deref(), Some("http"));
        let r = s.history_row(https).unwrap();
        assert_eq!((r.method.as_str(), r.status_code), ("GET", Some(200)));
        assert_eq!(r.scheme.as_deref(), Some("https"));
        assert_eq!(r.path, "/secure/area?id=7");
        (http, https)
    });
    page.read_with(cx, |p, cx| {
        let table = p.table.read(cx).delegate();
        assert_eq!(table.rows_count(cx), 3);
    });

    // Selecting the HTTPS row shows both messages in the editors.
    let table = page.read_with(cx, |p, _| p.table.clone());
    table.update(cx, |t, cx| t.set_selected_row(https_row, cx));
    let probe = page.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        probe.read(cx).response.read(cx).message().is_some_and(
            |m| matches!(&m.body, MessageBody::Bytes { bytes, .. } if !bytes.is_empty()),
        )
    })
    .await;
    render(&ui, cx);
    page.read_with(cx, |p, cx| {
        let request = p.request.read(cx).message().unwrap();
        assert_eq!(request.start_line, "GET /secure/area?id=7 HTTP/1.1");
        let response = p.response.read(cx);
        assert_eq!(response.message().unwrap().start_line, "HTTP/1.1 200 OK");
        assert!(
            response
                .raw_text(cx)
                .contains(std::str::from_utf8(FIXTURE_RESPONSE_BODY).unwrap().trim())
        );
    });
    table.update(cx, |t, cx| t.set_selected_row(http_row, cx));
    let probe = page.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        probe
            .read(cx)
            .response
            .read(cx)
            .message()
            .is_some_and(|m| m.header("content-type") == Some("application/json"))
    })
    .await;
    page.read_with(cx, |p, cx| {
        assert!(
            p.response
                .read(cx)
                .pretty_text(cx)
                .contains("\"path\": \"/plain?e2e=1\"")
        );
    });

    // A history query narrows the table to the HTTPS row.
    ui.state.update(cx, |s, cx| {
        s.set_filter_text(
            format!("req.host eq \"{SECURE_HOST}\" and req.method eq GET"),
            cx,
        );
        s.apply_filter_text(cx);
    });
    until(&ui, cx, |s| {
        s.history_filter.is_some() && !s.history_loading() && s.history_len() == 1
    })
    .await;
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        assert!(s.filter_error.is_none(), "{:?}", s.filter_error);
        assert_eq!(s.history_row(0).unwrap().authority, secure_authority);
    });
    page.read_with(cx, |p, cx| {
        assert_eq!(p.table.read(cx).delegate().rows_count(cx), 1)
    });

    // The sitemap shows both hosts with their folders.
    let sitemap = tool_page::<SitemapPage>(&ui, cx, PageId::Sitemap);
    render(&ui, cx);
    let tree = sitemap.read_with(cx, |p, _| p.tree.clone());
    let secure_key = secure_authority.clone();
    tree.update(cx, |t, cx| {
        assert!(t.index_of(&origin.to_string().into()).is_some());
        let ix = t
            .index_of(&secure_key.clone().into())
            .expect("HTTPS host node");
        t.set_selected_index(Some(ix), cx);
    });
    render(&ui, cx);
    sitemap.read_with(cx, |p, cx| {
        let table = p.results.table.read(cx).delegate();
        assert!((0..table.rows_count(cx)).any(|row| {
            table
                .row(row, cx)
                .is_some_and(|r| r.path == "/secure/area?id=7")
        }));
    });

    // Search finds the HTTPS response body.
    let search = tool_page::<SearchPage>(&ui, cx, PageId::Search);
    cx.update_window(ui.window, |_, w, cx| {
        search.update(cx, |p, cx| {
            p.input
                .update(cx, |i, cx| i.set_value("synthetic response body", w, cx));
            p.run(cx);
        })
    })
    .unwrap();
    until(&ui, cx, |s| !s.search.running && !s.search.hits.is_empty()).await;
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        assert_eq!(s.search.hits.len(), 1, "one body matches");
        assert_eq!(s.search.hits[0].row.authority, secure_authority);
    });
    stop_listeners(&ui, cx).await;
}

/// History → Send to Replay → edit a header → Send → response shown, and
/// the send is a `replay` row in the Logger.
#[gpui_kit::test]
async fn replay_edits_a_captured_request_and_the_logger_shows_its_source(cx: &mut TestAppContext) {
    let (ui, _fixture) = create(cx, "e2e-replay").await;
    let origin = Recording::start();
    let proxy = start_listener(&ui, cx).await;
    let addr = origin.addr();
    std::thread::spawn(move || {
        http_via_proxy(
            proxy,
            "POST",
            addr,
            "/api/items",
            "Content-Type: application/json\r\n",
            "{\"a\":1}",
        )
    })
    .join()
    .unwrap();
    until(&ui, cx, |s| complete_rows(s, 1)).await;
    let _history = history_page(&ui, cx);
    let id = ui.state.read_with(cx, |s, _| s.history_row(0).unwrap().id);
    ui.state.update(cx, |s, cx| {
        s.run_exchange_action(id, ExchangeAction::SendTo(PageId::Replay), cx)
    });
    let shell = ui.shell.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        shell.read(cx).active() == PageId::Replay
    })
    .await;
    let page = tool_page::<ReplayPage>(&ui, cx, PageId::Replay);
    render(&ui, cx);
    let sid = ui.state.read_with(cx, |s, _| {
        let session = s.replay.active().expect("session from history");
        assert_eq!(session.target.host, "127.0.0.1");
        assert_eq!(session.target.port, addr.port().to_string());
        assert!(!session.target.tls);
        session.id.clone()
    });
    // Edit in the request editor: add a header after the request line.
    let editor = page.read_with(cx, |p, cx| {
        p.views[&sid].request.read(cx).raw_state().clone()
    });
    let edited = ui.state.read_with(cx, |s, _| {
        let request = s.replay.session(&sid).unwrap().request.clone();
        let (line, rest) = request.split_once('\n').unwrap();
        format!("{line}\nX-E2E-Replay: edited\n{rest}")
    });
    cx.update_window(ui.window, |_, w, cx| {
        editor.update(cx, |e, cx| e.set_value(edited.clone(), w, cx));
    })
    .unwrap();
    // `set_value` is the headless equivalent of typing into the editor. Push
    // the same change through the page's normal editor event path as well.
    ui.state
        .update(cx, |s, cx| s.replay_set_request(&sid, edited.clone(), cx));
    render(&ui, cx);
    ui.state.update(cx, |s, cx| s.replay_send(&sid, cx));
    let probe = (ui.state.clone(), sid.clone());
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let replay = &probe.0.read(cx).replay;
        !replay.is_sending(&probe.1)
            && replay
                .session(&probe.1)
                .is_some_and(|s| s.history.len() == 1)
    })
    .await;
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();
    render(&ui, cx);
    let requests = origin.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(
        requests[1]
            .to_ascii_lowercase()
            .contains("x-e2e-replay: edited\r\n"),
        "{}",
        requests[1]
    );
    page.read_with(cx, |p, cx| {
        let response = p.views[&sid].response.read(cx);
        assert_eq!(response.message().unwrap().start_line, "HTTP/1.1 200 OK");
        assert!(
            response
                .pretty_text(cx)
                .contains("\"path\": \"/api/items\"")
        );
    });

    // The Logger lists the send as a `replay` row next to the proxy row.
    until(&ui, cx, |s| s.snapshot().exchange_count == 2).await;
    let logger = tool_page::<LoggerPage>(&ui, cx, PageId::Logger);
    render(&ui, cx);
    logger.update(cx, |p, cx| p.filter(Some("replay".into()), cx));
    render(&ui, cx);
    logger.read_with(cx, |p, cx| {
        let table = p.results.table.read(cx).delegate();
        assert_eq!(table.rows_count(cx), 1);
        assert_eq!(table.cell_text(0, 2, cx), "replay");
        assert_eq!(table.row(0, cx).unwrap().path, "/api/items");
    });
    logger.update(cx, |p, cx| p.filter(None, cx));
    render(&ui, cx);
    logger.read_with(cx, |p, cx| {
        assert_eq!(p.results.table.read(cx).delegate().rows_count(cx), 2)
    });
    stop_listeners(&ui, cx).await;
}

/// Intercept on → a proxied request pauses and shows on the page → the user
/// edits it and forwards → the origin sees the edit and History shows the
/// modified revision.
#[gpui_kit::test]
async fn intercepted_request_is_edited_forwarded_and_recorded_as_modified(cx: &mut TestAppContext) {
    let (ui, _fixture) = create(cx, "e2e-intercept").await;
    let origin = Recording::start();
    let proxy = start_listener(&ui, cx).await;
    let page = tool_page::<InterceptPage>(&ui, cx, PageId::Intercept);
    ui.state.update(cx, |s, cx| s.toggle_intercept_requests(cx));
    render(&ui, cx);
    let addr = origin.addr();
    let client = std::thread::spawn(move || {
        http_via_proxy(
            proxy,
            "POST",
            addr,
            "/transfer",
            "X-Amount: 10\r\n",
            "amount=10",
        )
    });
    // The paused request appears on the page without any other UI event.
    let probe = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        probe
            .read(cx)
            .intercept
            .queue
            .as_ref()
            .is_some_and(|q| q.pending().len() == 1)
    })
    .await;
    cx.run_until_parked();
    render(&ui, cx);
    let pending_id = ui.state.read_with(cx, |s, _| {
        s.intercept.queue.as_ref().unwrap().pending()[0].id
    });
    ui.state.update(cx, |s, cx| {
        s.intercept.selected = Some(crate::state::intercept::HeldId::Http(pending_id));
        cx.notify();
    });
    render(&ui, cx);
    render(&ui, cx);
    let editor = page.read_with(cx, |p, cx| p.raw_editor_state(cx));
    let raw = editor.read_with(cx, |e, _| e.value().to_string());
    assert!(raw.starts_with("POST /transfer HTTP/1.1"), "{raw}");
    let edited = raw
        .replace("X-Amount: 10", "X-Amount: 9000")
        .replace("x-amount: 10", "x-amount: 9000")
        .replace("amount=10", "amount=9000");
    cx.update_window(ui.window, |_, w, cx| {
        editor.update(cx, |e, cx| e.set_value(edited.clone(), w, cx));
        w.render_frame(cx);
        w.click("forward-edited", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let (head, _) = client.join().unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let seen = origin.requests();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].to_ascii_lowercase().contains("x-amount: 9000\r\n"),
        "{}",
        seen[0]
    );
    assert!(seen[0].ends_with("amount=9000"), "{}", seen[0]);

    // History: the row's detail reports the modified revision and can show it.
    until(&ui, cx, |s| complete_rows(s, 1)).await;
    let history = history_page(&ui, cx);
    ui.state.update(cx, |s, cx| s.select_row(0, cx));
    let probe = history.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        probe.read(cx).request.read(cx).message().is_some()
    })
    .await;
    render(&ui, cx);
    let revisions = ui.state.read_with(cx, |s, _| {
        s.core.list_revisions(s.history_row(0).unwrap().id).unwrap()
    });
    let derived: Vec<_> = revisions
        .iter()
        .filter(|r| r.source_revision_id.is_some())
        .collect();
    assert_eq!(derived.len(), 1);
    assert_eq!(derived[0].applied_by.as_deref(), Some("intercept"));
    history.read_with(cx, |p, cx| {
        assert!(
            p.request
                .read(cx)
                .raw_text(cx)
                .to_ascii_lowercase()
                .contains("x-amount: 10\n")
        );
    });
    ui.state.update(cx, |s, cx| s.toggle_intercept_requests(cx));
    stop_listeners(&ui, cx).await;
}

/// Waits until one HTTP message is held and selects it.
async fn hold_one(ui: &Ui, cx: &mut TestAppContext) {
    until(ui, cx, |s| s.held_http().len() == 1).await;
    ui.state.update(cx, |s, cx| {
        let id = s.held_http()[0].id;
        s.intercept.selected = Some(crate::state::intercept::HeldId::Http(id));
        cx.notify();
    });
    render(ui, cx);
    render(ui, cx);
}

/// Editing the request line survives re-renders and tab switches, and
/// interception keeps working after the CA is created (new engine).
#[gpui_kit::test]
async fn intercept_keeps_request_line_edits_and_survives_ca_creation(cx: &mut TestAppContext) {
    let (ui, _fixture) = create(cx, "e2e-intercept-line").await;
    let origin = Recording::start();
    let page = tool_page::<InterceptPage>(&ui, cx, PageId::Intercept);
    ui.state.update(cx, |s, cx| {
        s.toggle_intercept_requests(cx);
        s.create_project_ca(cx)
    });
    until(&ui, cx, |s| {
        matches!(s.snapshot().trust, TrustStatus::Ready { .. }) && !s.core.trust_busy()
    })
    .await;
    let proxy = start_listener(&ui, cx).await;
    let addr = origin.addr();
    let client =
        std::thread::spawn(move || http_via_proxy(proxy, "GET", addr, "/original", "", ""));
    show(&ui, cx, PageId::Intercept);
    hold_one(&ui, cx).await;
    let editor = page.read_with(cx, |p, cx| p.raw_editor_state(cx));
    let edited = editor
        .read_with(cx, |e, _| e.value().to_string())
        .replace("GET /original", "PUT /edited?x=1");
    cx.update_window(ui.window, |_, w, cx| {
        editor.update(cx, |e, cx| e.set_value(edited.clone(), w, cx));
    })
    .unwrap();
    cx.run_until_parked();
    for _ in 0..3 {
        ui.state.update(cx, |_, cx| cx.notify());
        render(&ui, cx);
    }
    editor.read_with(cx, |e, _| assert_eq!(e.value().as_ref(), edited));
    cx.update_window(ui.window, |_, w, cx| {
        w.render_frame(cx);
        w.click("forward-edited", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let (head, _) = client.join().unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(
        origin.requests()[0].starts_with("PUT /edited?x=1 HTTP/1.1"),
        "{:?}",
        origin.requests()
    );
    stop_listeners(&ui, cx).await;
}

/// WebSocket messages are held on the Intercept page, edited and dropped.
#[gpui_kit::test]
async fn websocket_messages_are_intercepted_from_the_page(cx: &mut TestAppContext) {
    let (ui, _fixture) = create(cx, "e2e-ws-intercept").await;
    let origin = ws_echo_origin();
    let page = tool_page::<InterceptPage>(&ui, cx, PageId::Intercept);
    ui.state
        .update(cx, |s, cx| s.set_intercept_websockets(true, cx));
    let proxy = start_listener(&ui, cx).await;
    show(&ui, cx, PageId::Intercept);
    let client = std::thread::spawn(move || websocket_via_proxy(proxy, origin, "ping"));
    for text in ["pong", "back"] {
        until(&ui, cx, |s| s.held_websocket().len() == 1).await;
        ui.state.update(cx, |s, cx| {
            let id = s.held_websocket()[0].id;
            s.intercept.selected = Some(crate::state::intercept::HeldId::WebSocket(id));
            cx.notify();
        });
        render(&ui, cx);
        cx.update_window(ui.window, |_, w, cx| {
            page.read(cx)
                .payload
                .clone()
                .update(cx, |e, cx| e.set_value(text, w, cx));
            w.render_frame(cx);
            w.click("forward-edited", cx);
        })
        .unwrap();
        cx.run_until_parked();
    }
    ui.state
        .update(cx, |s, cx| s.set_intercept_websockets(false, cx));
    assert_eq!(client.join().unwrap(), "back");
    let history = tool_page::<WebSocketsPage>(&ui, cx, PageId::WebSockets);
    let probe = history.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        probe.read(cx).message_texts().len() >= 2
    })
    .await;
    history.read_with(cx, |p, _| {
        assert_eq!(p.message_texts()[..2], ["pong", "back"]);
    });
    // The page's own button turns interception on and opens the queue.
    cx.update_window(ui.window, |_, w, cx| {
        w.render_frame(cx);
        w.click("ws-intercept", cx);
    })
    .unwrap();
    cx.run_until_parked();
    ui.state
        .read_with(cx, |s, _| assert!(s.intercept.websocket.enabled()));
    ui.shell
        .read_with(cx, |shell, _| assert_eq!(shell.active(), PageId::Intercept));
    stop_listeners(&ui, cx).await;
}

/// A rule is built with the page's own controls, previewed and applied.
#[gpui_kit::test]
async fn match_replace_page_edits_previews_and_applies_a_rule(cx: &mut TestAppContext) {
    use crate::pages::match_replace::MatchReplacePage;
    let (ui, fixture) = create(cx, "e2e-match-editor").await;
    let origin = Recording::start();
    let page = tool_page::<MatchReplacePage>(&ui, cx, PageId::MatchReplace);
    let click = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(ui.window, |_, w, cx| {
            w.render_frame(cx);
            w.click(id, cx);
        })
        .unwrap();
        cx.run_until_parked();
        render(&ui, cx);
    };
    let fill = |cx: &mut TestAppContext,
                input: fn(&MatchReplacePage) -> &Entity<InputState>,
                text: &str| {
        cx.update_window(ui.window, |_, w, cx| {
            let input = input(page.read(cx)).clone();
            input.update(cx, |i, cx| i.set_value(text.to_string(), w, cx));
            // Typing emits this; setting a value does not.
            input.update(cx, |_, cx| cx.emit(InputEvent::Change));
        })
        .unwrap();
        cx.run_until_parked();
        render(&ui, cx);
    };
    click(cx, "add-rule");
    fill(cx, |p| &p.name, "Swap name");
    page.update(cx, |p, cx| p.set_action(1, cx));
    render(&ui, cx);
    fill(cx, |p| &p.header_name, "X-Edited");
    fill(cx, |p| &p.header_value, "by-ui");
    fill(
        cx,
        |p| &p.condition,
        "req.path cont items or req.path cont ruled",
    );
    let preview = page.read_with(cx, |p, cx| p.result.read(cx).value().to_string());
    assert!(preview.contains("X-Edited: by-ui"), "{preview}");
    // An invalid condition is reported and the valid rule keeps running.
    fill(cx, |p| &p.condition, "req.bogus eq 1");
    ui.state.read_with(cx, |s, _| {
        assert_eq!(s.match_replace.error.as_ref().unwrap().field, "condition")
    });
    let proxy = start_listener(&ui, cx).await;
    let addr = origin.addr();
    std::thread::spawn(move || {
        http_via_proxy(proxy, "GET", addr, "/ruled", "", "");
        http_via_proxy(proxy, "GET", addr, "/other", "", "")
    })
    .join()
    .unwrap();
    let seen = origin.requests();
    assert!(seen[0].to_ascii_lowercase().contains("x-edited: by-ui"));
    assert!(!seen[1].to_ascii_lowercase().contains("x-edited"));
    // Deleting and adding never reuses a rule ID.
    show(&ui, cx, PageId::MatchReplace);
    click(cx, "add-rule");
    click(cx, "add-rule");
    ui.state.update(cx, |s, cx| s.delete_match_rule(1, cx));
    click(cx, "add-rule");
    fill(cx, |p| &p.condition, "");
    ui.state.update(cx, |s, cx| {
        s.edit_match_rule(0, cx, |r| r.condition = None);
        assert!(
            s.match_replace.error.is_none(),
            "{:?}",
            s.match_replace.error
        );
    });
    stop_listeners(&ui, cx).await;
    close_and_reopen(&ui, cx, &fixture).await;
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        assert_eq!(s.match_replace.set.rules.len(), 3);
        assert_eq!(s.match_replace.set.rules[0].name, "Swap name");
    });
}

/// A Match & Replace rule adds a header the origin receives, also after the
/// project CA is created (which restarts the engine).
#[gpui_kit::test]
async fn match_replace_rule_adds_a_header_the_origin_sees(cx: &mut TestAppContext) {
    let (ui, _fixture) = create(cx, "e2e-match").await;
    let origin = Recording::start();
    show(&ui, cx, PageId::MatchReplace);
    ui.state.update(cx, |s, cx| {
        s.add_match_rule(cx);
        s.update_match_rule(0, header_rule("rule-1", "X-E2E-Rule", "on"), cx);
    });
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        assert!(
            s.match_replace.error.is_none(),
            "{:?}",
            s.match_replace.error
        );
        assert_eq!(s.match_replace.set.rules.len(), 1);
    });
    // Creating the CA retires the idle engine; the rule must still apply.
    ui.state.update(cx, |s, cx| s.create_project_ca(cx));
    until(&ui, cx, |s| {
        matches!(s.snapshot().trust, TrustStatus::Ready { .. }) && !s.core.trust_busy()
    })
    .await;
    let proxy = start_listener(&ui, cx).await;
    let addr = origin.addr();
    std::thread::spawn(move || http_via_proxy(proxy, "GET", addr, "/ruled", "", ""))
        .join()
        .unwrap();
    let seen = origin.requests();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].to_ascii_lowercase().contains("x-e2e-rule: on\r\n"),
        "{}",
        seen[0]
    );
    until(&ui, cx, |s| complete_rows(s, 1)).await;
    ui.state.read_with(cx, |s, _| {
        let revisions = s.core.list_revisions(s.history_row(0).unwrap().id).unwrap();
        assert!(
            revisions
                .iter()
                .any(|r| r.applied_by.as_deref() == Some("match-replace"))
        );
    });
    // Disabling the rule stops the rewrite.
    ui.state.update(cx, |s, cx| s.toggle_match_rule(0, cx));
    std::thread::spawn(move || http_via_proxy(proxy, "GET", addr, "/plain", "", ""))
        .join()
        .unwrap();
    let seen = origin.requests();
    assert!(!seen[1].contains("X-E2E-Rule"), "{}", seen[1]);
    stop_listeners(&ui, cx).await;
}

/// Passive scan of captured history → Findings lists a finding → its
/// evidence opens → the Reports export matches the preview.
#[gpui_kit::test]
async fn passive_scan_findings_evidence_and_report_export(cx: &mut TestAppContext) {
    let (ui, fixture) = create(cx, "e2e-scan").await;
    let origin = Recording::start();
    let proxy = start_listener(&ui, cx).await;
    let addr = origin.addr();
    std::thread::spawn(move || http_via_proxy(proxy, "GET", addr, "/account", "", ""))
        .join()
        .unwrap();
    until(&ui, cx, |s| complete_rows(s, 1)).await;
    let results = cx.update(AppState::results);
    show(&ui, cx, PageId::Scanner);
    cx.update_window(ui.window, |_, w, cx| {
        w.render_frame(cx);
        w.click("scan-history", cx);
    })
    .unwrap();
    let probe = results.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let d = &probe.read(cx).data;
        !d.saving && d.scanner.control.is_none() && !d.store.is_empty()
    })
    .await;
    // The json_ok origin sets a cookie without flags and no nosniff header.
    let findings = tool_page::<FindingsPage>(&ui, cx, PageId::Findings);
    render(&ui, cx);
    let table = findings.read_with(cx, |p, _| p.table.clone());
    let count = table.read_with(cx, |t, cx| t.delegate().rows_count(cx));
    assert!(count > 0);
    let rules: Vec<String> = results.read_with(cx, |r, _| {
        r.data.rows().iter().map(|f| f.rule_id.clone()).collect()
    });
    assert!(rules.iter().any(|r| r == "header.nosniff"), "{rules:?}");
    table.update(cx, |t, cx| t.set_selected_row(0, cx));
    render(&ui, cx);
    cx.update_window(ui.window, |_, w, cx| {
        w.render_frame(cx);
        w.click(("evidence", 0usize), cx);
    })
    .unwrap();
    let probe = results.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        probe
            .read(cx)
            .data
            .messages
            .as_ref()
            .is_some_and(|m| m.is_ok())
    })
    .await;
    results.read_with(cx, |r, _| {
        let (request, response) = r.data.messages.as_ref().unwrap().as_ref().unwrap();
        assert!(request.starts_with("GET /account"), "{request}");
        assert!(
            response
                .to_ascii_lowercase()
                .contains("set-cookie: sid=s3cr3t"),
            "{response}"
        );
    });

    let reports = tool_page::<ReportsPage>(&ui, cx, PageId::Reports);
    let probe = reports.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        probe.read(cx).preview.as_ref().is_some_and(|p| p.is_ok())
    })
    .await;
    render(&ui, cx);
    let preview = reports.read_with(cx, |p, cx| p.output.read(cx).value().to_string());
    assert!(preview.contains("MIME sniffing"), "{preview}");
    cx.update_window(ui.window, |_, w, cx| {
        w.render_frame(cx);
        w.click("export-report", cx);
    })
    .unwrap();
    assert!(cx.did_prompt_for_new_path());
    let path = fixture.dir.join("report.md");
    let target = path.clone();
    cx.simulate_new_path_selection(move |_| Some(target.clone()));
    cx.run_until_parked();
    let probe = results.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| !probe.read(cx).data.writing)
        .await;
    assert_eq!(std::fs::read_to_string(path).unwrap(), preview);
    stop_listeners(&ui, cx).await;
}

/// A WebSocket echo through the proxy shows in WebSocket History with its
/// messages.
#[gpui_kit::test]
async fn websocket_echo_through_the_proxy_shows_connection_and_messages(cx: &mut TestAppContext) {
    let (ui, _fixture) = create(cx, "e2e-websocket").await;
    let proxy = start_listener(&ui, cx).await;
    let origin = ws_echo_origin();
    let echoed = std::thread::spawn(move || websocket_via_proxy(proxy, origin, "hello from e2e"))
        .join()
        .unwrap();
    assert_eq!(echoed, "hello from e2e");
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();
    ui.state.update(cx, |s, cx| s.on_capture_wake(cx));
    let page = tool_page::<WebSocketsPage>(&ui, cx, PageId::WebSockets);
    render(&ui, cx);
    cx.update_window(ui.window, |_, w, cx| w.click("ws-reload", cx))
        .unwrap();
    // The page updates live: two messages for the first event, more after.
    let probe = page.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let p = probe.read(cx);
        p.connection_count() == 1 && p.message_texts().len() >= 3
    })
    .await;
    render(&ui, cx);
    page.read_with(cx, |p, _| {
        let texts = p.message_texts();
        assert_eq!(
            texts
                .iter()
                .filter(|t| t.as_str() == "hello from e2e")
                .count(),
            2,
            "{texts:?}"
        );
        assert_eq!(
            p.connection_authority(0).as_deref(),
            Some(origin.to_string().as_str())
        );
    });
    stop_listeners(&ui, cx).await;
}

/// History, notes, findings, replay sessions, rules and scope survive
/// closing and reopening the project, and the rules still apply.
#[gpui_kit::test]
async fn project_state_survives_close_and_reopen(cx: &mut TestAppContext) {
    let (ui, fixture) = create(cx, "e2e-reopen").await;
    let origin = Recording::start();
    let proxy = start_listener(&ui, cx).await;
    let addr = origin.addr();
    std::thread::spawn(move || http_via_proxy(proxy, "GET", addr, "/kept", "", ""))
        .join()
        .unwrap();
    until(&ui, cx, |s| complete_rows(s, 1)).await;
    stop_listeners(&ui, cx).await;

    // Note on the row.
    let _history = history_page(&ui, cx);
    ui.state.update(cx, |s, cx| s.select_row(0, cx));
    until(&ui, cx, |s| {
        s.annotation_key()
            .is_some_and(|k| s.annotate.stored(&k).is_some())
    })
    .await;
    ui.state.update(cx, |s, cx| {
        s.set_annotation_note("keep me".into(), cx);
        s.save_annotation(cx);
    });
    until(&ui, cx, |s| {
        s.annotation_key().is_some_and(|k| !s.annotate.unsaved(&k))
    })
    .await;
    // Scope, a rule, a replay session and findings.
    ui.state.update(cx, |s, cx| {
        assert!(s.add_scope_rule(ScopeKind::In, "127.0.0.1", cx));
    });
    show(&ui, cx, PageId::MatchReplace);
    ui.state.update(cx, |s, cx| {
        s.add_match_rule(cx);
        s.update_match_rule(0, header_rule("kept-rule", "X-Kept", "yes"), cx);
    });
    let session = ui.state.update(cx, |s, cx| {
        let id = s.replay_new_session(cx);
        s.replay_rename(&id, "Kept replay", cx);
        id
    });
    let results = cx.update(AppState::results);
    show(&ui, cx, PageId::Scanner);
    results.update(cx, |r, cx| r.scan(false, cx));
    let probe = results.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let d = &probe.read(cx).data;
        !d.saving && d.scanner.control.is_none() && !d.store.is_empty()
    })
    .await;
    let finding_count = results.read_with(cx, |r, _| r.data.store.len());
    cx.executor().advance_clock(Duration::from_secs(1));
    render(&ui, cx);

    close_and_reopen(&ui, cx, &fixture).await;
    let probe = results.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| probe.read(cx).data.ready())
        .await;
    show(&ui, cx, PageId::MatchReplace);
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        assert_eq!(s.history_len(), 1);
        assert_eq!(s.history_row(0).unwrap().path, "/kept");
        assert_eq!(s.scope_rule_list().len(), 1);
        assert_eq!(s.scope_rule_list()[0].pattern.to_string(), "127.0.0.1");
        assert_eq!(s.match_replace.set.rules.len(), 1);
        assert_eq!(s.match_replace.set.rules[0].id, "kept-rule");
        let kept = s.replay.session(&session).expect("replay session kept");
        assert_eq!(kept.name, "Kept replay");
    });
    results.read_with(cx, |r, _| assert_eq!(r.data.store.len(), finding_count));
    let _history = history_page(&ui, cx);
    ui.state.update(cx, |s, cx| s.select_row(0, cx));
    until(&ui, cx, |s| {
        s.annotation_key()
            .and_then(|k| s.annotate.stored(&k).cloned())
            .is_some_and(|a| a.note == "keep me")
    })
    .await;
    // The reopened project's rule rewrites new traffic.
    let proxy = start_listener(&ui, cx).await;
    std::thread::spawn(move || http_via_proxy(proxy, "GET", addr, "/after", "", ""))
        .join()
        .unwrap();
    let seen = origin.requests();
    assert!(
        seen[1].to_ascii_lowercase().contains("x-kept: yes\r\n"),
        "{}",
        seen[1]
    );
    stop_listeners(&ui, cx).await;
}

/// A second project opened in the same window starts with its own empty
/// tool state: the first project's rules don't leak into it.
#[gpui_kit::test]
async fn switching_projects_does_not_leak_match_rules(cx: &mut TestAppContext) {
    let (ui, _first) = create(cx, "e2e-switch-a").await;
    show(&ui, cx, PageId::MatchReplace);
    ui.state.update(cx, |s, cx| {
        s.add_match_rule(cx);
        s.update_match_rule(0, header_rule("a-rule", "X-From-A", "1"), cx);
    });
    let second = Fixture::empty("e2e-switch-b");
    let path = second.path.clone();
    ui.state.update(cx, |s, cx| s.create_project(&path, cx));
    until(&ui, cx, |s| s.project_open() && !s.project_busy()).await;
    show(&ui, cx, PageId::MatchReplace);
    render(&ui, cx);
    ui.state
        .read_with(cx, |s, _| assert!(s.match_replace.set.rules.is_empty()));
    let origin = Recording::start();
    let proxy = start_listener(&ui, cx).await;
    let addr = origin.addr();
    std::thread::spawn(move || http_via_proxy(proxy, "GET", addr, "/b", "", ""))
        .join()
        .unwrap();
    assert!(!origin.requests()[0].contains("X-From-A"));
    stop_listeners(&ui, cx).await;
}

#[allow(dead_code)]
fn _unused(_: Arc<Mutex<()>>, _: Entity<AppState>) {}
