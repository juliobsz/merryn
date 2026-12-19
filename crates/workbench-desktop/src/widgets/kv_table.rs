//! Two-column name/value table (headers, parameters, cookies).

use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::{ActiveTheme, Sizable, StyledExt, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

/// Rows of a [`KvTable`].
pub struct KvDelegate {
    pub rows: Vec<(SharedString, SharedString)>,
    name_label: SharedString,
    value_label: SharedString,
}

impl TableDelegate for KvDelegate {
    fn columns_count(&self, _: &App) -> usize {
        2
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("name", self.name_label.clone()).width(px(200.)),
            _ => Column::new("value", self.value_label.clone()).width(px(520.)),
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let (name, value) = self.rows[row_ix].clone();
        let font = theme.mono_font_family.clone();
        h_flex()
            .w_full()
            .min_w_0()
            .font_family(font)
            .text_xs()
            .map(|this| {
                if col_ix == 0 {
                    this.text_color(theme.foreground).font_medium().child(name)
                } else {
                    this.text_color(theme.muted_foreground).child(value)
                }
            })
            .truncate()
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, _: &App) -> Option<SharedString> {
        let (name, value) = self.rows.get(row_ix)?;
        Some(if col_ix == 0 {
            name.clone()
        } else {
            value.clone()
        })
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, _: &App) -> String {
        self.rows
            .get(row_ix)
            .map(|(name, value)| if col_ix == 0 { name } else { value }.to_string())
            .unwrap_or_default()
    }
}

/// A name/value table entity and its rendering.
pub struct KvTable {
    pub state: Entity<TableState<KvDelegate>>,
}

impl KvTable {
    pub fn new(
        name_label: impl Into<SharedString>,
        value_label: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let delegate = KvDelegate {
            rows: Vec::new(),
            name_label: name_label.into(),
            value_label: value_label.into(),
        };
        let state = cx.new(|cx| {
            TableState::new(delegate, window, cx)
                .sortable(false)
                .col_movable(false)
                .row_selectable(true)
        });
        Self { state }
    }

    pub fn set_rows(&self, rows: Vec<(SharedString, SharedString)>, cx: &mut App) {
        self.state.update(cx, |table, cx| {
            if table.delegate().rows != rows {
                table.delegate_mut().rows = rows;
                table.refresh(cx);
                cx.notify();
            }
        });
    }

    pub fn render(&self) -> DataTable<KvDelegate> {
        DataTable::new(&self.state)
            .small()
            .stripe(true)
            .bordered(false)
    }
}
