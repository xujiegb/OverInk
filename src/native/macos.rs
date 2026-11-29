mod direct_touch;
pub use direct_touch::{DirectTouchMonitor, PencilModeMonitor};
pub(crate) use direct_touch::{
    overink_macos_create_overlay, overink_macos_create_rgba8_bitmap, overink_macos_destroy_overlay,
    overink_macos_order_toolbar, overink_macos_overlay_crosshair, overink_macos_raise_overlay,
    overink_macos_set_passthrough,
};

use crate::sdl::Window;

pub fn configure_metal(window: &Window, extended: bool) {
    direct_touch::overink_macos_configure_metal(window.id.0, extended);
}

pub fn remove_metal_view(window: &Window) {
    direct_touch::overink_macos_remove_metal_view(window.id.0);
}
