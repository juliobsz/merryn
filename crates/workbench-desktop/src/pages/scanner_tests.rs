//! Exercise the real shell, project lifecycle, table and native save dialog.

use super::{ScannerPage, parse_payloads};
use crate::{
    pages::{PageId, findings::FindingsPage, reports::ReportsPage, results::Results},
    settings::Settings,
    shell::Shell,
    state::{AppState, StartupProject, send_to::ExchangeAction},
    test_support::Fixture,
};
use gpui_kit::{
    AnyWindowHandle, AppContext, Bounds, Entity, Point, ScrollDelta, TestAppContext, WindowBounds,
    WindowOptions, point, px, size,
    test::{TestAppContextExt, TestWindowExt},
};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};
use workbench_core::{
    MemoryCredentialStore,
    tasks::TaskId,
    tools::{
        active::{ActiveFinding, CheckKind},
        findings::Status,
    },
};

const WAIT: Duration = Duration::from_secs(30);

async fn wait_for_scanner_inbox(ui: &Ui, len: usize, cx: &mut TestAppContext) {
    let app = ui.app.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        app.read(cx).inbox.items(PageId::Scanner).len() == len
    })
    .await;
}

struct Ui {
    app: Entity<AppState>,
    shell: Entity<Shell>,
    window: AnyWindowHandle,
    results: Entity<Results>,
}

impl Ui {
    async fn open(cx: &mut TestAppContext, fixture: &Fixture) -> Self {
        Self::open_sized(cx, fixture, size(px(1440.), px(900.))).await
    }

    async fn open_sized(
        cx: &mut TestAppContext,
        fixture: &Fixture,
        window_size: gpui_kit::Size<gpui_kit::Pixels>,
    ) -> Self {
        let ui = cx.update(|cx| {
            let settings = Settings::ephemeral();
            crate::init_app(&settings, cx);
            let app = AppState::install(
                Some(Arc::new(MemoryCredentialStore::new())),
                settings,
                Some(StartupProject::Open(fixture.path.clone())),
                cx,
            );
            let (window, shell) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds {
                        origin: Point::default(),
                        size: window_size,
                    })),
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| Shell::new(window, cx)),
            )
            .unwrap();
            Self {
                app,
                shell,
                window,
                results: AppState::results(cx),
            }
        });
        ui.ready(cx).await;
        ui
    }

    async fn ready(&self, cx: &mut TestAppContext) {
        let app = self.app.clone();
        let results = self.results.clone();
        cx.wait_for(self.window, WAIT, move |_, cx| {
            app.read(cx).project_open()
                && !app.read(cx).history_loading()
                && results.read(cx).data.ready()
        })
        .await;
    }

    fn show<T: 'static>(&self, page: PageId, cx: &mut TestAppContext) -> Entity<T> {
        let entity = cx
            .update_window(self.window, |_, window, cx| {
                self.shell
                    .update(cx, |shell, cx| shell.show(page, window, cx));
                window.render_frame(cx);
                self.shell
                    .read(cx)
                    .page_view(page)
                    .unwrap()
                    .clone()
                    .downcast::<T>()
                    .unwrap()
            })
            .unwrap();
        cx.run_until_parked();
        entity
    }

    fn click(&self, id: &'static str, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, w, cx| {
            w.render_frame(cx);
            w.click(id, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    async fn saved(&self, cx: &mut TestAppContext) {
        let results = self.results.clone();
        cx.wait_for(self.window, WAIT, move |_, cx| {
            let d = &results.read(cx).data;
            !d.saving && d.scanner.control.is_none()
        })
        .await;
        self.results.read_with(cx, |s, _| {
            assert_eq!(s.data.error, None);
            assert_eq!(s.data.scanner.error, None);
        });
    }

    async fn scan(&self, cx: &mut TestAppContext) {
        self.show::<ScannerPage>(PageId::Scanner, cx);
        self.click("scan-history", cx);
        self.saved(cx).await;
        self.results.read_with(cx, |s, _| {
            let p = s.data.scanner.progress.unwrap();
            assert_eq!(p.completed, p.total);
            assert!(!s.data.store.is_empty());
        });
    }
}

#[gpui_kit::test]
async fn scan_table_triage_rescan_and_reopen(cx: &mut TestAppContext) {
    let fixture = Fixture::new("results-triage", 72);
    let ui = Ui::open(cx, &fixture).await;
    ui.scan(cx).await;
    let page = ui.show::<FindingsPage>(PageId::Findings, cx);
    let table = page.read_with(cx, |p, _| p.table.clone());
    let (id, n) = table.read_with(cx, |t, cx| {
        let ids = &t.delegate().ids;
        assert_eq!(ids.len(), ui.results.read(cx).data.store.len());
        (ids[0], ids.len())
    });
    table.update(cx, |t, cx| t.set_selected_row(0, cx));
    cx.run_until_parked();
    cx.update_window(ui.window, |_, w, cx| {
        w.render_frame(cx);
        page.update(cx, |p, cx| {
            p.notes
                .update(cx, |input, cx| input.set_value("Review complete", w, cx));
            p.save(Some(Status::Confirmed), cx);
        });
    })
    .unwrap();
    ui.saved(cx).await;
    ui.scan(cx).await;
    ui.app.update(cx, |s, cx| s.close_project(cx));
    let app = ui.app.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        !app.read(cx).project_busy() && !app.read(cx).project_open()
    })
    .await;
    ui.results
        .read_with(cx, |s, _| assert!(s.data.store.is_empty()));
    ui.app.update(cx, |s, cx| s.open_project(&fixture.path, cx));
    ui.ready(cx).await;
    ui.results.read_with(cx, |s, _| {
        assert_eq!(s.data.store.len(), n);
        let f = s.data.store.get(id).unwrap();
        assert_eq!(f.status, Status::Confirmed);
        assert_eq!(f.notes, "Review complete");
    });
}

#[gpui_kit::test]
async fn custom_check_validation_and_edit(cx: &mut TestAppContext) {
    let fixture = Fixture::new("results-check", 0);
    let ui = Ui::open(cx, &fixture).await;
    let page = ui.show::<ScannerPage>(PageId::Scanner, cx);
    let editor = page.read_with(cx, |p, _| p.editor.clone());
    cx.update_window(ui.window, |_, w, cx| {
        editor.update(cx, |e, cx| e.set_value("{", w, cx))
    })
    .unwrap();
    ui.click("save-check", cx);
    page.read_with(cx, |p, _| {
        assert!(p.error.as_ref().unwrap().contains("invalid policy JSON"))
    });
    cx.update_window(ui.window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("rule-error").is_some());
        page.update(cx, |p, cx| p.edit(None, w, cx));
    })
    .unwrap();
    ui.click("save-check", cx);
    ui.saved(cx).await;
    ui.scan(cx).await;
    ui.results.read_with(cx, |s, _| {
        assert!(s.data.rows().iter().any(|f| f.rule_id == "project.cache"))
    });
    ui.click("delete", cx);
    ui.saved(cx).await;
    ui.results
        .read_with(cx, |s, _| assert!(s.data.scanner.checks.rules.is_empty()));
}

#[gpui_kit::test]
async fn exported_report_matches_visible_preview(cx: &mut TestAppContext) {
    let fixture = Fixture::new("results-report", 0);
    let ui = Ui::open(cx, &fixture).await;
    ui.scan(cx).await;
    let page = ui.show::<ReportsPage>(PageId::Reports, cx);
    let probe = page.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        probe.read(cx).preview.is_some()
    })
    .await;
    cx.update_window(ui.window, |_, w, cx| w.render_frame(cx))
        .unwrap();
    let preview = page.read_with(cx, |p, cx| p.output.read(cx).value().to_string());
    assert!(preview.starts_with("# Findings report"));
    ui.click("export-report", cx);
    assert!(cx.did_prompt_for_new_path());
    let path = fixture.dir.join("report.md");
    cx.simulate_new_path_selection(|_| Some(path.clone()));
    cx.run_until_parked();
    let results = ui.results.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| !results.read(cx).data.writing)
        .await;
    assert_eq!(std::fs::read_to_string(path).unwrap(), preview);
}

#[gpui_kit::test]
async fn live_policy_review_follows_proxy_events(cx: &mut TestAppContext) {
    let fixture = Fixture::new("results-live", 0);
    let ui = Ui::open(cx, &fixture).await;
    ui.show::<ScannerPage>(PageId::Scanner, cx);
    ui.results.update(cx, |s, cx| s.set_live(true, cx));
    ui.app.update(cx, |app, cx| {
        app.set_first_listener_bind("127.0.0.1:0");
        app.toggle_capture(cx);
    });
    let app = ui.app.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        app.read(cx).core.listener_state().is_listening()
    })
    .await;
    let addr = ui
        .app
        .read_with(cx, |s, _| s.core.listener_state().bind_addr().unwrap());
    std::thread::spawn(move || crate::smoke::capture::run_test_binary_exchange(addr))
        .join()
        .unwrap()
        .unwrap();
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
    ui.saved(cx).await;
    ui.results
        .read_with(cx, |s, _| assert!(!s.data.store.is_empty()));
    ui.results.update(cx, |s, cx| s.set_live(false, cx));
    ui.app.update(cx, |s, cx| s.stop_capture(cx));
    let app = ui.app.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        app.read(cx).core.listener_state().is_stopped()
    })
    .await;
}

fn read_fixture_headers(mut reader: impl Read) -> std::io::Result<String> {
    let mut raw = [0_u8; 8192];
    let mut size = 0;
    while size < raw.len() {
        let n = reader.read(&mut raw[size..])?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let start = size.saturating_sub(3);
        size += n;
        if let Some(end) = raw[start..size].windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(String::from_utf8_lossy(&raw[..start + end + 4]).into_owned());
        }
    }
    Err(std::io::ErrorKind::InvalidData.into())
}

#[test]
fn fixture_headers_handle_split_terminators_and_reject_incomplete_input() {
    let first = &b"GET / HTTP/1.1\r\n\r"[..];
    let rest = &b"\nbody"[..];
    assert_eq!(
        read_fixture_headers(first.chain(rest)).unwrap(),
        "GET / HTTP/1.1\r\n\r\n"
    );
    assert_eq!(
        read_fixture_headers(first).unwrap_err().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
    assert_eq!(
        read_fixture_headers(&[b'a'; 8192][..]).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
}

#[gpui_kit::test]
async fn active_scan_runs_payloads_against_loopback(cx: &mut TestAppContext) {
    let fixture = Fixture::new("active-loopback", 0);
    let ui = Ui::open(cx, &fixture).await;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = read_fixture_headers(&mut stream).unwrap();
            let (status, body) = if request.starts_with("GET /?q=baseline") {
                (200, "ok")
            } else if request.contains("merryn-probe") {
                (500, "SQL syntax error: merryn-probe")
            } else {
                (200, "different")
            };
            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        }
    });
    let page = ui.show::<ScannerPage>(PageId::Scanner, cx);
    cx.update_window(ui.window, |_, w, cx| {
        page.update(cx, |page, cx| {
            page.active_tab = 1;
            page.active_request.update(cx, |editor, cx| {
                editor.set_value(
                    format!("GET /?q=baseline HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
                    w,
                    cx,
                )
            });
            page.active_url.update(cx, |input, cx| {
                input.set_value(format!("http://127.0.0.1:{port}/"), w, cx)
            });
            page.active_parameter
                .update(cx, |input, cx| input.set_value("q", w, cx));
            page.active_payloads.update(cx, |editor, cx| {
                editor.set_value("merryn-probe\nplain", w, cx)
            });
        });
    })
    .unwrap();
    ui.app.update(cx, |app, cx| {
        app.start_active_scan(
            format!("GET /?q=baseline HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
            format!("http://127.0.0.1:{port}/"),
            workbench_core::tools::active::InsertionPoint::QueryParameter("q".into()),
            vec!["merryn-probe".into(), "plain".into()],
            cx,
        )
        .unwrap();
    });
    let app = ui.app.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        app.read(cx)
            .tools
            .active_scan
            .run
            .as_ref()
            .is_some_and(|run| {
                let run = run.lock().unwrap();
                run.completed == 2 && run.task_id.is_some()
            })
    })
    .await;
    ui.app.read_with(cx, |app, _| {
        let run = app.tools.active_scan.run.as_ref().unwrap().lock().unwrap();
        assert_eq!(run.completed, 2);
        assert!(run.findings.iter().any(|finding| {
            finding.check == workbench_core::tools::active::CheckKind::StatusChange
        }));
        assert!(run.findings.iter().any(|finding| {
            finding.check == workbench_core::tools::active::CheckKind::ErrorDisclosure
        }));
    });
    server.join().unwrap();
}

#[gpui_kit::test]
async fn invalid_names_never_start_a_task(cx: &mut TestAppContext) {
    use workbench_core::tools::active::InsertionPoint;
    let fixture = Fixture::new("invalid-name", 0);
    let ui = Ui::open(cx, &fixture).await;
    ui.app.update(cx, |app, cx| {
        for point in [
            InsertionPoint::QueryParameter(String::new()),
            InsertionPoint::Header(" \t".into()),
            InsertionPoint::Header("a\r\nb".into()),
        ] {
            let err = app
                .start_active_scan(String::new(), String::new(), point, vec!["test".into()], cx)
                .unwrap_err();
            assert!(err.contains("parameter or header name"));
        }
        assert!(app.task_list().is_empty());
    });
}

#[gpui_kit::test]
async fn cancelling_does_not_wait_for_a_stalled_origin(cx: &mut TestAppContext) {
    let fixture = Fixture::new("cancel-wait", 0);
    let ui = Ui::open(cx, &fixture).await;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    ui.app.update(cx, |app, cx| {
        app.start_active_scan(
            format!("GET / HTTP/1.1\r\nHost: {addr}\r\n\r\n"),
            format!("http://{addr}/"),
            workbench_core::tools::active::InsertionPoint::Body,
            vec!["unused".into()],
            cx,
        )
        .unwrap();
    });
    // Keep the accepted socket alive without ever returning a response.
    let mut socket = None;
    cx.wait_for(ui.window, WAIT, |_, _| {
        socket = listener.accept().ok();
        socket.is_some()
    })
    .await;
    ui.app.update(cx, |app, cx| app.active_scan_cancel(cx));
    let app = ui.app.clone();
    cx.wait_for(ui.window, Duration::from_secs(5), move |_, cx| {
        let run = app
            .read(cx)
            .tools
            .active_scan
            .run
            .as_ref()
            .unwrap()
            .lock()
            .unwrap();
        run.cancelled && run.completed == 0 && run.error.is_none()
    })
    .await;
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    drop(socket);
}

#[gpui_kit::test]
async fn clearing_sent_items_restores_history_selection(cx: &mut TestAppContext) {
    let fixture = Fixture::new("scanner-inbox", 5);
    let ui = Ui::open(cx, &fixture).await;
    ui.show::<ScannerPage>(PageId::Scanner, cx);
    let sent = ui.app.update(cx, |app, cx| {
        let id = app.history_row(1).unwrap().id;
        app.run_exchange_action(id, ExchangeAction::SendTo(PageId::Scanner), cx);
        id
    });
    let app = ui.app.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        !app.read(cx).inbox.items(PageId::Scanner).is_empty()
    })
    .await;
    let selected = ui.app.update(cx, |app, cx| {
        app.select_row(4, cx);
        app.history_row(4).unwrap().id
    });
    ui.results
        .read_with(cx, |s, cx| assert_eq!(s.selection(cx), [sent].into()));
    ui.click("clear-scanner-inbox", cx);
    ui.results
        .read_with(cx, |s, cx| assert_eq!(s.selection(cx), [selected].into()));
}

#[gpui_kit::test]
async fn scanner_drops_private_drafts_and_late_reads_on_project_change(cx: &mut TestAppContext) {
    let first = Fixture::new("private-draft", 4);
    let second = Fixture::new("empty-draft", 2);
    let ui = Ui::open(cx, &first).await;
    let page = ui.show::<ScannerPage>(PageId::Scanner, cx);
    cx.update_window(ui.window, |_, w, cx| {
        page.update(cx, |p, cx| {
            p.active_tab = 1;
            p.active_point = 2;
            p.active_inbox_seen = 2;
            p.active_loaded_url = Some("private input".into());
            for editor in [&p.active_request, &p.active_payloads] {
                editor.update(cx, |e, cx| e.set_value("private draft", w, cx));
            }
            for input in [&p.active_url, &p.active_parameter] {
                input.update(cx, |i, cx| i.set_value("private input", w, cx));
            }
        });
    })
    .unwrap();
    ui.app.update(cx, |app, cx| {
        let id = app.history_row(1).unwrap().id;
        app.run_exchange_action(id, ExchangeAction::SendTo(PageId::Scanner), cx);
        app.close_project(cx);
    });
    let app = ui.app.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        !app.read(cx).project_busy() && !app.read(cx).project_open()
    })
    .await;
    ui.app.read_with(cx, |s, _| {
        assert!(s.inbox.items(PageId::Scanner).is_empty())
    });
    ui.app
        .update(cx, |app, cx| app.open_project(&second.path, cx));
    ui.ready(cx).await;
    ui.show::<ScannerPage>(PageId::Scanner, cx);
    page.read_with(cx, |p, cx| {
        assert_eq!(
            (p.active_tab, p.active_point, p.active_inbox_seen),
            (0, 0, 0)
        );
        assert_eq!(p.active_loaded_url, None);
        assert!(p.active_request.read(cx).value().is_empty());
        assert!(p.active_payloads.read(cx).value().is_empty());
        assert!(p.active_url.read(cx).value().is_empty());
        assert_eq!(p.active_parameter.read(cx).value().to_string(), "q");
    });
}

#[gpui_kit::test]
async fn cancel_then_review_only_the_selected_exchange(cx: &mut TestAppContext) {
    let fixture = Fixture::new("results-cancel", 66);
    let ui = Ui::open(cx, &fixture).await;
    ui.show::<ScannerPage>(PageId::Scanner, cx);
    ui.results.update(cx, |s, cx| {
        s.scan(false, cx);
        s.data.scanner.control.as_ref().unwrap().cancel();
    });
    ui.saved(cx).await;
    ui.results.read_with(cx, |s, _| {
        assert!(s.data.scanner.progress.unwrap().cancelled);
        assert!(s.data.store.is_empty());
    });
    let selected = ui.app.update(cx, |app, cx| {
        app.select_row(4, cx);
        app.history_row(4).unwrap().id
    });
    ui.click("selection", cx);
    ui.saved(cx).await;
    ui.results.read_with(cx, |s, _| {
        assert_eq!(s.data.scanner.progress.unwrap().total, 1);
        assert!(!s.data.store.is_empty());
        for f in s.data.rows() {
            assert_eq!(f.evidence[0].exchange_id, selected.as_i64());
        }
    });
}

#[gpui_kit::test]
async fn active_findings_list_is_bounded_scrollable_and_keeps_controls_visible(
    cx: &mut TestAppContext,
) {
    let make_run = || {
        let findings = (0..60)
            .map(|i| ActiveFinding {
                check: CheckKind::ErrorDisclosure,
                payload: format!("payload-{i}"),
                title: format!("Finding #{i}"),
                severity: "medium",
                description: format!("Synthetic active finding description for item {i}."),
                baseline_status: 200,
                observed_status: 500,
                baseline_length: 100,
                observed_length: 250,
            })
            .collect();
        Arc::new(Mutex::new(crate::state::active_scan::ActiveRun {
            payloads: (0..100).map(|i| format!("payload-{i}")).collect(),
            completed: 60,
            findings,
            error: None,
            cancelled: false,
            baseline: None,
            task_id: Some(TaskId(1)),
        }))
    };

    for (name, window_size) in [
        ("active-layout-standard", size(px(1440.), px(900.))),
        ("active-layout-compact", size(px(1024.), px(680.))),
    ] {
        let fixture = Fixture::new(name, 0);
        let ui = Ui::open_sized(cx, &fixture, window_size).await;
        let page = ui.show::<ScannerPage>(PageId::Scanner, cx);
        ui.app.update(cx, |app, cx| {
            app.tools.active_scan.run = Some(make_run());
            cx.notify();
        });
        cx.update_window(ui.window, |_, w, cx| {
            page.update(cx, |p, cx| {
                p.active_tab = 1;
                cx.notify();
            });
            w.render_frame(cx);

            let viewport_h = window_size.height;
            let editors = w.find("active-editors").bounds();
            let start = w.find("start-active-scan").bounds();
            let cancel = w.find("cancel-active-scan").bounds();
            let findings = w.find("active-findings").bounds();
            let first_before = w.find(("active-finding", 0usize)).bounds();
            let payload_bounds = w.find(("active-finding-payload", 0usize)).bounds();
            let last_before = w.find(("active-finding", 59usize)).bounds();

            assert!(
                payload_bounds.size.height > px(0.)
                    && payload_bounds.top() >= first_before.top()
                    && payload_bounds.bottom() <= first_before.bottom(),
                "{name}: finding payload bounds {:?} were not visible inside the row {:?}",
                payload_bounds,
                first_before
            );

            assert!(
                editors.size.height >= px(140.),
                "{name}: editors collapsed to {:?}",
                editors.size.height
            );
            assert!(
                editors.bottom() <= start.top(),
                "{name}: editors {:?} overlapped start button {:?}",
                editors,
                start
            );
            assert!(
                start.size.height > px(0.) && start.bottom() <= viewport_h,
                "{name}: start button {:?} clipped outside viewport {:?}",
                start,
                viewport_h
            );
            assert!(
                cancel.size.height > px(0.) && cancel.bottom() <= viewport_h,
                "{name}: cancel button {:?} clipped outside viewport {:?}",
                cancel,
                viewport_h
            );
            assert!(
                findings.size.height > px(0.) && findings.size.height <= px(220.5),
                "{name}: findings height {:?} was not bounded to 220px",
                findings.size.height
            );
            assert!(
                findings.bottom() <= viewport_h,
                "{name}: findings {:?} overflowed viewport {:?}",
                findings,
                viewport_h
            );
            assert!(
                last_before.bottom() > findings.bottom(),
                "{name}: expected findings rows to overflow scrollable container (last {:?}, list {:?})",
                last_before,
                findings
            );

            w.scroll(
                "active-findings",
                ScrollDelta::Pixels(point(px(0.), px(-200.))),
                cx,
            );
            w.render_frame(cx);

            let first_after = w.find(("active-finding", 0usize)).bounds();
            assert!(
                first_after.origin.y < first_before.origin.y,
                "{name}: findings list did not scroll vertically (before {:?}, after {:?})",
                first_before.origin.y,
                first_after.origin.y
            );
        })
        .unwrap();
    }
}

#[test]
fn payload_lines_preserve_whitespace() {
    assert_eq!(
        parse_payloads(" probe \n\nplain\r\n "),
        vec![" probe ".to_string(), "plain".to_string(), " ".to_string()]
    );
}

#[gpui_kit::test]
async fn failed_active_scan_does_not_block_retry(cx: &mut TestAppContext) {
    let fixture = Fixture::new("active-retry", 0);
    let ui = Ui::open(cx, &fixture).await;
    ui.app.update(cx, |app, cx| {
        let make_run = |error: Option<&str>| {
            Arc::new(Mutex::new(crate::state::active_scan::ActiveRun {
                payloads: vec!["test".into()],
                completed: 0,
                findings: Vec::new(),
                error: error.map(str::to_string),
                cancelled: false,
                baseline: None,
                task_id: Some(TaskId(1)),
            }))
        };
        app.tools.active_scan.run = Some(make_run(Some("boom")));
        let err = app
            .start_active_scan(
                "GET / HTTP/1.1\r\n\r\n".into(),
                "http://127.0.0.1:1/".into(),
                workbench_core::tools::active::InsertionPoint::Body,
                vec!["test".into()],
                cx,
            )
            .unwrap_err();
        assert!(err.contains("Host header"), "unexpected error: {err}");

        app.tools.active_scan.run = Some(make_run(None));
        let err = app
            .start_active_scan(
                "GET / HTTP/1.1\r\n\r\n".into(),
                "http://127.0.0.1:1/".into(),
                workbench_core::tools::active::InsertionPoint::Body,
                vec!["test".into()],
                cx,
            )
            .unwrap_err();
        assert!(err.contains("already running"), "unexpected error: {err}");
    });
}

#[gpui_kit::test]
async fn scanner_loads_later_sent_exchanges_without_replacing_drafts(cx: &mut TestAppContext) {
    let fixture = Fixture::new("scanner-inbox-later", 5);
    let ui = Ui::open(cx, &fixture).await;
    let page = ui.show::<ScannerPage>(PageId::Scanner, cx);
    let send_row = |ui: &Ui, row: usize, cx: &mut TestAppContext| {
        ui.app.update(cx, |app, cx| {
            let id = app.history_row(row).unwrap().id;
            app.run_exchange_action(id, ExchangeAction::SendTo(PageId::Scanner), cx);
        });
    };
    send_row(&ui, 1, cx);
    wait_for_scanner_inbox(&ui, 1, cx).await;
    cx.update_window(ui.window, |_, w, cx| {
        page.update(cx, |p, cx| {
            p.active_tab = 1;
            cx.notify();
        });
        w.render_frame(cx);
    })
    .unwrap();
    let first = ui
        .app
        .read_with(cx, |app, _| app.inbox.items(PageId::Scanner)[0].clone());
    page.read_with(cx, |p, cx| {
        assert_eq!(p.active_request.read(cx).value().to_string(), first.request);
        assert_eq!(p.active_url.read(cx).value().to_string(), first.url);
    });

    send_row(&ui, 2, cx);
    wait_for_scanner_inbox(&ui, 2, cx).await;
    let second = ui
        .app
        .read_with(cx, |app, _| app.inbox.items(PageId::Scanner)[1].clone());
    cx.update_window(ui.window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("load-sent-request").is_some());
    })
    .unwrap();
    page.read_with(cx, |p, cx| {
        assert_eq!(p.active_request.read(cx).value().to_string(), first.request);
    });
    ui.click("load-sent-request", cx);
    page.read_with(cx, |p, cx| {
        assert_eq!(
            p.active_request.read(cx).value().to_string(),
            second.request
        );
        assert_eq!(p.active_url.read(cx).value().to_string(), second.url);
        assert_eq!(p.active_inbox_seen, 2);
    });

    send_row(&ui, 3, cx);
    wait_for_scanner_inbox(&ui, 3, cx).await;
    let third = ui
        .app
        .read_with(cx, |app, _| app.inbox.items(PageId::Scanner)[2].clone());
    cx.update_window(ui.window, |_, w, cx| {
        page.update(cx, |p, cx| {
            p.active_request
                .update(cx, |editor, cx| editor.set_value("", w, cx));
        });
        w.render_frame(cx);
    })
    .unwrap();
    page.read_with(cx, |p, cx| {
        assert_eq!(p.active_request.read(cx).value().to_string(), third.request);
        assert_eq!(p.active_url.read(cx).value().to_string(), third.url);
        assert_eq!(p.active_inbox_seen, 3);
    });
}

#[test]
fn catalog_matches_registered_checks() {
    let checks = workbench_core::tools::passive::PassiveScanner::default();
    let mut ids = super::BUILTIN_CHECKS
        .iter()
        .map(|(id, _, _)| *id)
        .collect::<Vec<_>>();
    ids.sort_unstable();
    assert_eq!(ids, checks.ids().collect::<Vec<_>>());
}
