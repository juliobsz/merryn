//! Grouped page navigation.

use gpui_kit::component::sidebar::{
    Sidebar, SidebarFooter, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem,
};
use gpui_kit::component::{ActiveTheme, Icon, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::Shell;
use crate::pages::{PAGES, PageGroup, PageId};

pub(super) fn render(shell: &Shell, _: &mut Window, cx: &mut Context<Shell>) -> impl IntoElement {
    let state = shell.state.read(cx);
    let collapsed = state.settings.data.sidebar_collapsed;
    let history_count = if state.project_open() {
        state.snapshot().exchange_count
    } else {
        0
    };
    let listener_count = state.running_listener_count();
    let task_count = state.active_task_count();
    let theme = cx.theme();
    let (primary, primary_fg, muted_fg, fg) = (
        theme.primary,
        theme.primary_foreground,
        theme.muted_foreground,
        theme.sidebar_foreground,
    );
    let inbox_counts: Vec<(PageId, usize)> = PageId::all()
        .map(|id| (id, state.inbox.items(id).len()))
        .filter(|(_, n)| *n > 0)
        .collect();

    let groups = PageGroup::ALL.iter().map(|group| {
        let items = PAGES
            .iter()
            .filter(|meta| meta.group == *group)
            .map(|meta| {
                let id = meta.id;
                let badge = match id {
                    PageId::History if history_count > 0 => Some(history_count.to_string()),
                    PageId::Tasks if task_count > 0 => Some(task_count.to_string()),
                    PageId::Proxy if listener_count > 1 => {
                        Some(format!("{listener_count} listeners"))
                    }
                    _ => inbox_counts
                        .iter()
                        .find(|(page, _)| *page == id)
                        .map(|(_, n)| n.to_string()),
                };
                let live = id == PageId::Proxy && listener_count == 1;
                SidebarMenuItem::new(meta.title)
                    .icon(Icon::new(meta.icon))
                    .active(shell.active == id)
                    .when_some(badge, |item, badge| {
                        item.suffix(move |_, cx| {
                            div()
                                .px_1p5()
                                .rounded_md()
                                .text_xs()
                                .bg(cx.theme().sidebar_accent)
                                .text_color(cx.theme().muted_foreground)
                                .child(badge.clone())
                        })
                    })
                    .when(live, |item| {
                        item.suffix(|_, cx| {
                            div().size(px(7.)).rounded_full().bg(cx.theme().success)
                        })
                    })
                    .on_click(cx.listener(move |this, _, window, cx| this.show(id, window, cx)))
            });
        SidebarGroup::new(group.label()).child(SidebarMenu::new().children(items))
    });

    Sidebar::new("sidebar")
        .collapsed(collapsed)
        .w(px(224.))
        .header(
            SidebarHeader::new().child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size_7()
                            .flex_shrink_0()
                            .rounded_lg()
                            .bg(primary)
                            .text_color(primary_fg)
                            .child(Icon::new(gpui_kit::assets::IconName::Radar).small()),
                    )
                    .when(!collapsed, |this| {
                        this.child(
                            v_flex()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_semibold()
                                        .text_color(fg)
                                        .truncate()
                                        .child("Merryn"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted_fg)
                                        .truncate()
                                        .child("HTTP inspection"),
                                ),
                        )
                    }),
            ),
        )
        .children(groups)
        .footer(
            SidebarFooter::new().child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(muted_fg)
                    .child(Icon::new(gpui_kit::assets::IconName::Keyboard).small())
                    .when(!collapsed, |this| {
                        this.child(format!(
                            "{}  Command palette",
                            super::keymap::palette_shortcut(state, cx)
                        ))
                    }),
            ),
        )
}
