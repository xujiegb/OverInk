//! macOS 27 native direct-finger adapter.
//!
//! The Objective-C side owns NSTouch/NSView and its recognizer. No Cocoa
//! object or raw pointer escapes into the application or SDL event model.
use crate::sdl::{self, Window};
use std::{marker::PhantomData, rc::Rc};

unsafe extern "C" {
    pub(crate) safe fn overink_macos_create_overlay(
        props: u32,
        width: i32,
        height: i32,
        grip_width: f32,
        grip_height: f32,
    ) -> u32;
    pub(crate) safe fn overink_macos_raise_overlay(window_id: u32, keyboard: bool) -> bool;
    pub(crate) safe fn overink_macos_order_toolbar(canvas_id: u32, toolbar_id: u32);
    pub(super) safe fn overink_macos_configure_metal(
        window_id: u32,
        tag: isize,
        extended: bool,
    ) -> bool;
    pub(super) safe fn overink_macos_remove_metal_view(window_id: u32, tag: isize);
    pub(crate) safe fn overink_macos_set_passthrough(
        window_id: u32,
        pass: bool,
        refresh_motion: bool,
    ) -> bool;
    pub(crate) safe fn overink_macos_overlay_crosshair(crosshair: bool);
    pub(crate) safe fn overink_macos_destroy_overlay(window_id: u32) -> bool;
    safe fn overink_macos_install_touch(window_id: u32) -> i32;
    safe fn overink_macos_uninstall_touch(window_id: u32);
    safe fn overink_macos_install_pencil(event: u32, wake: extern "C" fn(u32) -> bool) -> bool;
    safe fn overink_macos_uninstall_pencil();
    safe fn overink_macos_focus_pencil(window_id: u32);
}

pub struct DirectTouchMonitor {
    window_id: u32,
    // A view-attached AppKit recognizer must be removed on its owning thread.
    // PhantomData does not allocate or introduce an FFI/raw-pointer type.
    _main_thread: PhantomData<Rc<()>>,
}

impl DirectTouchMonitor {
    pub fn install(window: &Window) -> Result<Option<Self>, String> {
        // The scalar-only bridge validates the AppKit thread and SDL window ID
        // before it retrieves Cocoa objects; no native pointers enter Rust.
        let installed = overink_macos_install_touch(window.id.0);
        match installed {
            1 => Ok(Some(Self {
                window_id: window.id.0,
                _main_thread: PhantomData,
            })),
            0 => Ok(None), // macOS before 27.
            _ => Err("Could not attach the macOS direct-touch recognizer".into()),
        }
    }
}

impl Drop for DirectTouchMonitor {
    fn drop(&mut self) {
        // The bridge ignores invalid IDs and calls outside the AppKit thread.
        overink_macos_uninstall_touch(self.window_id);
    }
}

/// Tracks Apple Pencil change-mode gestures on AppKit's main thread.
pub struct PencilModeMonitor {
    event: u32,
    _main_thread: PhantomData<Rc<()>>,
}

impl PencilModeMonitor {
    pub fn install() -> Result<Self, String> {
        let event = sdl::register_user_event();
        overink_macos_install_pencil(event, queue_pencil_gesture)
            .then(|| Self {
                event,
                _main_thread: PhantomData,
            })
            .ok_or_else(|| "AppKit did not create an Apple Pencil change-mode monitor".into())
    }

    pub fn matches(&self, event: sdl::SDL_EventType) -> bool {
        event.0 == self.event
    }

    pub fn focus(&self, window: &Window) {
        overink_macos_focus_pencil(window.id.0);
    }
}

extern "C" fn queue_pencil_gesture(event: u32) -> bool {
    sdl::push_user_event(event)
}

impl Drop for PencilModeMonitor {
    fn drop(&mut self) {
        overink_macos_uninstall_pencil();
    }
}

/// Called synchronously by the AppKit gesture *action*, not by a worker.
/// The ABI contains only initialized scalars; SDL validates all samples.
#[unsafe(no_mangle)]
pub extern "C" fn overink_macos_touch_event(
    window_id: u32,
    finger_id: u64,
    phase: u32,
    x: f32,
    y: f32,
) {
    let _ = sdl::push_macos_direct_touch(window_id, finger_id, phase, x, y);
}

#[cfg(test)]
mod tests {
    use super::{
        overink_macos_configure_metal, overink_macos_create_overlay, overink_macos_destroy_overlay,
        overink_macos_install_pencil, overink_macos_install_touch, overink_macos_raise_overlay,
        overink_macos_set_passthrough, overink_macos_uninstall_pencil,
        overink_macos_uninstall_touch, queue_pencil_gesture,
    };

    #[test]
    fn off_main_thread_rejects_overlay_calls() -> Result<(), String> {
        let result = std::thread::spawn(|| {
            (
                overink_macos_create_overlay(u32::MAX, 100, 60, 0., 0.),
                overink_macos_raise_overlay(u32::MAX, false),
                overink_macos_destroy_overlay(u32::MAX),
                overink_macos_set_passthrough(u32::MAX, true, true),
                overink_macos_configure_metal(u32::MAX, 1, false),
            )
        })
        .join()
        .map_err(|_| "Off-main-thread overlay bridge panicked")?;
        assert_eq!(result, (0, false, false, false, false));
        Ok(())
    }

    #[test]
    fn off_main_thread_rejects_pencil_monitor() -> Result<(), String> {
        let result = std::thread::spawn(|| {
            let installed =
                overink_macos_install_pencil(crate::sdl::SDL_EVENT_USER.0, queue_pencil_gesture);
            overink_macos_uninstall_pencil();
            installed
        })
        .join()
        .map_err(|_| "Off-main-thread Pencil bridge panicked")?;
        assert!(!result);
        Ok(())
    }

    #[test]
    fn off_main_thread_rejects_direct_touch_install() -> Result<(), String> {
        // Foreign callers may supply any window ID from any thread. The
        // bridge must reject this before touching SDL windows or AppKit views.
        let result = std::thread::spawn(|| {
            let result = overink_macos_install_touch(u32::MAX);
            overink_macos_uninstall_touch(u32::MAX);
            result
        })
        .join()
        .map_err(|_| "Off-main-thread touch bridge panicked")?;
        assert_eq!(result, -1);
        Ok(())
    }
}
