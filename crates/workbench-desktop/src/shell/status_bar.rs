//! Bottom status bar: last status message and live counters.

use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::{ActiveTheme, Icon, Sizable, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::TrustStatus;

use super::Shell;

pub(super) fn render(shell: &Shell, cx: &mut Context<Shell>) -> impl IntoElement {
    let state = shell.state.read(cx);
    let snapshot = state.snapshot();
    let status = if state.running_listener_count() > 0 {
        let listeners = state.engine_listeners();
        let binds = listeners
            .iter()
            .map(|listener| listener.bind_addr.to_string())
            .collect::<Vec<_>>();
        format!(
            "Proxy active · {} · HTTP/1.1 + HTTP/2",
            if binds.is_empty() {
                "listener starting".to_string()
            } else {
                binds.join(", ")
            }
        )
    } else {
        state.status().to_string()
    };
    let theme = cx.theme();
    let muted_fg = theme.muted_foreground;
    let (trust_label, trust_color) = match &snapshot.trust {
        TrustStatus::Ready { .. } => ("CA ready", theme.success),
        TrustStatus::NoProject => ("", muted_fg),
        TrustStatus::NotConfigured => ("No CA", muted_fg),
        _ => ("CA needs attention", theme.warning),
    };
    let rules = state.scope_rule_list().len();
    let item = |icon: gpui_kit::assets::IconName, text: String| {
        h_flex().gap_1().child(Icon::new(icon).xsmall()).child(text)
    };
    StatusBar::new()
        .h_7()
        .px_3()
        .left(
            div()
                .id("status-message")
                .max_w(px(720.))
                .truncate()
                .child(status),
        )
        .when(state.project_open(), |bar| {
            bar.right(item(
                gpui_kit::assets::IconName::Rows3,
                match snapshot.exchange_count {
                    1 => "1 exchange".to_string(),
                    n => format!("{n} exchanges"),
                },
            ))
            .right(item(
                gpui_kit::assets::IconName::Crosshair,
                format!("{rules} scope rule{}", if rules == 1 { "" } else { "s" }),
            ))
            .right(
                h_flex()
                    .gap_1()
                    .child(div().size(px(6.)).rounded_full().bg(trust_color))
                    .child(trust_label),
            )
        })
        .when(!state.filter_query.trim().is_empty(), |bar| {
            bar.right(item(
                gpui_kit::assets::IconName::ListFilter,
                "Filter active".to_string(),
            ))
        })
}
