//! M2.1 capture smoke and M2.2 Stop-mid-stream smoke, against owned
//! loopback origins only.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use gpui_kit::{AsyncApp, WeakEntity};
use workbench_core::browse::{BodyPane, DetailPane};
use workbench_core::{CaptureConfig, ExchangeState, MessageDirection};

use crate::state::AppState;

// --- M2.1 normal-app smoke capture -------------------------------------------

const SMOKE_METHOD: &str = "POST";
const SMOKE_PATH: &str = "/m2.1/echo?case=binary";
const SMOKE_REQ_HEADER: (&str, &str) = ("X-Fixture-Request", "m2.1-client");
const SMOKE_REQ_CT: &str = "application/octet-stream";
const SMOKE_REQ_BODY: &[u8] = b"m2.1\x00\r\nX-Not-A-Header: 1\r\n\x80\xfe\xff\x7f-end";
const SMOKE_RESP_STATUS: u16 = 201;
const SMOKE_RESP_REASON: &str = "Created";
const SMOKE_RESP_HEADER: (&str, &str) = ("X-Fixture-Origin", "m2.1-origin");
const SMOKE_RESP_CT: &str = "application/octet-stream";
const SMOKE_IO_TIMEOUT: Duration = Duration::from_secs(5);
const SMOKE_REBIND_TIMEOUT: Duration = Duration::from_secs(2);

fn smoke_response_body() -> Vec<u8> {
    (0..=255u8).collect()
}

struct ParsedHttp {
    start_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl ParsedHttp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn read_http_message(stream: &mut TcpStream) -> std::io::Result<ParsedHttp> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() >= 16 * 1024 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "HTTP head exceeded 16 KiB",
            ));
        }
        if stream.read(&mut byte)? == 0 {
            return Err(std::io::Error::new(
                ErrorKind::UnexpectedEof,
                "EOF while reading HTTP head",
            ));
        }
        buf.push(byte[0]);
    }
    let head =
        String::from_utf8(buf).map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
    let mut lines = head.trim_end_matches("\r\n").split("\r\n");
    let start_line = lines.next().unwrap_or_default().to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
        .collect();
    let len: usize = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidData, "missing content-length"))?
        .1
        .parse()
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    Ok(ParsedHttp {
        start_line,
        headers,
        body,
    })
}

fn run_owned_loopback_exchange(listener: SocketAddr) -> Result<SocketAddr, String> {
    let origin_listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind origin: {e}"))?;
    let origin_addr = origin_listener
        .local_addr()
        .map_err(|e| format!("origin local_addr: {e}"))?;
    origin_listener
        .set_nonblocking(true)
        .map_err(|e| format!("origin nonblocking: {e}"))?;

    let origin_thread = thread::spawn(move || -> Result<(), String> {
        let deadline = Instant::now() + SMOKE_IO_TIMEOUT;
        let mut stream = loop {
            match origin_listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(format!("origin accept: {e}")),
            }
        };
        stream.set_nonblocking(false).map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(SMOKE_IO_TIMEOUT))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(SMOKE_IO_TIMEOUT))
            .map_err(|e| e.to_string())?;

        let req = read_http_message(&mut stream).map_err(|e| format!("origin read: {e}"))?;
        let expected_start = format!("{SMOKE_METHOD} {SMOKE_PATH} HTTP/1.1");
        if req.start_line != expected_start {
            return Err(format!(
                "origin start-line mismatch (got {} bytes)",
                req.start_line.len()
            ));
        }
        if req.header("Host") != Some(origin_addr.to_string().as_str()) {
            return Err("origin Host header mismatch".to_string());
        }
        if req.header(SMOKE_REQ_HEADER.0) != Some(SMOKE_REQ_HEADER.1) {
            return Err(format!("origin header {} mismatch", SMOKE_REQ_HEADER.0));
        }
        if req.body != SMOKE_REQ_BODY {
            return Err(format!("origin body mismatch: {} bytes", req.body.len()));
        }

        let body = smoke_response_body();
        let head = format!(
            "HTTP/1.1 {SMOKE_RESP_STATUS} {SMOKE_RESP_REASON}\r\n\
             Content-Type: {SMOKE_RESP_CT}\r\n\
             {}: {}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            SMOKE_RESP_HEADER.0,
            SMOKE_RESP_HEADER.1,
            body.len()
        );
        stream
            .write_all(head.as_bytes())
            .map_err(|e| e.to_string())?;
        stream.write_all(&body).map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;
        Ok(())
    });

    let mut client = TcpStream::connect_timeout(&listener, SMOKE_IO_TIMEOUT)
        .map_err(|e| format!("connect: {e}"))?;
    client
        .set_read_timeout(Some(SMOKE_IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    client
        .set_write_timeout(Some(SMOKE_IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let head = format!(
        "{SMOKE_METHOD} http://{origin_addr}{SMOKE_PATH} HTTP/1.1\r\n\
         Host: {origin_addr}\r\n\
         {}: {}\r\n\
         Content-Type: {SMOKE_REQ_CT}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        SMOKE_REQ_HEADER.0,
        SMOKE_REQ_HEADER.1,
        SMOKE_REQ_BODY.len()
    );
    client
        .write_all(head.as_bytes())
        .map_err(|e| e.to_string())?;
    client
        .write_all(SMOKE_REQ_BODY)
        .map_err(|e| e.to_string())?;
    client.flush().map_err(|e| e.to_string())?;

    let resp = read_http_message(&mut client).map_err(|e| format!("client read: {e}"))?;
    let expected_status = format!("HTTP/1.1 {SMOKE_RESP_STATUS} {SMOKE_RESP_REASON}");
    if resp.start_line != expected_status {
        return Err(format!(
            "client status line {:?}, expected {:?}",
            resp.start_line, expected_status
        ));
    }
    if resp.header(SMOKE_RESP_HEADER.0) != Some(SMOKE_RESP_HEADER.1) {
        return Err(format!("client header {} mismatch", SMOKE_RESP_HEADER.0));
    }
    if resp.body != smoke_response_body() {
        return Err(format!(
            "client response body mismatch ({} bytes)",
            resp.body.len()
        ));
    }

    origin_thread
        .join()
        .map_err(|_| "origin thread panicked".to_string())??;
    Ok(origin_addr)
}

fn check_rebind(addr: SocketAddr) -> Result<Duration, String> {
    let start = Instant::now();
    loop {
        match TcpListener::bind(addr) {
            Ok(l) => {
                drop(l);
                return Ok(start.elapsed());
            }
            Err(_) if start.elapsed() < SMOKE_REBIND_TIMEOUT => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                return Err(format!(
                    "{addr} could not be rebound within {SMOKE_REBIND_TIMEOUT:?}: {e}"
                ));
            }
        }
    }
}

/// Runs the M2.1 end-to-end capture smoke through the real desktop window:
/// start loopback listener -> explicit HTTP/1.1 client & owned loopback origin ->
/// verify live history + inspector detail -> Stop while project stays open ->
/// verify exact port rebind.
pub(crate) async fn smoke_capture(
    view: WeakEntity<AppState>,
    cx: &mut AsyncApp,
) -> (Vec<String>, bool) {
    let limit = Duration::from_secs(15);
    let mut lines = Vec::new();

    if !super::wait_until(&view, cx, limit, |this| {
        this.browse
            .as_ref()
            .is_some_and(|b| !b.session.page_loading())
    })
    .await
    {
        return (
            vec!["CHECK FAILED: history did not settle before capture".into()],
            false,
        );
    }

    let _ = view.update(cx, |this, cx| {
        this.start_capture_with(CaptureConfig::loopback(0), cx);
    });
    if !super::wait_until(&view, cx, limit, |this| {
        this.core.listener_state().is_listening() || this.core.listener_error().is_some()
    })
    .await
    {
        return (
            vec!["CHECK FAILED: capture listener did not start".into()],
            false,
        );
    }

    let bind_addr = match view.read_with(cx, |this, _| {
        (
            this.core.listener_state().bind_addr(),
            this.core.listener_error().map(str::to_string),
        )
    }) {
        Ok((Some(addr), _)) => addr,
        Ok((None, err)) => {
            return (
                vec![format!(
                    "CHECK FAILED: capture listener failed to bind: {}",
                    err.unwrap_or_default()
                )],
                false,
            );
        }
        Err(_) => return (vec!["CHECK FAILED: view closed during start".into()], false),
    };
    lines.push(format!("capture: listening on http://{bind_addr}"));

    let exchange_result = cx
        .background_executor()
        .spawn(async move { run_owned_loopback_exchange(bind_addr) })
        .await;
    let origin_addr = match exchange_result {
        Ok(addr) => addr,
        Err(err) => {
            lines.push(format!("CHECK FAILED: HTTP/1.1 exchange failed: {err}"));
            return (lines, false);
        }
    };
    lines.push(format!(
        "capture: client and origin verified origin-form method={SMOKE_METHOD} req_bytes={} status={SMOKE_RESP_STATUS} resp_bytes={}",
        SMOKE_REQ_BODY.len(),
        smoke_response_body().len()
    ));

    // Wait for the committed exchange to appear live in history with Complete state.
    if !super::wait_until(&view, cx, limit, |this| {
        this.browse.as_ref().is_some_and(|b| {
            b.session.row(0).is_some_and(|r| {
                r.status_code == Some(SMOKE_RESP_STATUS) && r.state == ExchangeState::Complete
            })
        })
    })
    .await
    {
        lines.push("CHECK FAILED: committed exchange did not appear in live history".into());
        return (lines, false);
    }

    // Select row 0 and verify headers + 256-byte response body window in the inspector.
    let _ = view.update(cx, |this, cx| this.select_row(0, cx));
    if !super::wait_until(&view, cx, limit, |this| {
        this.browse
            .as_ref()
            .is_some_and(|b| matches!(b.session.detail(), DetailPane::Loaded(d) if matches!(d.body, BodyPane::Ready(_))))
    })
    .await
    {
        lines.push("CHECK FAILED: captured exchange detail/body did not load".into());
        return (lines, false);
    }

    #[derive(Debug)]
    struct SmokeCaptureDetail {
        id: workbench_core::ExchangeId,
        seq: i64,
        method: String,
        authority_ok: bool,
        authority_bytes: usize,
        path_ok: bool,
        path_bytes: usize,
        status: Option<u16>,
        duration_ms: Option<u64>,
        dir: MessageDirection,
        body_bytes: usize,
        bytes_ok: bool,
        hist_chunks: u64,
    }

    let expected_authority = origin_addr.to_string();
    let detail_ok = view
        .read_with(cx, |this, _| {
            let b = this.browse.as_ref()?;
            let DetailPane::Loaded(d) = b.session.detail() else {
                return None;
            };
            let BodyPane::Ready(w) = &d.body else {
                return None;
            };
            let s = &d.detail.summary;
            Some(SmokeCaptureDetail {
                id: s.id,
                seq: s.seq,
                method: s.method.clone(),
                authority_ok: s.authority == expected_authority,
                authority_bytes: s.authority.len(),
                path_ok: s.path == SMOKE_PATH,
                path_bytes: s.path.len(),
                status: s.status_code,
                duration_ms: s.duration_ms,
                dir: d.direction,
                body_bytes: w.bytes.len(),
                bytes_ok: w.bytes == smoke_response_body(),
                hist_chunks: b.history_stats.body_chunk_rows,
            })
        })
        .ok()
        .flatten();
    match detail_ok {
        Some(detail)
            if detail.method == SMOKE_METHOD
                && detail.authority_ok
                && detail.path_ok
                && detail.status == Some(SMOKE_RESP_STATUS)
                && detail.duration_ms.is_some()
                && detail.dir == MessageDirection::Response
                && detail.bytes_ok
                && detail.hist_chunks == 0 =>
        {
            lines.push(format!(
                "capture: live history row=0 seq={} id={} method={} authority_bytes={} path_bytes={} status={SMOKE_RESP_STATUS} duration_ms={} bytes={} history_body_chunks=0",
                detail.seq,
                detail.id,
                detail.method,
                detail.authority_bytes,
                detail.path_bytes,
                detail.duration_ms.unwrap_or(0),
                detail.body_bytes
            ));
        }
        other => {
            lines.push(format!(
                "CHECK FAILED: live history/detail mismatch: {other:?}"
            ));
            return (lines, false);
        }
    }

    // Stop the listener WHILE THE PROJECT IS STILL OPEN and verify exact port rebind.
    let _ = view.update(cx, |this, cx| this.stop_capture(cx));
    if !super::wait_until(&view, cx, limit, |this| {
        this.core.listener_state().is_stopped()
    })
    .await
    {
        lines.push("CHECK FAILED: capture listener did not stop".into());
        return (lines, false);
    }
    let still_open = view
        .read_with(cx, |this, _| this.core.project_info().is_some())
        .unwrap_or(false);
    if !still_open {
        lines.push("CHECK FAILED: project was closed before verifying Stop port release".into());
        return (lines, false);
    }
    match cx
        .background_executor()
        .spawn(async move { check_rebind(bind_addr) })
        .await
    {
        Ok(took) => {
            lines.push(format!(
                "capture: check: Stop while project open released {bind_addr} (rebound in {:.1}ms)",
                took.as_secs_f64() * 1e3
            ));
        }
        Err(err) => {
            lines.push(format!("CHECK FAILED: {err}"));
            return (lines, false);
        }
    }

    (lines, true)
}

#[cfg(test)]
pub(crate) fn run_test_binary_exchange(listener: SocketAddr) -> Result<SocketAddr, String> {
    run_owned_loopback_exchange(listener)
}

#[cfg(test)]
pub(crate) fn check_test_rebind(addr: SocketAddr) -> Result<Duration, String> {
    check_rebind(addr)
}

// --- M2.2 normal-app interruption smoke ----------------------------------------

const INTERRUPT_PATH: &str = "/m2.2/stream";
const INTERRUPT_DECLARED: usize = 1024 * 1024;
const INTERRUPT_SENT: usize = 4096;
const INTERRUPT_DRAIN: Duration = Duration::from_millis(300);

/// Owned loopback origin that sends a response head and the first
/// `INTERRUPT_SENT` bytes of a longer body, then holds the connection until
/// released (or a bounded timeout).
fn spawn_stalled_origin() -> Result<
    (
        SocketAddr,
        thread::JoinHandle<()>,
        std::sync::mpsc::Sender<()>,
    ),
    String,
> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind origin: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("origin local_addr: {e}"))?;
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let handle = thread::spawn(move || {
        let Ok((mut s, _)) = listener.accept() else {
            return;
        };
        let _ = s.set_read_timeout(Some(SMOKE_IO_TIMEOUT));
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match s.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        let _ = write!(
            s,
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {INTERRUPT_DECLARED}\r\nConnection: close\r\n\r\n"
        );
        let body: Vec<u8> = (0..INTERRUPT_SENT).map(|i| (i % 251) as u8).collect();
        let _ = s.write_all(&body);
        let _ = s.flush();
        let _ = release_rx.recv_timeout(SMOKE_IO_TIMEOUT * 2);
    });
    Ok((addr, handle, release_tx))
}

/// Explicit client that requests the stalled origin through the listener and
/// reads the committed prefix, keeping the connection open.
fn open_streaming_client(listener: SocketAddr, origin: SocketAddr) -> Result<TcpStream, String> {
    let mut c = TcpStream::connect_timeout(&listener, SMOKE_IO_TIMEOUT)
        .map_err(|e| format!("connect: {e}"))?;
    c.set_read_timeout(Some(SMOKE_IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    write!(
        c,
        "GET http://{origin}{INTERRUPT_PATH} HTTP/1.1\r\nHost: {origin}\r\nConnection: close\r\n\r\n"
    )
    .map_err(|e| e.to_string())?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match c.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            other => return Err(format!("client head: {other:?}")),
        }
    }
    let mut body = vec![0u8; INTERRUPT_SENT];
    c.read_exact(&mut body)
        .map_err(|e| format!("client body prefix: {e}"))?;
    Ok(c)
}

/// Runs the M2.2 interruption smoke through the real desktop window: start a
/// loopback listener, stream a local exchange that does not finish, click
/// Stop mid-stream, and verify the row turns interrupted with its committed
/// prefix, the unclean drain stays visible, and the exact port rebinds.
pub(crate) async fn smoke_interrupt(
    view: WeakEntity<AppState>,
    cx: &mut AsyncApp,
) -> (Vec<String>, bool) {
    let limit = Duration::from_secs(15);
    let mut lines = Vec::new();
    macro_rules! fail {
        ($($arg:tt)*) => {{
            lines.push(format!("CHECK FAILED: {}", format!($($arg)*)));
            return (lines, false);
        }};
    }

    if !super::wait_until(&view, cx, limit, |this| {
        this.browse
            .as_ref()
            .is_some_and(|b| !b.session.page_loading())
    })
    .await
    {
        fail!("history did not settle before capture");
    }
    let mut config = CaptureConfig::loopback(0);
    config.drain_timeout = INTERRUPT_DRAIN;
    let _ = view.update(cx, |this, cx| this.start_capture_with(config, cx));
    if !super::wait_until(&view, cx, limit, |this| {
        this.core.listener_state().is_listening() || this.core.listener_error().is_some()
    })
    .await
    {
        fail!("capture listener did not start");
    }
    let Ok(Some(bind_addr)) = view.read_with(cx, |this, _| this.core.listener_state().bind_addr())
    else {
        fail!("capture listener failed to bind");
    };
    lines.push(format!("interrupt: listening on http://{bind_addr}"));

    let (origin, origin_thread, release) = match spawn_stalled_origin() {
        Ok(parts) => parts,
        Err(err) => fail!("{err}"),
    };
    let client = match cx
        .background_executor()
        .spawn(async move { open_streaming_client(bind_addr, origin) })
        .await
    {
        Ok(c) => c,
        Err(err) => fail!("streaming client: {err}"),
    };
    if !super::wait_until(&view, cx, limit, |this| {
        this.browse.as_ref().is_some_and(|b| {
            b.session
                .row(0)
                .is_some_and(|r| r.path == INTERRUPT_PATH && r.state.is_active())
        })
    })
    .await
    {
        fail!("streaming exchange did not appear active in live history");
    }
    lines.push(format!(
        "interrupt: streaming exchange active method=GET committed={INTERRUPT_SENT} declared={INTERRUPT_DECLARED}"
    ));

    // Stop mid-stream while the project stays open.
    let _ = view.update(cx, |this, cx| this.stop_capture(cx));
    if !super::wait_until(&view, cx, limit, |this| {
        this.core.listener_state().is_stopped()
    })
    .await
    {
        fail!("capture listener did not stop");
    }
    if !super::wait_until(&view, cx, limit, |this| {
        this.browse.as_ref().is_some_and(|b| {
            b.session
                .row(0)
                .is_some_and(|r| r.state == ExchangeState::Interrupted)
        })
    })
    .await
    {
        fail!("stopped exchange did not turn interrupted in live history");
    }
    let _ = view.update(cx, |this, cx| this.select_row(0, cx));
    if !super::wait_until(&view, cx, limit, |this| {
        this.browse
            .as_ref()
            .is_some_and(|b| matches!(b.session.detail(), DetailPane::Loaded(_)))
    })
    .await
    {
        fail!("interrupted exchange detail did not load");
    }
    let checked = view.read_with(cx, |this, _| {
        let b = this.browse.as_ref()?;
        let DetailPane::Loaded(d) = b.session.detail() else {
            return None;
        };
        let s = &d.detail.summary;
        let body = d.detail.response.as_ref()?.body.as_ref()?;
        Some((
            s.id,
            s.seq,
            s.state,
            s.error_category,
            s.terminal_reason
                .as_deref()
                .is_some_and(|r| r.contains("capture stopped")),
            body.committed_len,
            this.core.listener_error().map(str::to_string),
            this.core.project_info().is_some(),
        ))
    });
    match checked {
        Ok(Some((id, seq, state, category, reason_ok, committed, alert, open)))
            if state == ExchangeState::Interrupted
                && category == Some(workbench_core::ErrorCategory::Shutdown)
                && reason_ok
                && committed == INTERRUPT_SENT as u64
                && open
                && alert
                    .as_deref()
                    .is_some_and(|a| a.contains("without a clean drain")) =>
        {
            lines.push(format!(
                "interrupt: stopped mid-stream: row=0 state=interrupted category=shutdown committed={committed} seq={seq} id={id}"
            ));
            lines.push(format!("interrupt: alert: {}", alert.unwrap_or_default()));
        }
        other => fail!("interrupted state mismatch: {other:?}"),
    }

    match cx
        .background_executor()
        .spawn(async move { check_rebind(bind_addr) })
        .await
    {
        Ok(took) => lines.push(format!(
            "interrupt: check: Stop mid-stream released {bind_addr} (rebound in {:.1}ms)",
            took.as_secs_f64() * 1e3
        )),
        Err(err) => fail!("{err}"),
    }
    let _ = release.send(());
    let _ = origin_thread.join();
    drop(client);
    (lines, true)
}
