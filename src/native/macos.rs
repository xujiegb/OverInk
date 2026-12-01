mod direct_touch;
pub use direct_touch::{DirectTouchMonitor, PencilModeMonitor};
pub(crate) use direct_touch::{
    overink_macos_create_overlay, overink_macos_destroy_overlay, overink_macos_focus_drawing,
    overink_macos_order_toolbar, overink_macos_overlay_crosshair, overink_macos_raise_overlay,
    overink_macos_set_passthrough,
};

use crate::sdl::Window;

pub fn configure_metal(window: &Window, extended: bool) {
    if let Some(tag) = window.cocoa_metal_view_tag() {
        direct_touch::overink_macos_configure_metal(window.id.0, tag, extended);
    }
}

pub fn remove_metal_view(window: &Window) {
    if let Some(tag) = window.cocoa_metal_view_tag() {
        direct_touch::overink_macos_remove_metal_view(window.id.0, tag);
    }
}
