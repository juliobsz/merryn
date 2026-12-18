//! Projects: create, open and close projects, recent projects, and backup
//! and restore.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::description_list::DescriptionList;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::ProjectState;

use super::PageId;
use crate::state::AppState;
use crate::state::backup::BackupState;
use crate::widgets::{MessageKind, inline_message, page_header, section};

pub fn build(_: PageId, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(ProjectsPage::new).into()
}

pub struct ProjectsPage {
    state: Entity<AppState>,
    _observe: Subscription,
}

impl ProjectsPage {
    fn new(cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        Self {
            _observe: cx.observe(&state, |_, _, cx| cx.notify()),
            state,
        }
    }
}

impl Render for ProjectsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = PageId::Projects.meta();
        let state = self.state.read(cx);
        let snapshot = state.snapshot().clone();
        let can_pick = state.can_pick_project_file();
        let can_back_up = state.can_back_up();
        let busy = state.project_busy();
        let backup = state.backup.clone();
        let recovery = state.core.last_recovery_report();
        let pre_upgrade = state
            .core
            .pre_upgrade_backup()
            .map(|p| p.display().to_string());
        let recent = state.settings.data.recent_projects.clone();
        let open_path = match &snapshot.project {
            ProjectState::Open(info) => Some(info.path.clone()),
            _ => None,
        };
        let theme = cx.theme();
        let (muted_fg, fg) = (theme.muted_foreground, theme.foreground);
        let mono = theme.mono_font_family.clone();

        let current = match &snapshot.project {
            ProjectState::Open(info) => {
                let mut list = DescriptionList::new()
                    .columns(1)
                    .label_width(px(140.))
                    .item("Name", info.display_name(), 1)
                    .item(
                        "File",
                        div()
                            .font_family(mono.clone())
                            .text_xs()
                            .text_color(fg)
                            .child(info.path.display().to_string())
                            .into_any_element(),
                        1,
                    )
                    .item("Project ID", info.id.to_string(), 1)
                    .item("Format", format!("v{}", info.format_version), 1)
                    .item("Exchanges", snapshot.exchange_count.to_string(), 1);
                if let Some(report) = recovery.filter(|r| r.recovered_any()) {
                    list = list.item(
                        "Recovered",
                        format!(
                            "{} interrupted exchange(s) marked on open",
                            report.exchanges_interrupted
                        ),
                        1,
                    );
                }
                if let Some(path) = pre_upgrade {
                    list = list.item("Pre-upgrade backup", path, 1);
                }
                div().text_sm().child(list).into_any_element()
            }
            ProjectState::Busy(activity) => div()
                .text_sm()
                .text_color(muted_fg)
                .child(activity.clone())
                .into_any_element(),
            ProjectState::Closed => div()
                .text_sm()
                .text_color(muted_fg)
                .child("No project is open. Create one, open an existing file, or pick a recent project.")
                .into_any_element(),
        };

        let actions = h_flex()
            .gap_2()
            .child(
                Button::new("project-new")
                    .primary()
                    .small()
                    .icon(Icon::new(gpui_kit::assets::IconName::Plus))
                    .label("New project…")
                    .disabled(!can_pick)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |s, cx| s.prompt_new_project(cx));
                    })),
            )
            .child(
                Button::new("project-open")
                    .outline()
                    .small()
                    .icon(Icon::new(gpui_kit::assets::IconName::FolderOpen))
                    .label("Open…")
                    .disabled(!can_pick)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |s, cx| s.prompt_open_project(cx));
                    })),
            )
            .child(
                Button::new("project-close")
                    .ghost()
                    .small()
                    .icon(Icon::new(gpui_kit::assets::IconName::X))
                    .label("Close project")
                    .disabled(open_path.is_none() || busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |s, cx| s.close_project(cx));
                    })),
            );

        let backup_message = match &backup {
            BackupState::Idle => None,
            BackupState::Running(label) => Some((MessageKind::Info, format!("{label} running…"))),
            BackupState::Complete(m) => Some((MessageKind::Success, m.clone())),
            BackupState::Failed(m) => Some((MessageKind::Error, m.clone())),
        };
        let backup_card = section(
            "Backup and restore",
            Some("A backup is a standalone copy of the project's committed data, including evidence still in the WAL. Capture can keep running. CA private keys stay in the OS credential store.".into()),
            cx,
        )
        .child(
            h_flex()
                .gap_2()
                .child(
                    Button::new("project-backup")
                        .outline()
                        .small()
                        .icon(Icon::new(gpui_kit::assets::IconName::Archive))
                        .label("Back up…")
                        .loading(backup.busy())
                        .disabled(!can_back_up)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.prompt_backup(cx));
                        })),
                )
                .child(
                    Button::new("project-restore")
                        .outline()
                        .small()
                        .icon(Icon::new(gpui_kit::assets::IconName::ArchiveRestore))
                        .label("Restore…")
                        .disabled(!can_pick)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.prompt_restore(cx));
                        })),
                ),
        )
        .when_some(backup_message, |this, (kind, message)| {
            this.child(inline_message(kind, message, cx))
        });

        let recent_card = section("Recent projects", None, cx).child(if recent.is_empty() {
            div()
                .text_sm()
                .text_color(muted_fg)
                .child("Projects you open appear here.")
                .into_any_element()
        } else {
            v_flex()
                .gap_1()
                .children(recent.into_iter().enumerate().map(|(ix, path)| {
                    let is_open = open_path.as_ref().is_some_and(|p| {
                        std::fs::canonicalize(p).ok().as_ref() == Some(&path) || p == &path
                    });
                    let (open_path, forget_path) = (path.clone(), path.clone());
                    h_flex()
                        .gap_3()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .child(Icon::new(gpui_kit::assets::IconName::FolderKanban).small())
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div().text_sm().text_color(fg).truncate().child(
                                        path.file_name()
                                            .map(|n| n.to_string_lossy().into_owned())
                                            .unwrap_or_default(),
                                    ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted_fg)
                                        .truncate()
                                        .child(path.display().to_string()),
                                ),
                        )
                        .when(is_open, |this| {
                            this.child(div().text_xs().text_color(muted_fg).child("Open"))
                        })
                        .when(!is_open, |this| {
                            this.child(
                                Button::new(("recent-open", ix))
                                    .xsmall()
                                    .outline()
                                    .label("Open")
                                    .disabled(!can_pick)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let path = open_path.clone();
                                        this.state.update(cx, |s, cx| s.open_project(&path, cx));
                                    })),
                            )
                            .child(
                                Button::new(("recent-forget", ix))
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::new(gpui_kit::assets::IconName::Trash))
                                    .tooltip("Remove from the list")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let path = forget_path.clone();
                                        this.state.update(cx, |s, cx| s.forget_recent(&path, cx));
                                    })),
                            )
                        })
                }))
                .into_any_element()
        });

        v_flex()
            .size_full()
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .child(
                div().id("projects-scroll").flex_1().overflow_y_scroll().child(
                    v_flex()
                        .max_w(px(980.))
                        .p_5()
                        .gap_4()
                        .child(
                            section("Current project", None, cx)
                                .child(current)
                                .child(actions),
                        )
                        .child(backup_card)
                        .child(recent_card)
                        .child(inline_message(
                            MessageKind::Info,
                            "Project files are plaintext SQLite databases and can hold credentials and cookies from captured traffic. Keep the .wbproj file and its -wal/-shm companions together.",
                            cx,
                        )),
                ),
            )
    }
}
