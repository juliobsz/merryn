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
        if [
            "history-",
            "http-history",
            "sitemap",
            "logger",
            "organizer",
            "search",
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
        PageId::Proxy => {
            h.state(|s, cx| {
                if s.snapshot().trust.identity().is_none() {
                    s.create_project_ca(cx);
                }
            });
            h.settle_until(|s| !s.core.trust_busy());
        }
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

fn run(theme: ThemePreference) {
    let fixture = Fixture::decorated("shots", 240).with_sources();
    let mut h = Harness::launch(theme, &fixture.path);
    let mut saved = Vec::new();
    for page in PageId::all() {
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
        match page {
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
        PageId::Dashboard,
        PageId::History,
        PageId::Proxy,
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
