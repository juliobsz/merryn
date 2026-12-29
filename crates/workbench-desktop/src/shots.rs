//! Screenshot harness: renders every registered page of the real shell
//! headlessly, with Metal and real text, to `target/shots/<page>-<theme>.png`.
//!
//! ```sh
//! cargo test -p workbench-desktop shots -- --ignored --test-threads=1
//! ```
//!
//! Each run opens a decorated fixture project (synthetic history, a few
//! realistic JSON/HTML exchanges, notes, colors and scope rules) at
//! 1440×900, visits every page in [`crate::pages::PAGES`] in both themes and
//! saves one PNG per page. A new page needs no change here; to stage richer
//! content for it, add a step to [`prepare_page`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{
    AnyWindowHandle, AppContext, Entity, HeadlessAppContext, PlatformTextSystem, px, size,
};
use workbench_core::MemoryCredentialStore;

use crate::pages::PageId;
use crate::settings::{Settings, ThemePreference};
use crate::shell::Shell;
use crate::state::send_to::ExchangeAction;
use crate::state::{AppState, StartupProject};
use crate::test_support::Fixture;

struct Harness {
    cx: HeadlessAppContext,
    window: AnyWindowHandle,
    shell: Entity<Shell>,
    state: Entity<AppState>,
    out: PathBuf,
    theme: &'static str,
}

fn out_dir() -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/shots");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

impl Harness {
    fn page<T: 'static>(
        &mut self,
        id: PageId,
        f: impl FnOnce(&mut T, &mut gpui_kit::Window, &mut gpui_kit::Context<T>),
    ) {
        self.show(id);
        let shell = self.shell.clone();
        self.cx
            .update_window(self.window, |_, window, cx| {
                let page = shell
                    .read(cx)
                    .page_view(id)
                    .unwrap()
                    .clone()
                    .downcast::<T>()
                    .unwrap();
                page.update(cx, |p, cx| f(p, window, cx));
            })
            .unwrap();
        self.settle();
    }

    fn launch(theme: ThemePreference, project: &Path) -> Self {
        let text_system: Arc<dyn PlatformTextSystem> = Arc::new(gpui_apple::AppleTextSystem::new());
        let mut cx = HeadlessAppContext::with_platform(
            text_system,
            Arc::new(crate::assets::AppAssets),
            gpui_kit::platform::current_headless_renderer,
        );
        let mut settings = Settings::ephemeral();
        settings.data.theme = theme;
        let state = cx.update(|cx| {
            crate::init_app(&settings, cx);
            AppState::install(
                Some(Arc::new(MemoryCredentialStore::new())),
                settings,
                Some(StartupProject::Open(project.to_path_buf())),
                cx,
            )
        });
        let mut shell = None;
        let window = cx
            .open_window(size(px(1440.), px(900.)), |window, cx| {
                let view = cx.new(|cx| Shell::new(window, cx));
                shell = Some(view.clone());
                cx.new(|cx| gpui_kit::base::Root::new(view, window, cx))
            })
            .expect("open the shell window")
            .into();
        let mut this = Self {
            cx,
            window,
            shell: shell.unwrap(),
            state,
            out: out_dir(),
            theme: match theme {
                ThemePreference::Dark => "dark",
                ThemePreference::Light | ThemePreference::System => "light",
            },
        };
        this.settle_until(|s| s.project_open() && !s.history_loading());
        this
    }

    /// Runs tasks and advances the clock until `done` holds (or 5 s pass).
    fn settle_until(&mut self, done: impl Fn(&AppState) -> bool) {
        for _ in 0..500 {
            self.cx.run_until_parked();
            let ok = self.cx.update(|cx| done(self.state.read(cx)));
            if ok {
                break;
            }
            self.cx.advance_clock(Duration::from_millis(10));
        }
        self.settle();
    }

    fn settle(&mut self) {
        for _ in 0..4 {
            self.cx.run_until_parked();
            self.cx.advance_clock(Duration::from_millis(200));
            self.redraw();
        }
        self.cx.run_until_parked();
    }

    fn redraw(&mut self) {
        let _ = self
            .cx
            .update_window(self.window, |_, window, _| window.refresh());
    }

    fn state(&mut self, f: impl FnOnce(&mut AppState, &mut gpui_kit::Context<AppState>)) {
        let state = self.state.clone();
        self.cx.update(|cx| state.update(cx, f));
    }

    fn show(&mut self, page: PageId) {
        let shell = self.shell.clone();
        self.cx
            .update_window(self.window, |_, window, cx| {
                shell.update(cx, |shell, cx| shell.show(page, window, cx));
            })
            .unwrap();
        self.settle();
    }

    fn capture(&mut self, name: &str) -> PathBuf {
        if [
            "ai-assistant",
            "settings",
            "history-",
            "http-history",
            "sitemap",
            "logger",
            "organizer",
            "search",
            "scanner",
            "tasks",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
        {
            use gpui_kit::component::WindowExt;
            self.cx
                .update_window(self.window, |_, w, cx| w.clear_notifications(cx))
                .unwrap();
        }
        self.settle();
        let image = self
            .cx
            .capture_screenshot(self.window)
            .expect("capture a screenshot");
        let path = self.out.join(format!("{name}-{}.png", self.theme));
        image.save(&path).expect("save the screenshot");
        path
    }
}

/// Stages content that makes `page` worth looking at.
fn prepare_page(h: &mut Harness, page: PageId) {
    match page {
        PageId::Tasks => {
            use workbench_core::tasks::{TaskHandle, TaskKind};
            h.show(page);
            h.capture("tasks-empty");
            h.state(|s, cx| {
                let hold = |done: u64, detail: &'static str| {
                    move |task: TaskHandle| async move {
                        task.set_done(done);
                        task.set_detail(detail);
                        task.cancelled().await;
                    }
                };
                s.spawn_task(
                    TaskKind::ContentDiscovery,
                    "Folders of api.example.test",
                    None,
                    |task| async { task.finish(Err("The host closed the connection.".into())) },
                    cx,
                );
                let paused = s.spawn_task(
                    TaskKind::Crawler,
                    "Crawl shop.example.test",
                    None,
                    hold(48, "https://shop.example.test/products?page=4"),
                    cx,
                );
                s.pause_task(paused, cx);
                s.spawn_task(
                    TaskKind::Fuzzer,
                    "POST /api/login",
                    Some(1200),
                    hold(450, "payload 450"),
                    cx,
                );
            });
            std::thread::sleep(Duration::from_millis(100));
        }
        PageId::Decoder | PageId::Comparer | PageId::Jwt => {
            use crate::pages::{comparer::ComparerPage, decoder::DecoderPage, jwt::JwtPage};
            h.show(page);
            h.cx.update_window(h.window, |_, window, cx| {
                let view = h.shell.read(cx).page_view(page).unwrap().clone();
                match page {
                    PageId::Decoder => view
                        .downcast::<DecoderPage>()
                        .unwrap()
                        .update(cx, |p, cx| p.example(window, cx)),
                    PageId::Comparer => view
                        .downcast::<ComparerPage>()
                        .unwrap()
                        .update(cx, |p, cx| p.example(window, cx)),
                    PageId::Jwt => view
                        .downcast::<JwtPage>()
                        .unwrap()
                        .update(cx, |p, cx| p.example(window, cx)),
                    _ => unreachable!(),
                }
            })
            .unwrap();
        }
        PageId::Search => {
            h.show(page);
            h.capture("search-empty");
            h.page::<crate::pages::search::SearchPage>(page, |p, w, cx| {
                p.input
                    .update(cx, |i, cx| i.set_value("application/json", w, cx));
                p.options.regex = true;
                p.options.side = Some(workbench_core::tools::query::Side::Response);
                p.run(cx);
            });
            h.settle_until(|s| !s.search.running);
            h.page::<crate::pages::search::SearchPage>(page, |p, _, cx| {
                p.table.update(cx, |t, cx| t.set_selected_row(1, cx));
            });
        }
        PageId::Organizer => {
            h.show(page);
            h.capture("organizer-empty");
            h.state(|s, cx| {
                s.edit_collection(None, "Product catalog", cx);
                s.add_to_collection(0, s.history_row(0).unwrap().id, cx);
                s.edit_collection(None, "Session review", cx);
                for i in [3, 0, 1] {
                    s.add_to_collection(1, s.history_row(i).unwrap().id, cx);
                }
                s.organizer.collections[1].items[0].note =
                    "Login returns a session cookie and user roles.".into();
                s.save_organizer(cx);
            });
        }
        PageId::History => {
            // Select the JSON login exchange and mark two rows for export.
            h.state(|s, cx| s.show_history_rows(0..40, cx));
            h.settle();
            h.state(|s, cx| {
                s.select_row(1, cx);
                if let Some(id) = s.history_row(1).map(|r| r.id) {
                    s.toggle_export_mark(id, cx);
                }
                if let Some(id) = s.history_row(3).map(|r| r.id) {
                    s.toggle_export_mark(id, cx);
                }
            });
            h.settle_until(|s| {
                matches!(
                    s.messages.response,
                    crate::state::message::BodyLoad::Ready(_)
                )
            });
        }
        PageId::MatchReplace => {
            h.state(|s, cx| {
                s.load_match_presets(cx);
                s.toggle_match_rule(2, cx);
                s.add_match_rule(cx);
                let index = s.match_replace.selected;
                s.edit_match_rule(index, cx, |rule| {
                    rule.name = "Rename product".into();
                    rule.part = workbench_core::rules::RulePart::RequestBody;
                    rule.matcher = workbench_core::rules::Matcher::Regex("old (\\w+)".into());
                    rule.operation = workbench_core::rules::RuleOperation::Replace("new $1".into());
                    rule.condition = Some("req.path cont /api/".into());
                });
            });
        }
        PageId::Intercept | PageId::WebSockets => stage_live(h, page),
        PageId::Proxy => {
            h.state(|s, cx| {
                if s.snapshot().trust.identity().is_none() {
                    s.create_project_ca(cx);
                }
            });
            h.settle_until(|s| !s.core.trust_busy());
            // Two listeners (one running), a pass-through host, a DNS
            // override and an upstream proxy with an invalid port.
            h.state(|s, cx| {
                s.set_first_listener_bind("127.0.0.1:18080");
                let key = s.proxy.next_key();
                s.edit_proxy_draft(cx, |d| {
                    d.listeners
                        .push(crate::state::proxy_settings::ListenerDraft {
                            key,
                            bind: "0.0.0.0:18443".into(),
                            allow_remote: true,
                            invisible: true,
                            invisible_tls_port: "443".into(),
                            auto_start: true,
                        });
                    d.pass_through = vec!["*.bank.example".into(), "pinned.example.com".into()];
                    d.dns = vec![("api.staging.example".into(), "10.0.4.20".into())];
                    d.upstream = crate::state::proxy_settings::UpstreamChoice::Socks5;
                    d.upstream_host = "127.0.0.1".into();
                    d.upstream_port = "99999".into();
                });
                s.save_proxy_settings(cx);
                if let Some(first) = s.proxy.draft.listeners.first().map(|r| r.key) {
                    s.start_listener(first, cx);
                }
            });
            h.settle_until(|s| s.running_listener_count() == 1 && !s.listeners_transitioning());
            crate::pages::automation_shots::settle(&mut h.cx);
        }
        PageId::Scanner => {
            use crate::pages::scanner::ScannerPage;
            let results = h.cx.update(AppState::results);
            for empty in [PageId::Findings, PageId::Reports, PageId::Scanner] {
                h.show(empty);
                h.capture(&format!("{}-empty", empty.slug()));
            }
            let scanner = h.cx.update(|cx| {
                h.shell
                    .read(cx)
                    .page_view(page)
                    .unwrap()
                    .clone()
                    .downcast::<ScannerPage>()
                    .unwrap()
            });
            h.cx.update_window(h.window, |_, window, cx| {
                scanner.update(cx, |page, cx| {
                    let text = page
                        .editor
                        .read(cx)
                        .value()
                        .replace("header-absent", "header-missing");
                    page.editor
                        .update(cx, |editor, cx| editor.set_value(text, window, cx));
                });
            })
            .unwrap();
            h.settle();
            h.cx.update(|cx| scanner.update(cx, |page, cx| page.submit(cx)));
            h.capture("scanner-rule-error");
            h.cx.update_window(h.window, |_, window, cx| {
                scanner.update(cx, |page, cx| page.edit(None, window, cx));
            })
            .unwrap();
            h.cx.update(|cx| {
                scanner.update(cx, |page, cx| page.submit(cx));
                results.update(cx, |s, cx| s.scan(false, cx));
            });
            h.settle();
            h.cx.update(|cx| assert!(!results.read(cx).data.store.is_empty()));
            h.state(|s, cx| {
                let id = s.history_row(1).unwrap().id;
                s.run_exchange_action(id, ExchangeAction::SendTo(PageId::Scanner), cx);
            });
            h.settle_until(|s| !s.inbox.items(PageId::Scanner).is_empty());
            h.capture("scanner-sent");
            h.state(|s, cx| {
                s.inbox.take(PageId::Scanner);
                cx.notify();
            });
            h.cx.update_window(h.window, |_, window, cx| {
                scanner.update(cx, |page, cx| {
                    page.active_tab = 1;
                    page.active_request.update(cx, |editor, cx| {
                        editor.set_value(
                            "GET /search?q=baseline HTTP/1.1\r\nHost: api.example.test\r\n\r\n",
                            window,
                            cx,
                        )
                    });
                    page.active_url.update(cx, |input, cx| {
                        input.set_value("https://api.example.test/search", window, cx)
                    });
                    page.active_parameter
                        .update(cx, |input, cx| input.set_value("q", window, cx));
                    page.active_payloads.update(cx, |editor, cx| {
                        editor.set_value("merryn-probe\n'\n<probe>", window, cx)
                    });
                });
            })
            .unwrap();
            h.settle();
            h.capture("scanner-active");
        }
        PageId::Findings => {
            let results = h.cx.update(AppState::results);
            h.show(page);
            h.capture("findings-list");
            h.cx.update(|cx| {
                results.update(cx, |s, cx| {
                    let finding = s
                        .data
                        .rows()
                        .into_iter()
                        .find(|f| f.host == "shop.example.test" && f.cwe.is_some())
                        .unwrap();
                    s.select(Some(finding.id), cx);
                })
            });
            h.settle();
            h.capture("findings-detail");
            h.cx.update(|cx| {
                results.update(cx, |s, cx| {
                    let finding = s
                        .data
                        .rows()
                        .into_iter()
                        .find(|f| f.host == "shop.example.test" && f.rule_id == "project.cache")
                        .unwrap();
                    let (id, evidence) = (finding.id, finding.evidence[0].clone());
                    s.select(Some(id), cx);
                    s.open_evidence(evidence, cx);
                })
            });
            h.capture("findings-evidence");
            h.cx.update(|cx| results.update(cx, |s, cx| s.select(None, cx)));
        }
        PageId::Scripts => {
            crate::pages::automation_shots::stage_scripts(&h.state.clone(), &mut h.cx)
        }
        PageId::Workflows => {
            crate::pages::automation_shots::stage_workflows(&h.state.clone(), &mut h.cx)
        }
        PageId::Plugins => {
            crate::pages::automation_shots::stage_plugins(&h.state.clone(), &mut h.cx);
            h.settle_until(|s| !s.automation.plugins.installed.is_empty());
        }
        PageId::Files => crate::pages::automation_shots::stage_files(&h.state.clone(), &mut h.cx),
        PageId::Replay => prepare_replay(h),
        _ => {}
    }
}

/// Real traffic through the listener the Proxy page started: a held request,
/// or a finished WebSocket conversation.
fn stage_live(h: &mut Harness, page: PageId) {
    use crate::state::intercept::HeldId;
    use crate::tests::e2e;
    let listener = h.cx.update(|cx| {
        let state = h.state.read(cx);
        state.core.listener_state().bind_addr()
    });
    let Some(proxy) = listener else { return };
    if page == PageId::WebSockets {
        let origin = e2e::ws_echo_origin();
        let _ = std::thread::spawn(move || {
            e2e::websocket_via_proxy(proxy, origin, "{\"type\":\"subscribe\",\"room\":42}")
        })
        .join();
        return;
    }
    h.state(|s, cx| s.toggle_intercept_requests(cx));
    let origin = crate::tests::replay::Origin::start(crate::tests::replay::json_ok).addr;
    std::thread::spawn(move || {
        e2e::http_via_proxy(
            proxy,
            "POST",
            origin,
            "/api/transfer?dry_run=1",
            "Content-Type: application/json\r\n",
            "{\"to\":\"acct-7\",\"amount\":120}",
        )
    });
    wait_real(h, |s| !s.held_http().is_empty());
    h.state(|s, cx| {
        s.intercept.selected = s.held_http().first().map(|item| HeldId::Http(item.id));
        cx.notify();
    });
}

/// Replay states: empty, a failed send, an unknown variable, the
/// inspector, and (captured by the caller) a session with a response.
fn prepare_replay(h: &mut Harness) {
    use crate::state::replay::SessionNotice;
    use crate::widgets::target_bar::TargetSpec;
    use workbench_core::tools::env::Variable;

    h.show(PageId::Replay);
    h.capture("replay-empty");
    // Environments the requests use.
    h.state(|s, cx| {
        let staging = s.env_add("Staging", cx);
        s.env_set_active(Some(&staging), cx);
        for (name, value, secret) in [
            (
                "api_token",
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiI0MiJ9.c2lnbmF0dXJl",
                true,
            ),
            ("user_id", "42", false),
            ("base_path", "/api/v2", false),
        ] {
            let ix = s.environment.get(&staging).map_or(0, |e| e.variables.len());
            s.env_add_variable(&staging, cx);
            s.env_set_variable(
                &staging,
                ix,
                Variable {
                    name: name.into(),
                    value: value.into(),
                    secret,
                },
                cx,
            );
        }
        s.env_add("Production", cx);
        s.env_select(&staging, cx);
    });
    // A session sent from history: its .test host doesn't resolve.
    let id =
        h.cx.update(|cx| h.state.read(cx).history_row(1).map(|r| r.id));
    if let Some(id) = id {
        h.state(|s, cx| s.run_exchange_action(id, ExchangeAction::SendTo(PageId::Replay), cx));
        h.settle();
        h.state(|s, cx| {
            if let Some(sid) = s.replay.workspace.active.clone() {
                s.replay_send(&sid, cx);
            }
        });
        wait_real(h, |s| {
            s.replay.active().is_some_and(|a| !a.history.is_empty())
        });
        h.capture("replay-error");
    }
    // A live local origin for a real response.
    let origin = crate::tests::replay::Origin::start(crate::tests::replay::json_ok);
    let target = TargetSpec {
        tls: false,
        host: origin.addr.ip().to_string(),
        port: origin.addr.port().to_string(),
        sni: String::new(),
    };
    h.state(|s, cx| {
        let sid = s.replay_new_session(cx);
        s.replay_rename(&sid, "Unknown variable", cx);
        s.replay_set_target(&sid, target.clone(), cx);
        s.replay_replace_request(
            &sid,
            "GET {{base_path}}/users/{{user_id}}/orders?since={{since}} HTTP/1.1\nHost: shop.example.test\nAuthorization: Bearer {{api_token}}\n\n".into(),
            cx,
        );
        s.replay_send(&sid, cx);
    });
    h.settle_until(|s| {
        s.replay
            .active()
            .and_then(|a| s.replay.runtime(&a.id))
            .is_some_and(|r| matches!(r.notice, Some(SessionNotice::UnknownVariables(_))))
    });
    h.capture("replay-unknown-variable");
    h.state(|s, cx| {
        let collection = s.replay_new_collection("Checkout flow", cx);
        let sid = s.replay_new_session(cx);
        s.replay_rename(&sid, "Create order", cx);
        s.replay_move_to_collection(&sid, Some(&collection), cx);
        s.replay_set_target(&sid, target.clone(), cx);
        s.replay_replace_request(
            &sid,
            "POST /api/v2/orders?coupon=SPRING%2024&ref=email HTTP/1.1\nHost: shop.example.test\nAuthorization: Bearer {{api_token}}\nContent-Type: application/json\nCookie: session=7f3a9c2e; theme=dark\nContent-Length: 0\n\n{\"user\":{\"id\":42,\"email\":\"ada@example.test\"},\"items\":[{\"sku\":\"A-100\",\"qty\":2}],\"note\":\"leave at the door\"}".into(),
            cx,
        );
        s.replay_send(&sid, cx);
    });
    wait_real(h, |s| {
        s.replay.active().is_some_and(|a| a.history.len() == 1)
    });
    h.state(|s, cx| {
        if let Some(sid) = s.replay.workspace.active.clone() {
            s.replay_send(&sid, cx);
        }
    });
    wait_real(h, |s| {
        s.replay.active().is_some_and(|a| a.history.len() == 2)
    });
    let page = h.cx.update(|cx| {
        h.shell.read(cx).page_view(PageId::Replay).and_then(|v| {
            v.clone()
                .downcast::<crate::pages::replay::ReplayPage>()
                .ok()
        })
    });
    if let Some(page) = page {
        h.cx.update(|cx| page.update(cx, |p, cx| p.toggle_inspector(cx)));
        h.settle();
        h.capture("replay-inspector");
        h.cx.update(|cx| page.update(cx, |p, cx| p.toggle_inspector(cx)));
    }
}

/// Like [`Harness::settle_until`], also waiting in real time (up to 15 s)
/// for network work on other threads.
fn wait_real(h: &mut Harness, done: impl Fn(&AppState) -> bool) {
    let start = std::time::Instant::now();
    loop {
        h.settle_until(&done);
        let ok = h.cx.update(|cx| done(h.state.read(cx)));
        if ok || start.elapsed() > Duration::from_secs(15) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `SHOTS_PAGES=proxy,scripts` renders only pages whose slug is listed
/// (and skips the overlays and no-project states).
fn wanted(page: PageId) -> bool {
    match std::env::var("SHOTS_PAGES") {
        Ok(list) if !list.trim().is_empty() => list.split(',').any(|s| s.trim() == page.slug()),
        _ => true,
    }
}

fn assistant_states(h: &mut Harness) {
    use crate::pages::assistant::{AssistantPage, PanelTab, QuickAction};
    use crate::state::assistant::Phase;
    let origin = crate::tests::replay::Origin::start(crate::tests::assistant::fake_provider);
    h.state(|s, cx| crate::tests::assistant::setup_provider(s, origin.addr, cx));
    wait_real(h, |s| s.assistant.selected_item().is_some());
    h.page::<AssistantPage>(PageId::Assistant, |p, w, cx| {
        p.base_url.update(cx, |i, cx| {
            i.set_value(format!("http://{}", origin.addr), w, cx)
        });
        p.rewrite_open = true;
        cx.notify();
    });
    h.capture("ai-assistant-rewrite");
    h.page::<AssistantPage>(PageId::Assistant, |p, _, cx| {
        p.rewrite_open = false;
        p.quick_action(QuickAction::Explain, cx)
    });
    wait_real(h, |s| matches!(s.assistant.phase, Phase::Review(_)));
    h.capture("ai-assistant-preview");
    h.state(|s, cx| s.assistant_confirm(cx));
    wait_real(h, |s| matches!(s.assistant.phase, Phase::Approval(_)));
    h.capture("ai-assistant-approval");
    h.state(|s, cx| s.assistant_resolve(true, cx));
    wait_real(h, |s| !s.assistant.busy());
    h.capture("ai-assistant-reply");
    h.state(|s, cx| {
        s.assistant_send(
            crate::state::assistant::Prompt::Text("Which headers are present?".into()),
            true,
            cx,
        );
    });
    wait_real(h, |s| matches!(s.assistant.phase, Phase::Review(_)));
    h.capture("ai-assistant-followup");
    h.state(|s, cx| s.assistant_cancel_review(cx));
    h.page::<AssistantPage>(PageId::Assistant, |p, _, cx| {
        p.panel = PanelTab::Permissions;
        cx.notify();
    });
    h.capture("ai-assistant-permissions");
    h.page::<AssistantPage>(PageId::Assistant, |p, _, cx| {
        p.panel = PanelTab::Provider;
        cx.notify();
    });
}

fn settings_states(h: &mut Harness, dir: &Path) {
    use crate::pages::settings::{SettingsPage, SettingsTab};
    let page = PageId::Settings;
    for (tab, name) in [
        (SettingsTab::Shortcuts, "shortcuts"),
        (SettingsTab::Integrations, "integrations"),
        (SettingsTab::Profiles, "profiles"),
    ] {
        h.page::<SettingsPage>(page, |p, _, cx| {
            p.tab = tab;
            cx.notify();
        });
        h.capture(&format!("settings-{name}"));
        match tab {
            SettingsTab::Shortcuts => {
                h.page::<SettingsPage>(page, |p, w, cx| p.record("project.new".into(), w, cx));
                h.capture("settings-record");
                h.page::<SettingsPage>(page, |p, _, cx| {
                    p.candidate = Some(crate::secondary!("o").into());
                    cx.notify()
                });
                h.capture("settings-conflict");
                h.page::<SettingsPage>(page, |p, _, cx| p.stop_recording(cx));
            }
            SettingsTab::Integrations => {
                h.page::<SettingsPage>(page, |p, w, cx| {
                    p.bind.update(cx, |i, cx| i.set_value("127.0.0.1:0", w, cx))
                });
                h.state(|s, cx| {
                    s.set_api_bind("127.0.0.1:0", cx);
                    s.start_api(cx)
                });
                wait_real(h, |s| s.integrations.addr().is_some());
                h.capture("settings-running");
                h.state(|s, cx| s.toggle_api_token(cx));
                h.capture("settings-token");
                h.state(|s, cx| s.toggle_api_token(cx));
                h.state(|s, cx| s.stop_api(cx));
            }
            SettingsTab::Profiles => {
                let path = dir.join("staging.json");
                h.state(|s, cx| {
                    let mut profile = s.export_profile();
                    profile.appearance.as_mut().unwrap().family = "nord".into();
                    profile
                        .scope
                        .as_mut()
                        .unwrap()
                        .push(crate::state::profiles::ScopeEntry {
                            kind: "in".into(),
                            pattern: "api.shop.example.test".into(),
                        });
                    profile
                        .shortcuts
                        .as_mut()
                        .unwrap()
                        .insert("page.replay".into(), vec![crate::secondary!("4").into()]);
                    std::fs::write(&path, serde_json::to_string_pretty(&profile).unwrap()).unwrap();
                    s.preview_profile_import(&path, cx);
                });
                h.capture("settings-import");
                std::fs::write(&path, "{}").unwrap();
                h.state(|s, cx| s.preview_profile_import(&path, cx));
                h.capture("settings-invalid-profile");
                h.state(|s, cx| s.cancel_profile_import(cx));
            }
            SettingsTab::Appearance => {}
        }
    }
    h.page::<SettingsPage>(page, |p, _, cx| {
        p.tab = SettingsTab::Appearance;
        cx.notify();
    });
    h.cx.update_window(h.window, |_, w, cx| {
        crate::shell::theme::edit(Some(w), cx, |s| {
            s.theme_family = "nord".into();
            s.accent = Some("#8b5cf6".into());
        })
    })
    .unwrap();
    h.capture("settings-custom");
    for family in ["solarized", "forest"] {
        h.cx.update_window(h.window, |_, w, cx| {
            crate::shell::theme::edit(Some(w), cx, |s| {
                s.theme_family = family.into();
                s.accent = None;
            })
        })
        .unwrap();
        h.capture(&format!("settings-{family}"));
    }
    h.cx.update_window(h.window, |_, w, cx| {
        crate::shell::theme::edit(Some(w), cx, |s| {
            s.theme_family.clear();
            s.accent = None;
        })
    })
    .unwrap();
}

fn run(theme: ThemePreference) {
    let fixture = Fixture::decorated("shots", 240).with_sources();
    let mut h = Harness::launch(theme, &fixture.path);
    let mut saved = Vec::new();
    for page in PageId::all() {
        if !wanted(page) {
            continue;
        }
        if std::env::var_os("TARGET_SHOTS").is_some()
            && !matches!(
                page,
                PageId::History
                    | PageId::Logger
                    | PageId::Sitemap
                    | PageId::Search
                    | PageId::Organizer
            )
        {
            continue;
        }
        prepare_page(&mut h, page);
        h.show(page);
        saved.push(h.capture(&page.slug()));
        for (name, step) in crate::pages::automation_shots::extra_states(page) {
            let (state, shell, window) = (h.state.clone(), h.shell.clone(), h.window);
            step(&state, &shell, window, &mut h.cx);
            h.settle();
            saved.push(h.capture(&format!("{}-{name}", page.slug())));
        }
        match page {
            PageId::Intercept => h.state(|s, cx| {
                s.forward_all_intercepts(cx);
                if s.intercept
                    .queue
                    .as_ref()
                    .is_some_and(|q| q.requests_enabled())
                {
                    s.toggle_intercept_requests(cx);
                }
            }),
            PageId::Assistant => assistant_states(&mut h),
            PageId::Settings => settings_states(&mut h, &fixture.dir),
            PageId::Sitemap => {
                h.page::<crate::pages::sitemap::SitemapPage>(page, |p, w, cx| {
                    p.filter.update(cx, |input, cx| {
                        input.set_value("shop.example.test:443/api", w, cx)
                    });
                });
                h.capture("sitemap-filtered");
            }
            PageId::Organizer => {
                h.cx.update_window(h.window, |_, w, cx| {
                    let id = h.state.read(cx).history_row(2).unwrap().id;
                    crate::pages::organizer::add_dialog(id, w, cx);
                })
                .unwrap();
                h.capture("organizer-add");
                h.cx.update_window(h.window, |_, w, cx| {
                    use gpui_kit::component::WindowExt;
                    w.close_all_dialogs(cx);
                })
                .unwrap();
            }
            PageId::Logger => {
                h.page::<crate::pages::logger::LoggerPage>(page, |p, _, cx| {
                    p.filter(Some("replay".into()), cx);
                    p.toggle_tail(cx);
                });
                h.capture("logger-paused");
            }
            PageId::History => {
                h.state(|s, cx| {
                    use workbench_core::tools::query::{Column, Extract, Side};
                    let mut layout = s.columns.layout.clone();
                    layout.custom.push(Column {
                        name: "Accept".into(),
                        extract: Extract::Header {
                            side: Side::Request,
                            name: "accept".into(),
                        },
                    });
                    s.change_columns(layout, cx).unwrap();
                    s.set_filter_text("req.host eq shop.example.test".into(), cx);
                    s.apply_filter_text(cx);
                });
                h.capture("history-query");
                h.state(|s, cx| {
                    s.set_filter_text("resp.status eq foo".into(), cx);
                    s.apply_filter_text(cx);
                });
                h.capture("history-error");
                h.state(|s, cx| {
                    s.set_filter_text(String::new(), cx);
                    s.apply_filter_text(cx);
                });
                h.page::<crate::pages::history::HistoryPage>(page, |p, w, cx| {
                    p.focus_filter(w, cx);
                });
                h.capture("history-autocomplete");
                h.cx.update_window(h.window, |_, w, cx| {
                    crate::pages::history::columns::open(w, cx)
                })
                .unwrap();
                h.capture("history-columns");
                h.cx.update_window(h.window, |_, w, cx| {
                    use gpui_kit::component::WindowExt;
                    w.close_all_dialogs(cx);
                })
                .unwrap();
            }
            _ => {}
        }
    }
    if std::env::var("SHOTS_PAGES").is_ok_and(|l| !l.trim().is_empty()) {
        if wanted(PageId::Assistant) || wanted(PageId::Settings) {
            h.state(|s, cx| s.close_project(cx));
            h.settle_until(|s| !s.project_open() && !s.project_busy());
            if wanted(PageId::Assistant) {
                h.show(PageId::Assistant);
                h.capture("ai-assistant-no-project");
            }
            if wanted(PageId::Settings) {
                for (tab, name) in [
                    (crate::pages::settings::SettingsTab::Profiles, "profiles"),
                    (
                        crate::pages::settings::SettingsTab::Integrations,
                        "integrations",
                    ),
                ] {
                    h.page::<crate::pages::settings::SettingsPage>(PageId::Settings, |p, _, cx| {
                        p.tab = tab;
                        cx.notify();
                    });
                    h.capture(&format!("settings-{name}-no-project"));
                }
            }
        }
        for path in saved {
            eprintln!("saved {}", path.display());
        }
        return;
    }
    // Overlays: command palette and export dialog.
    h.show(PageId::History);
    h.cx.update_window(h.window, |_, window, cx| {
        crate::shell::palette::open(window, cx)
    })
    .unwrap();
    saved.push(h.capture("palette"));
    h.cx.update_window(h.window, |_, window, cx| {
        use gpui_kit::component::WindowExt;
        window.close_all_dialogs(cx);
    })
    .unwrap();
    h.settle();
    h.state(|s, cx| s.preview_export(cx));
    h.settle_until(|s| s.export.plan.is_some());
    h.cx.update_window(h.window, |_, window, cx| {
        crate::pages::history::export::open(window, cx)
    })
    .unwrap();
    saved.push(h.capture("export-dialog"));
    // Empty states: no project open.
    h.cx.update_window(h.window, |_, window, cx| {
        use gpui_kit::component::WindowExt;
        window.close_all_dialogs(cx);
    })
    .unwrap();
    h.state(|s, cx| s.close_project(cx));
    h.settle_until(|s| !s.project_open() && !s.project_busy());
    for page in [
        PageId::Assistant,
        PageId::Dashboard,
        PageId::History,
        PageId::Proxy,
        PageId::Scanner,
        PageId::Findings,
        PageId::Reports,
        PageId::Search,
        PageId::Sitemap,
        PageId::Logger,
        PageId::Organizer,
    ] {
        h.show(page);
        saved.push(h.capture(&format!("{}-no-project", page.slug())));
    }
    for path in saved {
        eprintln!("saved {}", path.display());
    }
}

#[test]
#[ignore = "renders screenshots; run with --ignored"]
fn shots_dark() {
    run(ThemePreference::Dark);
}

#[test]
#[ignore = "renders screenshots; run with --ignored"]
fn shots_light() {
    run(ThemePreference::Light);
}
