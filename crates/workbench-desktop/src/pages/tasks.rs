//! Tasks: progress of scans, attacks and crawls, with pause and cancel.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme, ColorName, Disableable, Icon, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::tasks::{TaskInfo, TaskState};

use super::PageId;
use crate::state::AppState;
use crate::widgets::{MessageKind, empty_state, inline_message, page_header};

pub fn build(_: PageId, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(TasksPage::new).into()
}

pub struct TasksPage {
    state: Entity<AppState>,
    _observe: Subscription,
    elapsed_timer: Option<Task<()>>,
}

impl TasksPage {
    fn new(cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        Self {
            _observe: cx.observe(&state, |_, _, cx| cx.notify()),
            state,
            elapsed_timer: None,
        }
    }

    fn render_task(&self, task: &TaskInfo, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let muted_fg = theme.muted_foreground;
        let id = task.id;
        let (label, color) = match &task.state {
            TaskState::Running => ("Running", ColorName::Sky),
            TaskState::Paused => ("Paused", ColorName::Amber),
            TaskState::Completed => ("Completed", ColorName::Emerald),
            TaskState::Cancelled => ("Cancelled", ColorName::Gray),
            TaskState::Failed(_) => ("Failed", ColorName::Rose),
        };
        let paused = task.state == TaskState::Paused;
        let count = match task.total {
            Some(total) => format!("{} of {total}", task.done),
            None => format!("{} done", task.done),
        };
        v_flex()
            .gap_2()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_3()
                    .child(Tag::color(color).small().child(label))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().truncate().child(task.title.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .truncate()
                                    .child(format!(
                                        "{} · {count} · {}",
                                        task.kind.label(),
                                        elapsed(task.elapsed.as_secs())
                                    )),
                            ),
                    )
                    .when(!task.state.is_finished(), |row| {
                        row.child(
                            Button::new(("task-pause", id.0))
                                .outline()
                                .small()
                                .icon(Icon::new(if paused {
                                    IconName::Play
                                } else {
                                    IconName::Pause
                                }))
                                .label(if paused { "Resume" } else { "Pause" })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.state.update(cx, |s, cx| {
                                        if paused {
                                            s.resume_task(id, cx)
                                        } else {
                                            s.pause_task(id, cx)
                                        }
                                    });
                                })),
                        )
                        .child(
                            Button::new(("task-cancel", id.0))
                                .ghost()
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.cancel_task(id, cx));
                                })),
                        )
                    }),
            )
            .when_some(
                task.percent().filter(|_| !task.state.is_finished()),
                |card, percent| {
                    card.child(
                        Progress::new(("task-progress", id.0))
                            .small()
                            .value(percent),
                    )
                },
            )
            .when(!task.detail.is_empty(), |card| {
                card.child(
                    div()
                        .text_xs()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_color(muted_fg)
                        .truncate()
                        .child(task.detail.clone()),
                )
            })
            .when_some(
                match &task.state {
                    TaskState::Failed(error) => Some(error.clone()),
                    _ => None,
                },
                |card, error| card.child(inline_message(MessageKind::Error, error, cx)),
            )
    }
}

/// `1:05` or `2:03:09`.
fn elapsed(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

impl Render for TasksPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = PageId::Tasks.meta();
        let tasks = self.state.read(cx).task_list();
        // Only a visible list needs a clock. Re-arm on render so a hidden
        // page stops ticking without notifying the rest of the application.
        if tasks.iter().all(|task| task.state.is_finished()) {
            self.elapsed_timer = None;
        } else if self.elapsed_timer.is_none() {
            self.elapsed_timer = Some(cx.spawn(async move |page, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(1))
                    .await;
                let _ = page.update(cx, |page, cx| {
                    page.elapsed_timer = None;
                    cx.notify();
                });
            }));
        }
        let any_finished = tasks.iter().any(|t| t.state.is_finished());
        let header = page_header(meta.icon, meta.title, meta.summary, cx).child(
            Button::new("tasks-clear")
                .outline()
                .small()
                .label("Clear finished")
                .disabled(!any_finished)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.state.update(cx, |s, cx| s.clear_finished_tasks(cx));
                })),
        );
        let body = if tasks.is_empty() {
            empty_state(
                meta.icon,
                "No tasks",
                "Scans, attacks and crawls you start appear here while the project is open.",
                cx,
            )
            .into_any_element()
        } else {
            v_flex()
                .id("task-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p_5()
                .gap_3()
                .children(tasks.iter().map(|task| self.render_task(task, cx)))
                .into_any_element()
        };
        v_flex().size_full().child(header).child(body)
    }
}
