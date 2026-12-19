//! Headless window tests of the shell: real key bindings, the real pages and
//! the app state against stored fixture projects and a live local origin.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::{TestAppContextExt, TestWindowExt};
use gpui_kit::{
    AnyWindowHandle, AppContext, Bounds, Entity, Focusable, Point, TestAppContext, WindowBounds,
    WindowOptions, px, size,
};
use workbench_core::{ExchangeState, MemoryCredentialStore, Project};

use crate::pages::PageId;
use crate::pages::history::HistoryPage;
use crate::pages::placeholder::PlaceholderPage;
use crate::settings::{Settings, ThemePreference};
use crate::shell::Shell;
use crate::state::backup::{BackupOperation, BackupState};
use crate::state::send_to::ExchangeAction;
use crate::state::{AppState, StartupProject};
use crate::test_support::Fixture;

pub(crate) mod replay;

const WAIT: Duration = Duration::from_secs(30);

/// Number of hand-written demo exchanges each fixture adds.
const DEMO_ROWS: usize = 5;

struct Ui {
    window: AnyWindowHandle,
    shell: Entity<Shell>,
    state: Entity<AppState>,
}

/// Opens the shell at 1440×900 with the shipped key bindings, opening or
/// creating `startup` through the startup path.
fn open(cx: &mut TestAppContext, startup: Option<StartupProject>) -> Ui {
    cx.update(|cx| {
        let settings = Settings::ephemeral();
        crate::init_app(&settings, cx);
        let state = AppState::install(
            Some(Arc::new(MemoryCredentialStore::new())),
            settings,
            startup,
            cx,
        );
        let (window, shell) = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(1440.), px(900.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| Shell::new(window, cx)),
        )
        .expect("open the shell window");
        Ui {
            window,
            shell,
            state,
        }
    })
}

async fn open_fixture(cx: &mut TestAppContext, fixture: &Fixture, rows: usize) -> Ui {
    let ui = open(cx, Some(StartupProject::Open(fixture.path.clone())));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.project_open() && s.history_len() == rows && !s.history_loading()
    })
    .await;
    ui
}

fn press(ui: &Ui, cx: &mut TestAppContext, key: &str) {
    cx.update_window(ui.window, |_, window, cx| window.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}

fn show(ui: &Ui, cx: &mut TestAppContext, page: PageId) {
    let shell = ui.shell.clone();
    cx.update_window(ui.window, |_, window, cx| {
        shell.update(cx, |shell, cx| shell.show(page, window, cx));
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn history_page(ui: &Ui, cx: &mut TestAppContext) -> Entity<HistoryPage> {
    show(ui, cx, PageId::History);
    ui.shell.read_with(cx, |shell, _| {
        shell
            .page_view(PageId::History)
            .expect("history page built")
            .clone()
            .downcast::<HistoryPage>()
            .expect("history page view")
    })
}

fn render(ui: &Ui, cx: &mut TestAppContext) {
    cx.update_window(ui.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
async fn opening_a_project_fills_history_and_selection_shows_both_messages(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new("open-select", 20);
    let ui = open_fixture(cx, &fixture, 20 + DEMO_ROWS).await;
    let page = history_page(&ui, cx);

    // Selecting row 1 in the table (the JSON login exchange) reads its
    // detail and both bodies into the side-by-side editors.
    let table = page.read_with(cx, |page, _| page.table.clone());
    table.update(cx, |table, cx| table.set_selected_row(1, cx));
    let state = ui.state.clone();
    let probe = page.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let editor = probe.read(cx).response.read(cx);
        state.read(cx).selected_row() == Some(1)
            && editor.message().is_some_and(|m| {
                matches!(
                    m.body,
                    crate::widgets::message_editor::MessageBody::Bytes { .. }
                )
            })
    })
    .await;
    render(&ui, cx);
    page.read_with(cx, |page, cx| {
        let request = page.request.read(cx).message().cloned().unwrap();
        assert_eq!(request.start_line, "POST /api/login HTTP/1.1");
        assert_eq!(request.header("content-type"), Some("application/json"));
        let response = page.response.read(cx);
        assert_eq!(response.message().unwrap().start_line, "HTTP/1.1 200 OK");
        assert_eq!(
            response.content_kind(),
            crate::widgets::pretty::ContentKind::Json
        );
        let pretty = response.pretty_text(cx);
        assert!(pretty.starts_with("{\n  \"user\": {"), "{pretty}");
        assert!(
            response
                .raw_text(cx)
                .contains("Set-Cookie: session=7f3a9c2e")
        );
    });
}

#[gpui_kit::test]
async fn typing_a_filter_narrows_rows_and_an_invalid_filter_keeps_them(cx: &mut TestAppContext) {
    let fixture = Fixture::new("filter", 60);
    let ui = open_fixture(cx, &fixture, 60 + DEMO_ROWS).await;
    let page = history_page(&ui, cx);
    press(&ui, cx, crate::secondary!("l"));
    render(&ui, cx);
    let focused = cx
        .update_window(ui.window, |_, window, cx| {
            page.read(cx)
                .filter
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        })
        .unwrap();
    assert!(focused, "secondary-l focuses the filter");
    cx.update_window(ui.window, |_, window, cx| window.input("method = POST", cx))
        .unwrap();
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.history_filter != Default::default() && !s.history_loading() && s.history_len() > 0
    })
    .await;
    let filtered = ui.state.read_with(cx, |s, _| {
        assert_eq!(s.filter_query, "method = POST");
        let len = s.history_len();
        assert!(len < 60 + DEMO_ROWS, "filter must drop rows ({len})");
        for row in 0..len {
            assert_eq!(s.history_row(row).unwrap().method, "POST");
        }
        len
    });

    // A parse error keeps the previous rows and explains itself.
    cx.update_window(ui.window, |_, window, cx| window.input(" and", cx))
        .unwrap();
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    ui.state.read_with(cx, |s, _| {
        assert!(
            s.filter_error
                .as_deref()
                .is_some_and(|e| e.contains("column"))
        );
        assert_eq!(s.history_len(), filtered);
    });
}

#[gpui_kit::test]
async fn command_palette_navigates_to_a_page(cx: &mut TestAppContext) {
    let ui = open(cx, None);
    cx.run_until_parked();
    assert_eq!(ui.shell.read_with(cx, |s, _| s.active()), PageId::Dashboard);
    press(&ui, cx, crate::secondary!("k"));
    render(&ui, cx);
    assert!(
        cx.update_window(ui.window, |_, window, cx| window.has_active_dialog(cx))
            .unwrap()
    );
    cx.update_window(ui.window, |_, window, cx| window.input("Go to Scope", cx))
        .unwrap();
    render(&ui, cx);
    press(&ui, cx, "enter");
    render(&ui, cx);
    assert_eq!(ui.shell.read_with(cx, |s, _| s.active()), PageId::Scope);
    assert!(
        !cx.update_window(ui.window, |_, window, cx| window.has_active_dialog(cx))
            .unwrap()
    );
}

#[gpui_kit::test]
async fn every_registered_page_builds_and_keeps_its_state(cx: &mut TestAppContext) {
    let ui = open(cx, None);
    for page in PageId::all() {
        show(&ui, cx, page);
        assert_eq!(ui.shell.read_with(cx, |s, _| s.active()), page);
    }
    let built = ui
        .shell
        .read_with(cx, |s, _| PageId::all().filter(|p| s.is_built(*p)).count());
    assert_eq!(built, PageId::all().count());
    // Switching back returns the same view.
    let before = ui
        .shell
        .read_with(cx, |s, _| s.page_view(PageId::Scope).unwrap().entity_id());
    show(&ui, cx, PageId::Dashboard);
    show(&ui, cx, PageId::Scope);
    let after = ui
        .shell
        .read_with(cx, |s, _| s.page_view(PageId::Scope).unwrap().entity_id());
    assert_eq!(before, after);
}

#[gpui_kit::test]
async fn theme_toggle_switches_modes_and_remembers_the_choice(cx: &mut TestAppContext) {
    let ui = open(cx, None);
    cx.run_until_parked();
    assert!(cx.update(|cx| cx.theme().is_dark()));
    cx.update_window(ui.window, |_, window, cx| {
        window.dispatch_action(Box::new(crate::shell::ToggleTheme), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!cx.update(|cx| cx.theme().is_dark()));
    assert_eq!(
        ui.state.read_with(cx, |s, _| s.settings.data.theme),
        ThemePreference::Light
    );
    let run = crate::shell::palette::groups()
        .iter()
        .flat_map(|g| g.entries.iter())
        .find(|e| e.label.contains("theme"))
        .map(|e| e.run.clone())
        .expect("a palette entry toggles the theme");
    cx.update_window(ui.window, |_, window, cx| run(window, cx))
        .unwrap();
    cx.run_until_parked();
    assert!(cx.update(|cx| cx.theme().is_dark()));
}

#[gpui_kit::test]
async fn capture_through_a_local_origin_adds_a_live_row(cx: &mut TestAppContext) {
    let fixture = Fixture::empty("capture");
    let ui = open(cx, Some(StartupProject::Create(fixture.path.clone())));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| state.read(cx).project_open())
        .await;
    show(&ui, cx, PageId::Proxy);
    ui.state.update(cx, |s, cx| {
        s.listener_addr_input = "127.0.0.1:0".into();
        s.toggle_capture(cx);
    });
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state.read(cx).core.listener_state().is_listening()
    })
    .await;
    let bind_addr = ui.state.read_with(cx, |s, _| {
        s.core.listener_state().bind_addr().expect("bound address")
    });
    let exchange =
        std::thread::spawn(move || crate::smoke::capture::run_test_binary_exchange(bind_addr));
    let origin = exchange
        .join()
        .expect("exchange thread")
        .expect("exchange through the proxy");
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state
            .read(cx)
            .history_row(0)
            .is_some_and(|r| r.status_code == Some(201) && r.state == ExchangeState::Complete)
    })
    .await;
    ui.state.read_with(cx, |s, _| {
        let row = s.history_row(0).unwrap();
        assert_eq!(row.method, "POST");
        assert_eq!(row.authority, origin.to_string());
        assert_eq!(s.snapshot().exchange_count, 1);
    });
    ui.state.update(cx, |s, cx| s.stop_capture(cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state.read(cx).core.listener_state().is_stopped()
    })
    .await;
    crate::smoke::capture::check_test_rebind(bind_addr).expect("port released");
}

#[gpui_kit::test]
async fn marked_rows_preview_and_export_exactly_the_previewed_bytes(cx: &mut TestAppContext) {
    let fixture = Fixture::new("export", 10);
    let ui = open_fixture(cx, &fixture, 10 + DEMO_ROWS).await;
    let _page = history_page(&ui, cx);
    // Space marks the selected row; the context menu action marks another.
    ui.state.update(cx, |s, cx| s.select_row(0, cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state.read(cx).loaded_detail().is_some()
    })
    .await;
    ui.state.update(cx, |s, cx| {
        s.toggle_selected_export_mark(cx);
        let second = s.history_row(3).unwrap().id;
        s.toggle_export_mark(second, cx);
    });
    press(&ui, cx, crate::secondary!("shift-e"));
    render(&ui, cx);
    assert!(
        cx.update_window(ui.window, |_, window, cx| window.has_active_dialog(cx))
            .unwrap()
    );
    ui.state.update(cx, |s, cx| s.preview_export(cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state.read(cx).export.plan.is_some()
    })
    .await;
    let (text, ids) = ui.state.read_with(cx, |s, _| {
        assert!(s.export_plan_current());
        assert_eq!(s.export_blocked_reason(), None);
        let (text, more) = s.export.preview_text().unwrap();
        assert!(!more);
        (text.to_string(), s.export.marks.clone())
    });
    assert_eq!(ids.len(), 2);
    assert!(text.contains("\"exchanges\""), "{text}");
    let target = fixture.dir.join("export.json");
    ui.state
        .update(cx, |s, cx| s.export_traffic_to(&target, cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state.read(cx).export.receipt.is_some()
    })
    .await;
    assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
    // Changing the marks invalidates the preview.
    ui.state.update(cx, |s, cx| s.clear_export_marks(cx));
    ui.state
        .read_with(cx, |s, _| assert!(!s.export_plan_current()));
}

#[gpui_kit::test]
async fn backup_writes_a_standalone_copy(cx: &mut TestAppContext) {
    let fixture = Fixture::new("backup", 12);
    let ui = open_fixture(cx, &fixture, 12 + DEMO_ROWS).await;
    let backup: PathBuf = fixture.dir.join("backup.wbproj");
    ui.state.update(cx, |s, cx| {
        s.start_backup_operation(BackupOperation::Backup, backup.clone(), cx);
        assert!(s.backup.busy());
    });
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| !state.read(cx).backup.busy())
        .await;
    ui.state.read_with(cx, |s, _| {
        assert!(
            matches!(s.backup, BackupState::Complete(_)),
            "{:?}",
            s.backup
        )
    });
    let copy = Project::open(&backup).expect("backup opens as a project");
    assert_eq!(copy.exchange_count().unwrap(), 12 + DEMO_ROWS);
    copy.close().unwrap();
    // A second backup to the same path is refused and reported.
    ui.state.update(cx, |s, cx| {
        s.start_backup_operation(BackupOperation::Backup, backup.clone(), cx)
    });
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| !state.read(cx).backup.busy())
        .await;
    ui.state.read_with(cx, |s, _| {
        assert!(matches!(s.backup, BackupState::Failed(_)))
    });
}

#[gpui_kit::test]
async fn send_to_a_placeholder_page_delivers_the_exchange(cx: &mut TestAppContext) {
    let fixture = Fixture::new("send-to", 4);
    let ui = open_fixture(cx, &fixture, 4 + DEMO_ROWS).await;
    let id = ui.state.read_with(cx, |s, _| s.history_row(1).unwrap().id);
    ui.state.update(cx, |s, cx| {
        s.run_exchange_action(id, ExchangeAction::SendTo(PageId::Automate), cx)
    });
    let shell = ui.shell.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        shell.read(cx).active() == PageId::Automate
    })
    .await;
    render(&ui, cx);
    let page = ui.shell.read_with(cx, |s, _| {
        s.page_view(PageId::Automate)
            .unwrap()
            .clone()
            .downcast::<PlaceholderPage>()
            .unwrap()
    });
    ui.state.read_with(cx, |s, _| {
        let items = s.inbox.items(PageId::Automate);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].url, "https://shop.example.test/api/login");
        assert!(items[0].request.starts_with("POST /api/login HTTP/1.1\r\n"));
    });
    page.read_with(cx, |page, cx| {
        let editor = page.editor.read(cx);
        assert_eq!(
            editor.message().unwrap().start_line,
            "POST /api/login HTTP/1.1"
        );
        // Automate's editor is editable and opens on the raw message.
        assert_eq!(editor.tab(), crate::widgets::message_editor::EditorTab::Raw);
    });
}

#[gpui_kit::test]
async fn notes_and_colors_save_and_show_in_the_table(cx: &mut TestAppContext) {
    let fixture = Fixture::new("annotate", 3);
    let ui = open_fixture(cx, &fixture, 3 + DEMO_ROWS).await;
    let _page = history_page(&ui, cx);
    ui.state.update(cx, |s, cx| s.select_row(2, cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.annotation_key()
            .is_some_and(|k| s.annotate.stored(&k).is_some())
    })
    .await;
    ui.state.update(cx, |s, cx| {
        s.set_annotation_note("needs a closer look".into(), cx);
        s.set_annotation_color(Some(workbench_core::AnnotationColor::Blue), cx);
        let key = s.annotation_key().unwrap();
        assert!(s.annotate.unsaved(&key));
        s.save_annotation(cx);
    });
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.annotation_key().is_some_and(|k| !s.annotate.unsaved(&k))
    })
    .await;
    ui.state.update(cx, |s, cx| s.show_history_rows(0..8, cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        let id = s.history_row(2).unwrap().id;
        s.extras.get(id).is_some_and(|e| e.note.is_some())
    })
    .await;
    ui.state.read_with(cx, |s, _| {
        let id = s.history_row(2).unwrap().id;
        let extra = s.extras.get(id).unwrap();
        assert_eq!(extra.note.as_deref(), Some("needs a closer look"));
        assert_eq!(extra.color, Some(workbench_core::AnnotationColor::Blue));
    });
}

#[gpui_kit::test]
async fn scope_rules_are_added_from_the_scope_page(cx: &mut TestAppContext) {
    let fixture = Fixture::new("scope", 3);
    let ui = open_fixture(cx, &fixture, 3 + DEMO_ROWS).await;
    show(&ui, cx, PageId::Scope);
    let added = ui.state.update(cx, |s, cx| {
        s.add_scope_rule(workbench_core::ScopeKind::In, "shop.example.test", cx)
    });
    assert!(added);
    let refused = ui.state.update(cx, |s, cx| {
        s.add_scope_rule(workbench_core::ScopeKind::In, "https://bad", cx)
    });
    assert!(!refused);
    ui.state.read_with(cx, |s, _| {
        assert_eq!(s.scope_rule_list().len(), 1);
        assert!(s.scope.error.is_some());
        let row = s.history_row(0).unwrap();
        assert_eq!(s.scope_label(row), Some(workbench_core::ScopeLabel::In));
    });
}
