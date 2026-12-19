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
                ThemePreference::Light => "light",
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
        PageId::Replay => {
            let id =
                h.cx.update(|cx| h.state.read(cx).history_row(1).map(|r| r.id));
            if let Some(id) = id {
                h.state(|s, cx| {
                    s.run_exchange_action(id, ExchangeAction::SendTo(PageId::Replay), cx)
                });
                h.settle();
            }
        }
        _ => {}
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

fn run(theme: ThemePreference) {
    let fixture = Fixture::decorated("shots", 240);
    let mut h = Harness::launch(theme, &fixture.path);
    let mut saved = Vec::new();
    for page in PageId::all() {
        if !wanted(page) {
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
    }
    if std::env::var("SHOTS_PAGES").is_ok_and(|l| !l.trim().is_empty()) {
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
    for page in [PageId::Dashboard, PageId::History, PageId::Proxy] {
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
