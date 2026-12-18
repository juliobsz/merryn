//! TODO
use gpui_kit::{AnyView, App, Window};
use super::PageId;
pub fn build(id: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    super::placeholder::build(id, window, cx)
}
