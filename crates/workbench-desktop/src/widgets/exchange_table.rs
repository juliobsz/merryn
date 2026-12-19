//! The virtualized history table.
//!
//! The delegate reads rows straight from [`AppState`]'s paged browse
//! session: only resident pages have rows, and the table reports the rows
//! it shows so the state reads the pages (and row extras) they need. Row
//! selection and the context menu go back to the state; the table holds no
//! copy of the history.

use std::ops::Range;

use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::{ActiveTheme, Sizable, StyledExt, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::{ExchangeState, ScopeLabel};

use super::{
    annotation_swatch, format_bytes, format_time, method_color_name, status_color_name, text_color,
};
use crate::pages::PageId;
use crate::state::AppState;
use crate::state::send_to::ExchangeAction;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Col {
    Marker,
    Seq,
    Method,
    Host,
    Path,
    Status,
    Length,
    Mime,
    Time,
    Duration,
    Notes,
}

const COLUMNS: [Col; 11] = [
    Col::Marker,
    Col::Seq,
    Col::Method,
    Col::Host,
    Col::Path,
    Col::Status,
    Col::Length,
    Col::Mime,
    Col::Time,
    Col::Duration,
    Col::Notes,
];

/// Table delegate over the open project's history.
pub struct ExchangeTable {
    state: Entity<AppState>,
}

impl ExchangeTable {
    pub fn new(state: Entity<AppState>) -> Self {
        Self { state }
    }

    /// The table entity for `state`.
    pub fn build(
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<TableState<ExchangeTable>> {
        cx.new(|cx| {
            TableState::new(Self::new(state), window, cx)
                .sortable(false)
                .col_movable(false)
                .row_selectable(true)
        })
    }

    pub fn render(state: &Entity<TableState<ExchangeTable>>) -> DataTable<ExchangeTable> {
        DataTable::new(state)
            .small()
            .stripe(true)
            .bordered(false)
            .accessibility_label("HTTP history")
    }
}

fn cell_text_of(state: &AppState, row: usize, col: Col) -> Option<String> {
    let summary = state.history_row(row)?;
    let extra = state.extras.get(summary.id);
    Some(match col {
        Col::Marker => String::new(),
        Col::Seq => summary.seq.to_string(),
        Col::Method => summary.method.clone(),
        Col::Host => summary.authority.clone(),
        Col::Path => summary.path.clone(),
        Col::Status => summary
            .status_code
            .map_or_else(|| state_label(summary.state).to_string(), |s| s.to_string()),
        Col::Length => extra
            .and_then(|e| e.length)
            .map_or_else(String::new, format_bytes),
        Col::Mime => extra
            .and_then(|e| e.mime.clone())
            .map(|m| short_mime(&m))
            .unwrap_or_default(),
        Col::Time => format_time(summary.started_at_ms),
        Col::Duration => summary
            .duration_ms
            .map_or_else(String::new, |d| format!("{d} ms")),
        Col::Notes => extra.and_then(|e| e.note.clone()).unwrap_or_default(),
    })
}

fn state_label(state: ExchangeState) -> &'static str {
    match state {
        ExchangeState::Active => "…",
        ExchangeState::Complete => "—",
        _ => workbench_core::browse::exchange_state_label(state),
    }
}

/// `application/json` → `json`, `text/html` → `html`.
fn short_mime(mime: &str) -> String {
    let sub = mime.rsplit('/').next().unwrap_or(mime);
    let sub = sub.rsplit('+').next().unwrap_or(sub);
    sub.strip_prefix("x-").unwrap_or(sub).to_string()
}

impl TableDelegate for ExchangeTable {
    fn columns_count(&self, _: &App) -> usize {
        COLUMNS.len()
    }

    fn rows_count(&self, cx: &App) -> usize {
        self.state.read(cx).history_len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match COLUMNS[col_ix] {
            Col::Marker => Column::new("marker", "")
                .width(px(28.))
                .resizable(false)
                .p_0(),
            Col::Seq => Column::new("seq", "#").width(px(56.)).text_right(),
            Col::Method => Column::new("method", "Method").width(px(76.)),
            Col::Host => Column::new("host", "Host").width(px(190.)),
            Col::Path => Column::new("path", "Path").width(px(320.)),
            Col::Status => Column::new("status", "Status").width(px(64.)),
            Col::Length => Column::new("length", "Length").width(px(76.)).text_right(),
            Col::Mime => Column::new("mime", "MIME").width(px(92.)),
            Col::Time => Column::new("time", "Time").width(px(72.)),
            Col::Duration => Column::new("duration", "Duration")
                .width(px(76.))
                .text_right(),
            Col::Notes => Column::new("notes", "Notes").width(px(240.)),
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let col = COLUMNS[col_ix];
        let state = self.state.read(cx);
        let theme = cx.theme();
        let font = theme.mono_font_family.clone();
        let Some(summary) = state.history_row(row_ix) else {
            return h_flex()
                .w_full()
                .text_xs()
                .text_color(theme.muted_foreground)
                .when(col == Col::Path, |this| this.child("Loading…"));
        };
        let extra = state.extras.get(summary.id).cloned();
        let out_of_scope = state.scope_label(summary) == Some(ScopeLabel::Out);
        let marked = state.is_export_marked(summary.id);
        let fg = if out_of_scope {
            theme.muted_foreground
        } else {
            theme.foreground
        };
        let base = h_flex().w_full().min_w_0().text_xs().text_color(fg);
        match col {
            Col::Marker => base
                .h_full()
                .gap_1()
                .child(
                    div()
                        .w(px(3.))
                        .h(px(16.))
                        .rounded_sm()
                        .when_some(extra.as_ref().and_then(|e| e.color), |this, color| {
                            this.bg(annotation_swatch(color))
                        }),
                )
                .when(marked, |this| {
                    this.child(
                        div()
                            .size(px(7.))
                            .rounded_full()
                            .bg(theme.primary)
                            .id("mark")
                            .tooltip(|window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new("Marked for export")
                                    .build(window, cx)
                            }),
                    )
                }),
            Col::Seq => base
                .justify_end()
                .font_family(font)
                .text_color(theme.muted_foreground)
                .child(summary.seq.to_string()),
            Col::Method => base
                .font_family(font)
                .font_semibold()
                .text_color(if out_of_scope {
                    theme.muted_foreground
                } else {
                    text_color(method_color_name(&summary.method), cx)
                })
                .child(summary.method.clone()),
            Col::Host => base
                .font_family(font)
                .truncate()
                .child(summary.authority.clone()),
            Col::Path => base
                .font_family(font)
                .truncate()
                .child(summary.path.clone()),
            Col::Status => {
                let label = cell_text_of(state, row_ix, col).unwrap_or_default();
                let color = if summary.status_code.is_some() {
                    text_color(status_color_name(summary.status_code), cx)
                } else if matches!(
                    summary.state,
                    ExchangeState::Failed | ExchangeState::Interrupted
                ) {
                    theme.danger
                } else {
                    theme.muted_foreground
                };
                base.font_family(font)
                    .font_semibold()
                    .text_color(color)
                    .child(label)
            }
            Col::Length | Col::Duration => base
                .justify_end()
                .font_family(font)
                .text_color(theme.muted_foreground)
                .child(cell_text_of(state, row_ix, col).unwrap_or_default()),
            Col::Mime | Col::Time => base
                .text_color(theme.muted_foreground)
                .truncate()
                .child(cell_text_of(state, row_ix, col).unwrap_or_default()),
            Col::Notes => base
                .text_color(theme.muted_foreground)
                .truncate()
                .children(extra.and_then(|e| e.note)),
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, cx: &App) -> Option<SharedString> {
        cell_text_of(self.state.read(cx), row_ix, COLUMNS[col_ix]).map(Into::into)
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, cx: &App) -> String {
        cell_text_of(self.state.read(cx), row_ix, COLUMNS[col_ix]).unwrap_or_default()
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let state = self.state.read(cx);
        let (title, description) = if !state.project_open() {
            (
                "No project open",
                "Create or open a project from the Projects page to see its history.",
            )
        } else if state.history_loading() {
            ("Loading history…", "Reading the newest exchanges.")
        } else if !state.filter_query.trim().is_empty() {
            (
                "No exchanges match the filter",
                "Clear or change the filter to see more exchanges.",
            )
        } else {
            (
                "No traffic yet",
                "Start the proxy on the Proxy page and point a browser or client at it.",
            )
        };
        super::empty_state(gpui_kit::assets::IconName::Inbox, title, description, cx)
    }

    fn visible_rows_changed(
        &mut self,
        visible_range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let state = self.state.clone();
        cx.defer(move |cx| {
            state.update(cx, |state, cx| state.show_history_rows(visible_range, cx));
        });
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let Some(summary) = self.state.read(cx).history_row(row_ix) else {
            return menu;
        };
        let id = summary.id;
        let marked = self.state.read(cx).is_export_marked(id);
        let item = |label: &'static str, action: ExchangeAction, state: &Entity<AppState>| {
            let state = state.clone();
            PopupMenuItem::new(label).on_click(move |_, _, cx| {
                state.update(cx, |state, cx| state.run_exchange_action(id, action, cx));
            })
        };
        let state = self.state.clone();
        menu.item(item(
            "Send to Replay",
            ExchangeAction::SendTo(PageId::Replay),
            &self.state,
        ))
        .item(item(
            "Send to Automate",
            ExchangeAction::SendTo(PageId::Automate),
            &self.state,
        ))
        .item(item(
            "Send to Comparer",
            ExchangeAction::SendTo(PageId::Comparer),
            &self.state,
        ))
        .item(item(
            "Send to Decoder",
            ExchangeAction::SendTo(PageId::Decoder),
            &self.state,
        ))
        .item(item(
            "Send to Scripts",
            ExchangeAction::SendTo(PageId::Scripts),
            &self.state,
        ))
        .item(item(
            "Send to Workflows",
            ExchangeAction::SendTo(PageId::Workflows),
            &self.state,
        ))
        .separator()
        .item(item("Copy URL", ExchangeAction::CopyUrl, &self.state))
        .item(item("Copy as cURL", ExchangeAction::CopyCurl, &self.state))
        .item(item(
            "Copy request",
            ExchangeAction::CopyRequest,
            &self.state,
        ))
        .item(item(
            "Copy response",
            ExchangeAction::CopyResponse,
            &self.state,
        ))
        .separator()
        .item(
            PopupMenuItem::new(if marked {
                "Unmark for export"
            } else {
                "Mark for export"
            })
            .on_click(move |_, _, cx| {
                state.update(cx, |state, cx| state.toggle_export_mark(id, cx));
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::short_mime;

    #[test]
    fn mime_types_are_shortened() {
        assert_eq!(short_mime("application/json"), "json");
        assert_eq!(short_mime("application/vnd.api+json"), "json");
        assert_eq!(
            short_mime("application/x-www-form-urlencoded"),
            "www-form-urlencoded"
        );
        assert_eq!(short_mime("text/html"), "html");
    }
}
