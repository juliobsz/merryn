//! Overview: the open project, the proxy, recent traffic and a quick start.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{ActiveTheme, Disableable, Icon, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::{ListenerState, ProjectState, TrustStatus};

use super::PageId;
use crate::state::AppState;
use crate::widgets::{method_tag, page_header, section, status_tag};

pub fn build(_: PageId, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(DashboardPage::new).into()
}

pub struct DashboardPage {
    state: Entity<AppState>,
    _observe: Subscription,
}

impl DashboardPage {
    fn new(cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        Self {
            _observe: cx.observe(&state, |_, _, cx| cx.notify()),
            state,
        }
    }

    fn stat(label: &'static str, value: String, icon: gpui_kit::assets::IconName, cx: &App) -> Div {
        let theme = cx.theme();
        v_flex()
            .flex_1()
            .min_w_0()
            .gap_1()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(icon).xsmall())
                    .child(label),
            )
            .child(
                div()
                    .text_xl()
                    .font_semibold()
                    .text_color(theme.foreground)
                    .truncate()
                    .child(value),
            )
    }

    fn step(n: usize, title: &'static str, body: &'static str, done: bool, cx: &App) -> Div {
        let theme = cx.theme();
        h_flex()
            .items_start()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .size_6()
                    .rounded_full()
                    .text_xs()
                    .font_semibold()
                    .when(done, |d| d.bg(theme.success).text_color(theme.background))
                    .when(!done, |d| {
                        d.bg(theme.muted).text_color(theme.muted_foreground)
                    })
                    .child(if done {
                        "✓".to_string()
                    } else {
                        n.to_string()
                    }),
            )
            .child(
                v_flex()
                    .gap_0p5()
                    .min_w_0()
                    .child(
                        div()
                            .text_sm()
                            .font_medium()
                            .text_color(theme.foreground)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(body),
                    ),
            )
    }
}

impl Render for DashboardPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = PageId::Dashboard.meta();
        let state = self.state.read(cx);
        let snapshot = state.snapshot().clone();
        let open = state.project_open();
        let rules = state.scope_rule_list().len();
        let marks = state.export.marks.len();
        let recent: Vec<_> = (0..state.history_len().min(6))
            .filter_map(|row| state.history_row(row).cloned())
            .collect();
        let recent_projects = state.settings.data.recent_projects.clone();
        let theme = cx.theme();
        let (muted_fg, fg, border) = (theme.muted_foreground, theme.foreground, theme.border);
        let mono = theme.mono_font_family.clone();

        let (project_title, project_detail) = match &snapshot.project {
            ProjectState::Open(info) => (
                info.display_name(),
                format!(
                    "{} · ID {} · format v{}",
                    info.path.display(),
                    info.id.short(),
                    info.format_version
                ),
            ),
            ProjectState::Busy(activity) => (activity.clone(), String::new()),
            ProjectState::Closed => (
                "No project open".to_string(),
                "Projects store captured traffic, notes and settings in one local file."
                    .to_string(),
            ),
        };
        let listeners = state.engine_listeners();
        let listening = !listeners.is_empty() || snapshot.listener.is_listening();
        let proxy_value = if !listeners.is_empty() {
            listeners
                .iter()
                .map(|listener| listener.bind_addr.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            match &snapshot.listener {
                ListenerState::Listening { bind_addr, .. } => bind_addr.to_string(),
                ListenerState::Stopped => "Stopped".to_string(),
                other => other.label(),
            }
        };
        let ca_ready = matches!(snapshot.trust, TrustStatus::Ready { .. });

        let project_card = section("Project", None, cx)
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size_10()
                            .flex_shrink_0()
                            .rounded_lg()
                            .bg(theme.accent)
                            .text_color(theme.accent_foreground)
                            .child(Icon::new(gpui_kit::assets::IconName::FolderKanban)),
                    )
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .text_base()
                                    .font_semibold()
                                    .text_color(fg)
                                    .truncate()
                                    .child(project_title),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .truncate()
                                    .child(project_detail),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("dash-new")
                            .small()
                            .when(!open, |b| b.primary())
                            .when(open, |b| b.outline())
                            .icon(Icon::new(gpui_kit::assets::IconName::Plus))
                            .label("New project…")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.prompt_new_project(cx));
                            })),
                    )
                    .child(
                        Button::new("dash-open")
                            .small()
                            .outline()
                            .icon(Icon::new(gpui_kit::assets::IconName::FolderOpen))
                            .label("Open…")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.prompt_open_project(cx));
                            })),
                    )
                    .when(open, |this| {
                        this.child(
                            Button::new("dash-projects")
                                .small()
                                .ghost()
                                .label("Manage projects")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state
                                        .update(cx, |s, cx| s.navigate(PageId::Projects, cx));
                                })),
                        )
                    }),
            )
            .when(!open && !recent_projects.is_empty(), |this| {
                this.child(
                    v_flex()
                        .gap_1()
                        .child(div().text_xs().text_color(muted_fg).child("Recent"))
                        .children(recent_projects.into_iter().take(4).enumerate().map(
                            |(ix, path)| {
                                let open_path = path.clone();
                                h_flex()
                                    .id(("recent", ix))
                                    .gap_2()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .hover(|d| d.bg(cx.theme().accent))
                                    .text_sm()
                                    .child(Icon::new(gpui_kit::assets::IconName::Clock).xsmall())
                                    .child(div().truncate().child(path.display().to_string()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let path = open_path.clone();
                                        this.state.update(cx, |s, cx| s.open_project(&path, cx));
                                    }))
                            },
                        )),
                )
            });

        let stats = h_flex()
            .gap_3()
            .child(Self::stat(
                "Exchanges",
                if open {
                    snapshot.exchange_count.to_string()
                } else {
                    "—".into()
                },
                gpui_kit::assets::IconName::Rows3,
                cx,
            ))
            .child(Self::stat(
                "Proxy",
                proxy_value,
                gpui_kit::assets::IconName::Radio,
                cx,
            ))
            .child(Self::stat(
                "Scope rules",
                if open {
                    rules.to_string()
                } else {
                    "—".into()
                },
                gpui_kit::assets::IconName::Crosshair,
                cx,
            ))
            .child(Self::stat(
                "Marked for export",
                marks.to_string(),
                gpui_kit::assets::IconName::FileDown,
                cx,
            ));

        let quick_start = section(
            "Quick start",
            Some("Capture a browser's traffic in four steps.".into()),
            cx,
        )
        .child(Self::step(
            1,
            "Create or open a project",
            "Everything you capture is stored in the project file.",
            open,
            cx,
        ))
        .child(Self::step(
            2,
            "Create the project CA and trust it in a test browser",
            "Proxy page → CA certificate → Create CA, then Export certificate. In a disposable Firefox profile: Settings → Privacy & Security → Certificates → View Certificates → Authorities → Import, and trust it for websites.",
            ca_ready,
            cx,
        ))
        .child(Self::step(
            3,
            "Start the proxy",
            "Proxy page → Start proxy (127.0.0.1:8080 by default), then set the browser's HTTP and HTTPS proxy to that address.",
            listening,
            cx,
        ))
        .child(Self::step(
            4,
            "Browse and inspect",
            "Requests appear live in HTTP History. Right-click a row to send it to another tool or copy it as cURL.",
            open && snapshot.exchange_count > 0,
            cx,
        ))
        .child(
            h_flex()
                .gap_2()
                .child(
                    Button::new("dash-proxy")
                        .small()
                        .outline()
                        .label("Open Proxy settings")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.navigate(PageId::Proxy, cx));
                        })),
                )
                .child(
                    Button::new("dash-capture")
                        .small()
                        .when(listening, |b| b.danger())
                        .when(!listening, |b| b.primary())
                        .label(if listening { "Stop proxy" } else { "Start proxy" })
                        .disabled(!open)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.toggle_capture(cx));
                        })),
                ),
        );

        let recent_card = section("Latest traffic", None, cx).child(if recent.is_empty() {
            div()
                .py_6()
                .text_sm()
                .text_center()
                .text_color(muted_fg)
                .child(if open {
                    "No traffic captured yet."
                } else {
                    "Open a project to see its traffic."
                })
                .into_any_element()
        } else {
            v_flex()
                .children(recent.into_iter().enumerate().map(|(ix, row)| {
                    h_flex()
                        .id(("latest", ix))
                        .gap_3()
                        .py_1p5()
                        .border_b_1()
                        .border_color(border)
                        .cursor_pointer()
                        .child(h_flex().w(px(64.)).child(method_tag(&row.method)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(mono.clone())
                                .text_xs()
                                .text_color(fg)
                                .child(format!("{}{}", row.authority, row.path)),
                        )
                        .child(status_tag(row.status_code))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.update(cx, |s, cx| {
                                s.select_row(ix, cx);
                                s.navigate(PageId::History, cx);
                            });
                        }))
                }))
                .child(
                    div().pt_2().child(
                        Button::new("dash-history")
                            .small()
                            .ghost()
                            .label("Open HTTP History")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state
                                    .update(cx, |s, cx| s.navigate(PageId::History, cx));
                            })),
                    ),
                )
                .into_any_element()
        });

        v_flex()
            .size_full()
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .child(
                div()
                    .id("dashboard-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(
                        v_flex().p_5().gap_4().max_w(px(1160.)).child(stats).child(
                            h_flex()
                                .items_start()
                                .gap_4()
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_4()
                                        .child(project_card)
                                        .child(recent_card),
                                )
                                .child(div().flex_1().min_w_0().child(quick_start)),
                        ),
                    ),
            )
    }
}
