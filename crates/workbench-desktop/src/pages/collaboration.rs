//! Collaboration page. Not built yet: shows the shared placeholder.

use gpui_kit::{AnyView, App, Window};

use super::{PageId, placeholder};

pub fn build(id: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    placeholder::build(id, window, cx)
}
