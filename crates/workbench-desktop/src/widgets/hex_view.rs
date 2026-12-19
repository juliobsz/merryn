//! Virtualized hex dump: only the rows on screen are laid out, so a
//! multi-megabyte body scrolls as fast as a small one.

use std::sync::Arc;

use gpui_kit::component::{ActiveTheme, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::browse::HEX_ROW_LEN;

/// Row height of the dump.
const ROW_HEIGHT: f32 = 20.;

/// Hex dump of `bytes`, labelled from absolute offset `base`.
#[derive(IntoElement)]
pub struct HexView {
    id: ElementId,
    bytes: Arc<Vec<u8>>,
    base: u64,
}

impl HexView {
    pub fn new(id: impl Into<ElementId>, bytes: Arc<Vec<u8>>) -> Self {
        Self {
            id: id.into(),
            bytes,
            base: 0,
        }
    }
}

/// The hex and ASCII columns of one row.
pub fn hex_columns(bytes: &[u8]) -> (String, String) {
    let mut hex = String::with_capacity(HEX_ROW_LEN * 3 + 1);
    for i in 0..HEX_ROW_LEN {
        if i == 8 {
            hex.push(' ');
        }
        match bytes.get(i) {
            Some(b) => {
                hex.push_str(&format!("{b:02x}"));
                hex.push(' ');
            }
            None => hex.push_str("   "),
        }
    }
    let ascii = bytes
        .iter()
        .take(HEX_ROW_LEN)
        .map(|&b| {
            if b.is_ascii_graphic() || b == b' ' {
                b as char
            } else {
                '·'
            }
        })
        .collect();
    (hex, ascii)
}

impl RenderOnce for HexView {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let rows = self.bytes.len().div_ceil(HEX_ROW_LEN);
        let bytes = self.bytes.clone();
        let base = self.base;
        let font = cx.theme().mono_font_family.clone();
        uniform_list(self.id, rows, move |range, _, cx| {
            let theme = cx.theme();
            range
                .map(|row| {
                    let start = row * HEX_ROW_LEN;
                    let end = (start + HEX_ROW_LEN).min(bytes.len());
                    let (hex, ascii) = hex_columns(&bytes[start..end]);
                    h_flex()
                        .h(px(ROW_HEIGHT))
                        .px_3()
                        .gap_4()
                        .text_xs()
                        .when(row % 2 == 1, |this| this.bg(theme.table_even))
                        .child(
                            div()
                                .w(px(72.))
                                .flex_shrink_0()
                                .text_color(theme.muted_foreground)
                                .child(format!("{:08x}", base + start as u64)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(theme.foreground)
                                .child(hex),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(theme.muted_foreground)
                                .child(ascii),
                        )
                })
                .collect()
        })
        .font_family(font)
        .size_full()
    }
}

#[cfg(test)]
mod tests {
    use super::hex_columns;

    #[test]
    fn rows_split_at_eight_and_mask_control_bytes() {
        let (hex, ascii) = hex_columns(b"Hello\x00\x01World!!!!!");
        assert!(hex.starts_with("48 65 6c 6c 6f 00 01 57  6f "));
        assert_eq!(ascii, "Hello··World!!!!");
        let (hex, ascii) = hex_columns(b"ab");
        assert_eq!(hex.len(), HEX_LEN);
        assert_eq!(ascii, "ab");
    }

    const HEX_LEN: usize = 16 * 3 + 1;
}
