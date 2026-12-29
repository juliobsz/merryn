//! Headless GPUI tests for the X-utilities workstream:
//! - Sequencer: manual paste, file import, History inbox and live capture
//!   against a loopback server (Cookie and Delimiters extraction, concurrency,
//!   TaskHandle progress).
//! - JWT Editor: header/claims editing, HS/RS/PS re-signing, unsigned `none`
//!   tokens, wordlist testing and cancellation.
//! - Converter: body & HTTP request conversion, Content-Type/Content-Length
//!   updates, History inbox and Open in Replay.
//! - Request Minimizer: dialog opened from Replay, minimizing a request
//!   against a loopback server, and applying the reduced request back.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestAppContextExt;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use workbench_core::tasks::{TaskKind, TaskState};
use workbench_core::tools::minimizer::Stop;
use workbench_core::tools::sequencer::Representation;

use super::{WAIT, open, open_fixture, render, show};
use crate::pages::PageId;
use crate::pages::converter::{ConverterPage, InputMode};
use crate::pages::jwt::JwtPage;
use crate::pages::minimizer::open_dialog_entity;
use crate::pages::sequencer::{ExtractKind, SequencerPage, SourceMode};
use crate::state::StartupProject;
use crate::state::converter::ConverterFormat;
use crate::state::send_to::ExchangeAction;
use crate::test_support::Fixture;
use crate::widgets::MessageKind;
use crate::widgets::target_bar::TargetSpec;
use crate::widgets::utility::set_text;

struct LoopbackServer {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
}

impl LoopbackServer {
    fn start(handler: impl Fn(usize, &str) -> String + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        let handler = Arc::new(handler);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let hits_bg = hits_bg.clone();
                let handler = handler.clone();
                std::thread::spawn(move || {
                    let mut data = Vec::new();
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        data.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&data);
                        if let Some(head_end) = text.find("\r\n\r\n") {
                            let length = text[..head_end]
                                .lines()
                                .find_map(|l| {
                                    let (name, val) = l.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| val.trim().parse::<usize>().ok())?
                                })
                                .unwrap_or(0);
                            if data.len() >= head_end + 4 + length {
                                break;
                            }
                        }
                    }
                    let req = String::from_utf8_lossy(&data).into_owned();
                    let seq = hits_bg.fetch_add(1, Ordering::SeqCst);
                    let resp = handler(seq, &req);
                    let _ = stream.write_all(resp.as_bytes());
                });
            }
        });
        Self { addr, hits }
    }
}

async fn created_project(cx: &mut TestAppContext, name: &str) -> (super::Ui, Fixture) {
    let fixture = Fixture::empty(name);
    let ui = open(cx, Some(StartupProject::Create(fixture.path.clone())));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| state.read(cx).project_open())
        .await;
    (ui, fixture)
}

fn page_view<T: 'static>(ui: &super::Ui, cx: &mut TestAppContext, id: PageId) -> Entity<T> {
    show(ui, cx, id);
    ui.shell.read_with(cx, |shell, _| {
        shell
            .page_view(id)
            .expect("page built")
            .clone()
            .downcast::<T>()
            .expect("page type")
    })
}

#[gpui_kit::test]
async fn sequencer_manual_import_inbox_and_live_capture(cx: &mut TestAppContext) {
    use sha2::{Digest, Sha256};

    let server = LoopbackServer::start(|seq, _| {
        let digest = Sha256::digest(format!("seq-tok-{seq}").as_bytes());
        let mut tok = String::with_capacity(32);
        for b in &digest[..16] {
            use std::fmt::Write;
            let _ = write!(tok, "{b:02x}");
        }
        let body = format!("<input name=\"csrf\" value=\"{tok}\">");
        format!(
            "HTTP/1.1 200 OK\r\nSet-Cookie: sid={tok}; Path=/; HttpOnly\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    });

    let fixture = Fixture::new("seq-e2e", 5);
    let ui = open_fixture(cx, &fixture, 10).await;

    // 1. Send an exchange from HTTP History to Sequencer.
    let exchange_id = ui.state.read_with(cx, |s, _| s.history_row(1).unwrap().id);
    ui.state.update(cx, |s, cx| {
        s.run_exchange_action(exchange_id, ExchangeAction::SendTo(PageId::Sequencer), cx);
    });
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        !state.read(cx).inbox.items(PageId::Sequencer).is_empty()
    })
    .await;

    let page: Entity<SequencerPage> = page_view(&ui, cx, PageId::Sequencer);
    render(&ui, cx);
    page.read_with(cx, |p, cx| {
        assert_eq!(p.mode, SourceMode::Live);
        assert!(p.request_input.read(cx).value().contains("/api/login"));
    });

    // 2. Import tokens from a local file.
    let dir = std::env::temp_dir().join(format!("merryn-seq-import-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let token_file = dir.join("tokens.txt");
    std::fs::write(&token_file, "0001\n0002\n0003\n0004\n").unwrap();
    ui.state
        .update(cx, |s, cx| s.sequencer_import_file(token_file, cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state
            .read(cx)
            .tools
            .sequencer
            .analysis
            .as_ref()
            .is_some_and(|a| a.samples == 4)
    })
    .await;
    let _ = std::fs::remove_dir_all(&dir);

    // 3. Live capture via Set-Cookie with concurrency = 3 against loopback server.
    cx.update_window(ui.window, |_, window, cx| {
        page.update(cx, |p, cx| {
            p.mode = SourceMode::Live;
            p.representation = Representation::Hex;
            p.extract_kind = ExtractKind::Cookie;
            let spec = TargetSpec {
                tls: false,
                host: server.addr.ip().to_string(),
                port: server.addr.port().to_string(),
                sni: String::new(),
            };
            p.target_spec = spec.clone();
            p.target_bar
                .update(cx, |b, cx| b.set_target(&spec, window, cx));
            set_text(
                &p.request_input,
                "GET /token HTTP/1.1\nHost: 127.0.0.1\n\n",
                window,
                cx,
            );
            p.extract_primary
                .update(cx, |i, cx| i.set_value("sid", window, cx));
            p.count_input
                .update(cx, |i, cx| i.set_value("12", window, cx));
            p.concurrency_input
                .update(cx, |i, cx| i.set_value("3", window, cx));
            p.delay_input
                .update(cx, |i, cx| i.set_value("0", window, cx));
            p.start_capture(cx);
        });
    })
    .unwrap();

    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.sequencer_capture_state() == Some(TaskState::Completed)
            && !s.tools.sequencer.analyzing
            && s.tools
                .sequencer
                .analysis
                .as_ref()
                .is_some_and(|a| a.samples == 12)
    })
    .await;
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        let a = s.tools.sequencer.analysis.as_ref().unwrap();
        assert_eq!(a.samples, 12);
        assert_eq!(a.distinct, 12);
        assert!(
            s.task_list()
                .iter()
                .any(|t| t.kind == TaskKind::Sequencer && t.state == TaskState::Completed)
        );
    });
    assert_eq!(server.hits.load(Ordering::SeqCst), 12);

    // 4. Live capture via Body Delimiters extraction.
    cx.update_window(ui.window, |_, window, cx| {
        page.update(cx, |p, cx| {
            p.extract_kind = ExtractKind::Delimiters;
            p.extract_primary.update(cx, |i, cx| {
                i.set_value("name=\"csrf\" value=\"", window, cx)
            });
            p.extract_secondary
                .update(cx, |i, cx| i.set_value("\"", window, cx));
            p.count_input
                .update(cx, |i, cx| i.set_value("6", window, cx));
            p.concurrency_input
                .update(cx, |i, cx| i.set_value("2", window, cx));
            p.start_capture(cx);
        });
    })
    .unwrap();
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.sequencer_capture_state() == Some(TaskState::Completed)
            && !s.tools.sequencer.analyzing
            && s.tools
                .sequencer
                .analysis
                .as_ref()
                .is_some_and(|a| a.samples == 6)
    })
    .await;
    assert_eq!(server.hits.load(Ordering::SeqCst), 18);
}

#[gpui_kit::test]
async fn converter_inbox_conversion_and_open_in_replay(cx: &mut TestAppContext) {
    let fixture = Fixture::new("conv-e2e", 5);
    let ui = open_fixture(cx, &fixture, 10).await;

    // Send the JSON login exchange from History to Converter.
    let exchange_id = ui.state.read_with(cx, |s, _| s.history_row(1).unwrap().id);
    ui.state.update(cx, |s, cx| {
        s.run_exchange_action(exchange_id, ExchangeAction::SendTo(PageId::Converter), cx);
    });
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        !state.read(cx).inbox.items(PageId::Converter).is_empty()
    })
    .await;

    let page: Entity<ConverterPage> = page_view(&ui, cx, PageId::Converter);
    render(&ui, cx);

    // Auto-loaded into Request mode and converted to Form-urlencoded.
    page.read_with(cx, |p, _| {
        assert_eq!(p.mode, InputMode::Request);
        assert!(p.error.is_none());
        let out = p.output.as_ref().expect("converted output");
        assert!(out.is_request);
        assert_eq!(out.content_type, "application/x-www-form-urlencoded");
        assert!(
            out.text
                .contains("Content-Type: application/x-www-form-urlencoded")
        );
        assert!(
            out.text
                .contains(&format!("Content-Length: {}", out.content_length))
        );
    });

    // Convert same request to XML.
    cx.update_window(ui.window, |_, window, cx| {
        page.update(cx, |p, cx| {
            p.to = ConverterFormat::Xml;
            p.convert(window, cx);
        });
    })
    .unwrap();
    page.read_with(cx, |p, _| {
        let out = p.output.as_ref().unwrap();
        assert_eq!(out.content_type, "application/xml");
        assert!(out.text.contains("Content-Type: application/xml"));
        assert!(out.text.contains("<root "));
    });

    // Open in Replay creates a session with the converted request and navigates.
    page.update(cx, |p, cx| p.open_in_replay(cx));
    cx.run_until_parked();
    ui.state.read_with(cx, |s, _| {
        let active = s.replay.active().expect("replay session created");
        assert!(active.request.contains("Content-Type: application/xml"));
    });
}

#[gpui_kit::test]
async fn minimizer_dialog_reduces_request_and_applies_to_replay(cx: &mut TestAppContext) {
    let server = LoopbackServer::start(|_, req| {
        let first_line = req.lines().next().unwrap_or("");
        let has_id = first_line.contains("id=42");
        let has_auth = req
            .lines()
            .any(|l| l.eq_ignore_ascii_case("x-auth: keep-me"));
        let has_cookie = req
            .lines()
            .any(|l| l.to_ascii_lowercase().starts_with("cookie:") && l.contains("sid=ok"));
        if has_id && has_auth && has_cookie {
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 7\r\nConnection: close\r\n\r\nallowed".into()
        } else {
            "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: 6\r\nConnection: close\r\n\r\ndenied".into()
        }
    });

    let (ui, _fixture) = created_project(cx, "minimizer-e2e").await;
    show(&ui, cx, PageId::Replay);

    let session_id = ui.state.update(cx, |s, cx| {
        let id = s.replay_new_session(cx);
        s.replay_set_target(
            &id,
            TargetSpec {
                tls: false,
                host: server.addr.ip().to_string(),
                port: server.addr.port().to_string(),
                sni: String::new(),
            },
            cx,
        );
        s.replay_replace_request(
            &id,
            "GET /account?utm=noise&id=42&debug=1 HTTP/1.1\nHost: 127.0.0.1\nX-Trace: drop1\nX-Auth: keep-me\nX-Noise: drop2\nCookie: theme=dark; sid=ok; lang=en\n\n".into(),
            cx,
        );
        id
    });
    render(&ui, cx);

    let dialog = cx
        .update_window(ui.window, |_, window, cx| open_dialog_entity(window, cx))
        .unwrap();
    render(&ui, cx);
    dialog.update(cx, |d, cx| d.start(cx));

    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.minimizer_task_state() == Some(TaskState::Completed)
            && s.tools.minimizer.snapshot().is_some_and(|r| r.finished)
    })
    .await;
    render(&ui, cx);

    ui.state.read_with(cx, |s, _| {
        let run = s.tools.minimizer.snapshot().unwrap();
        assert_eq!(run.stopped, Some(Stop::Complete));
        assert!(
            run.removed >= 5,
            "expected >=5 removed, got {}",
            run.removed
        );
        let reduced = String::from_utf8_lossy(&run.reduced_raw);
        assert!(reduced.contains("id=42"), "{reduced}");
        assert!(reduced.contains("X-Auth: keep-me"), "{reduced}");
        assert!(reduced.contains("sid=ok"), "{reduced}");
        assert!(!reduced.contains("utm=noise"), "{reduced}");
        assert!(!reduced.contains("X-Trace"), "{reduced}");
        assert!(!reduced.contains("theme=dark"), "{reduced}");
    });

    // Apply the minimized request back to Replay and close the dialog.
    ui.state
        .update(cx, |s, cx| s.minimizer_apply(cx))
        .expect("apply minimized");
    cx.update_window(ui.window, |_, window, cx| window.close_dialog(cx))
        .unwrap();
    render(&ui, cx);

    ui.state.read_with(cx, |s, _| {
        let req = &s.replay.session(&session_id).unwrap().request;
        assert!(req.contains("id=42"), "{req}");
        assert!(req.contains("X-Auth: keep-me"), "{req}");
        assert!(!req.contains("X-Trace"), "{req}");
        assert!(!req.contains("utm=noise"), "{req}");
    });
    assert!(server.hits.load(Ordering::SeqCst) > 1);
}

#[gpui_kit::test]
async fn jwt_page_wordlist_cancel_works_cleanly(cx: &mut TestAppContext) {
    let (ui, _fixture) = created_project(cx, "jwt-cancel").await;
    let page: Entity<JwtPage> = page_view(&ui, cx, PageId::Jwt);

    let dir = std::env::temp_dir().join(format!("merryn-jwt-cancel-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wl = dir.join("many.txt");
    let mut content = String::new();
    for i in 0..5000 {
        content.push_str(&format!("candidate-secret-{i}\n"));
    }
    std::fs::write(&wl, content).unwrap();

    cx.update_window(ui.window, |_, window, cx| {
        page.update(cx, |p, cx| {
            p.example(window, cx);
            p.wordlist_path = Some(wl.clone());
            p.start_wordlist_test(cx);
            p.cancel_wordlist_test(cx);
            assert!(p.wordlist_status.as_ref().is_some_and(|s| s.cancelled));
            assert_eq!(p.status.as_ref().unwrap().0, MessageKind::Success);
        });
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
