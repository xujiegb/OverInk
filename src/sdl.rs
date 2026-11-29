//! SDL is owned by the main thread. Window/renderer pointers never cross threads.
#![deny(clippy::undocumented_unsafe_blocks)]
pub mod dialog;
#[cfg(any(target_os = "windows", target_os = "macos"))]
mod dialog_native;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod dialog_unix;
pub use sdl3_sys::{
    blendmode::*, clipboard::*, error::*, events::*, init::*, keyboard::*, keycode::*, locale::*,
    mouse::*, pen::*, pixels::*, properties::*, rect::*, render::*, stdinc::*, surface::*,
    touch::*, video::*,
};
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "freebsd"))]
use std::marker::PhantomData;
use std::{
    ffi::{CStr, CString, c_void},
    ptr::{self, NonNull},
};

// Runtime owns SDL video initialization and shutdown. Native device and
// cursor queries read this lifecycle flag instead of calling SDL_WasInit
// through a safe extern that cannot enforce its main-thread precondition.
static SDL_VIDEO_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

thread_local! {
    static SDL_VIDEO_DRIVER: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

// Read SDL's Wayland scaling hint while the SDL-owning thread is already in
// its audited native initialization boundary. Screenshot workers only need
// the scalar result, not a callable C API accepting arbitrary pointers.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
static WAYLAND_SCALE_TO_DISPLAY_FORCED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// A borrowed native backend handle whose lifetime is tied to the SDL
/// Window that owns the underlying system object. This also inherits the
/// Window's thread-safety restrictions rather than returning a free-floating
/// NonNull pointer to safe callers.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "freebsd"))]
pub struct NativeWindowHandle<'a> {
    raw: NonNull<c_void>,
    _window: PhantomData<&'a Window>,
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "freebsd"))]
impl NativeWindowHandle<'_> {
    /// Keep the non-null identity and the SDL window borrow tied together
    /// across all supported native backends.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn as_non_null(&self) -> NonNull<c_void> {
        self.raw
    }

    #[cfg(target_os = "windows")]
    pub fn as_hwnd(&self) -> windows::Win32::Foundation::HWND {
        windows::Win32::Foundation::HWND(self.raw.as_ptr())
    }
}

/// Known SDL window property keys, with no arbitrary raw C-string input.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "freebsd"))]
enum NativeWindowProperty {
    #[cfg(target_os = "windows")]
    Win32Hwnd,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    WaylandSurface,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    WaylandDisplay,
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "freebsd"))]
impl NativeWindowProperty {
    fn key(&self) -> Option<NonNull<std::ffi::c_char>> {
        let key = match self {
            #[cfg(target_os = "windows")]
            Self::Win32Hwnd => SDL_PROP_WINDOW_WIN32_HWND_POINTER,
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            Self::WaylandSurface => SDL_PROP_WINDOW_WAYLAND_SURFACE_POINTER,
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            Self::WaylandDisplay => SDL_PROP_WINDOW_WAYLAND_DISPLAY_POINTER,
        };
        NonNull::new(key.cast_mut())
    }
}

/// A native buffer returned by an SDL API that explicitly transfers
/// ownership to the caller via SDL_free. Borrowed SDL strings must not
/// be wrapped by this type.
struct SdlAllocation<T>(NonNull<T>);

/// Native handles only enter
/// these variants from their unique Rust owners; no foreign function pointer
/// or raw buffer can be supplied by application code.
enum SdlNativeAction<'a> {
    IsMainThread,
    ModState,
    ScreenshotTimestamp,
    RegisterUserEvent,
    FreeAllocation(NonNull<c_void>),
    CreateProperties,
    DestroySurface(NonNull<SDL_Surface>),
    DestroyTexture(NonNull<SDL_Texture>),
    DestroyRenderer(NonNull<SDL_Renderer>),
    DestroyWindow(SDL_WindowID, NonNull<SDL_Window>),
    LookupWindow(SDL_WindowID),
    SaveBmp(&'a OwnedSurface, &'a CStr),
    TextureModulation(&'a OwnedTexture, [f32; 3], f32),
    TextureUpload(&'a OwnedTexture, Option<&'a SDL_Rect>, &'a [u8], i32),
    RendererColorProperty(&'a Renderer, RendererPropertyQuery),
    RenderOwnedTexture(
        &'a Renderer,
        OwnedTextureRef<'a>,
        Option<&'a SDL_FRect>,
        Option<&'a SDL_FRect>,
    ),
    ClipboardRead,
    ReadError,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    WaylandScaleToDisplay,
    WindowIccProfile(&'a Window),
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "freebsd"))]
    WindowPointer(&'a Window, NativeWindowProperty),
    WindowNumber(&'a Window, WindowNumberQuery),
    WindowFloat(&'a Window, WindowFloatQuery),
    #[cfg(target_os = "windows")]
    WindowsMonitor(u32),
    IndirectTouch(SDL_TouchID),
    CaptureMouse(bool),
    MouseButtonsReleased,
    ReceiveEvent(&'a mut SDL_Event, i32),
    PushEvent(&'a mut SDL_Event),
    #[cfg(target_os = "linux")]
    FlushQuitEvent,
}

enum SdlNativeResult {
    Done,
    ModState(SDL_Keymod),
    ScreenshotTimestamp(String),
    EventType(u32),
    Properties(SDL_PropertiesID),
    Success(bool),
    Text(Option<String>),
    Profile(Option<Vec<u8>>),
    Window(Option<NonNull<SDL_Window>>),
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "freebsd"))]
    NativePointer(Option<NonNull<c_void>>),
    Number(i64),
    Float(f32),
    #[cfg(target_os = "windows")]
    WindowsMonitor(Option<usize>),
    ColorProperty((bool, f32)),
}

impl SdlNativeResult {
    fn properties(self) -> Option<SDL_PropertiesID> {
        if let Self::Properties(id) = self {
            Some(id)
        } else {
            None
        }
    }

    fn succeeded(self) -> bool {
        matches!(self, Self::Success(true))
    }

    fn text(self) -> Option<String> {
        if let Self::Text(text) = self {
            text
        } else {
            None
        }
    }

    fn profile(self) -> Option<Vec<u8>> {
        if let Self::Profile(bytes) = self {
            bytes
        } else {
            None
        }
    }

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "freebsd"))]
    fn native_pointer(self) -> Option<NonNull<c_void>> {
        if let Self::NativePointer(raw) = self {
            raw
        } else {
            None
        }
    }

    fn number(self) -> i64 {
        if let Self::Number(value) = self {
            value
        } else {
            0
        }
    }

    fn float(self) -> f32 {
        if let Self::Float(value) = self {
            value
        } else {
            1.
        }
    }

    #[cfg(target_os = "windows")]
    fn windows_monitor(self) -> Option<usize> {
        if let Self::WindowsMonitor(handle) = self {
            handle
        } else {
            None
        }
    }

    fn color_property(self) -> (bool, f32) {
        if let Self::ColorProperty(value) = self {
            value
        } else {
            (false, 1.)
        }
    }

    fn mod_state(self) -> SDL_Keymod {
        if let Self::ModState(modifiers) = self {
            modifiers
        } else {
            SDL_KMOD_NONE
        }
    }

    fn event_type(self) -> u32 {
        if let Self::EventType(ty) = self {
            ty
        } else {
            0
        }
    }

    fn screenshot_timestamp(self) -> String {
        if let Self::ScreenshotTimestamp(stem) = self {
            stem
        } else {
            "OverInk".into()
        }
    }
}

/// Native SDL operations are restricted to typed actions; application code
/// never receives unsafe FFI functions or naked SDL-owned allocations.
fn sdl_native(action: SdlNativeAction<'_>) -> SdlNativeResult {
    // SAFETY: Destruction variants are created only by unique Rust owners.
    // Device, event-poll and video operations are checked at the
    // owning main-thread wrappers. SDL_PushEvent copies the locally built
    // user event. Event reception borrows initialized storage on the SDL thread.
    // Getter outputs are initialized local scalars. SDL_free only receives
    // allocations created by SDL and kept in RAII guards.
    unsafe {
        match action {
            SdlNativeAction::IsMainThread => SdlNativeResult::Success(SDL_IsMainThread()),
            SdlNativeAction::ModState => SdlNativeResult::ModState(SDL_GetModState()),
            SdlNativeAction::ScreenshotTimestamp => {
                use sdl3_sys::time::{SDL_DateTime, SDL_GetCurrentTime, SDL_TimeToDateTime};
                let mut ticks = 0;
                let mut date = SDL_DateTime::default();
                let stem = if SDL_GetCurrentTime(&mut ticks)
                    && SDL_TimeToDateTime(ticks, &mut date, true)
                {
                    format!(
                        "OverInk-{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
                        date.year, date.month, date.day, date.hour, date.minute, date.second
                    )
                } else {
                    "OverInk".into()
                };
                SdlNativeResult::ScreenshotTimestamp(stem)
            }
            SdlNativeAction::RegisterUserEvent => SdlNativeResult::EventType(SDL_RegisterEvents(1)),
            SdlNativeAction::FreeAllocation(raw) => {
                SDL_free(raw.as_ptr());
                SdlNativeResult::Done
            }
            SdlNativeAction::CreateProperties => {
                SdlNativeResult::Properties(SDL_CreateProperties())
            }
            SdlNativeAction::DestroySurface(surface) => {
                SDL_DestroySurface(surface.as_ptr());
                SdlNativeResult::Done
            }
            SdlNativeAction::DestroyTexture(texture) => {
                SDL_DestroyTexture(texture.as_ptr());
                SdlNativeResult::Done
            }
            SdlNativeAction::DestroyRenderer(renderer) => {
                SDL_DestroyRenderer(renderer.as_ptr());
                SdlNativeResult::Done
            }
            SdlNativeAction::DestroyWindow(id, window) => {
                if NonNull::new(SDL_GetWindowFromID(id)) == Some(window) {
                    #[cfg(target_os = "macos")]
                    if crate::native::macos::overink_macos_destroy_overlay(id.0) {
                        return SdlNativeResult::Done;
                    }
                    SDL_DestroyWindow(window.as_ptr());
                }
                SdlNativeResult::Done
            }
            SdlNativeAction::LookupWindow(id) => {
                SdlNativeResult::Window(NonNull::new(SDL_GetWindowFromID(id)))
            }
            SdlNativeAction::SaveBmp(surface, name) => {
                SdlNativeResult::Success(SDL_SaveBMP(surface.as_non_null().as_ptr(), name.as_ptr()))
            }
            SdlNativeAction::TextureModulation(texture, rgb, alpha) => {
                let raw = texture.as_non_null().as_ptr();
                SdlNativeResult::Success(
                    SDL_SetTextureColorModFloat(raw, rgb[0], rgb[1], rgb[2])
                        && SDL_SetTextureAlphaModFloat(raw, alpha),
                )
            }
            SdlNativeAction::TextureUpload(texture, rect, rgba, pitch) => {
                SdlNativeResult::Success(SDL_UpdateTexture(
                    texture.as_non_null().as_ptr(),
                    rect.map_or(ptr::null(), |area| area),
                    rgba.as_ptr().cast(),
                    pitch,
                ))
            }
            SdlNativeAction::RendererColorProperty(renderer, query) => {
                let values = if let Some(raw) = renderer.raw {
                    let props = SDL_GetRendererProperties(raw.as_ptr());
                    match query {
                        RendererPropertyQuery::HdrState => (
                            SDL_GetBooleanProperty(
                                props,
                                SDL_PROP_RENDERER_HDR_ENABLED_BOOLEAN,
                                false,
                            ),
                            SDL_GetFloatProperty(props, SDL_PROP_RENDERER_HDR_HEADROOM_FLOAT, 1.),
                        ),
                        RendererPropertyQuery::SdrWhitePoint => (
                            false,
                            SDL_GetFloatProperty(
                                props,
                                SDL_PROP_RENDERER_SDR_WHITE_POINT_FLOAT,
                                1.,
                            ),
                        ),
                    }
                } else {
                    (false, 1.)
                };
                SdlNativeResult::ColorProperty(values)
            }
            SdlNativeAction::RenderOwnedTexture(renderer, texture, source, destination) => {
                let success = if let Some(raw) = renderer.raw {
                    SDL_RenderTexture(
                        raw.as_ptr(),
                        texture.raw().as_ptr(),
                        source.map_or(ptr::null(), |rect| rect),
                        destination.map_or(ptr::null(), |rect| rect),
                    )
                } else {
                    false
                };
                SdlNativeResult::Success(success)
            }
            SdlNativeAction::ClipboardRead => {
                // SDL owns the returned allocation until the RAII guard drops.
                let text = if let Some(raw) = NonNull::new(SDL_GetClipboardText()) {
                    let owned = SdlAllocation(raw);
                    Some(
                        CStr::from_ptr(owned.0.as_ptr())
                            .to_string_lossy()
                            .into_owned(),
                    )
                } else {
                    None
                };
                SdlNativeResult::Text(text)
            }
            SdlNativeAction::ReadError => {
                // SDL and system errors can contain bytes outside UTF-8.
                let message = SDL_GetError();
                let text = if message.is_null() {
                    None
                } else {
                    Some(CStr::from_ptr(message).to_string_lossy().into_owned())
                };
                SdlNativeResult::Text(text)
            }
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            SdlNativeAction::WaylandScaleToDisplay => {
                use sdl3_sys::hints::{
                    SDL_GetHintBoolean, SDL_HINT_VIDEO_WAYLAND_SCALE_TO_DISPLAY,
                };
                SdlNativeResult::Success(SDL_GetHintBoolean(
                    SDL_HINT_VIDEO_WAYLAND_SCALE_TO_DISPLAY,
                    false,
                ))
            }
            SdlNativeAction::WindowIccProfile(window) => {
                // SDL returns an owned profile allocation. The typed Window
                // borrow keeps its SDL handle live through the synchronous
                // copy, and the guard frees the allocation even on rejection.
                let mut size = 0;
                if let Some(profile) =
                    NonNull::new(SDL_GetWindowICCProfile(window.raw.as_ptr(), &mut size))
                        .map(SdlAllocation)
                {
                    let bytes = if size > 0 && size <= 16 * 1024 * 1024 {
                        Some(
                            NonNull::slice_from_raw_parts(profile.0.cast::<u8>(), size)
                                .as_ref()
                                .to_vec(),
                        )
                    } else {
                        None
                    };
                    SdlNativeResult::Profile(bytes)
                } else {
                    // A missing ICC profile is normal; clear SDL's stale error.
                    SDL_ClearError();
                    SdlNativeResult::Profile(None)
                }
            }
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "freebsd"))]
            SdlNativeAction::WindowPointer(window, property) => {
                let raw = if let Some(key) = property.key() {
                    NonNull::new(SDL_GetPointerProperty(
                        SDL_GetWindowProperties(window.raw.as_ptr()),
                        key.as_ptr(),
                        ptr::null_mut(),
                    ))
                } else {
                    None
                };
                SdlNativeResult::NativePointer(raw)
            }
            SdlNativeAction::WindowNumber(window, query) => {
                let value = match query {
                    WindowNumberQuery::DisplayId => {
                        SDL_GetDisplayForWindow(window.raw.as_ptr()).0 as i64
                    }
                    #[cfg(target_os = "macos")]
                    WindowNumberQuery::CocoaMetalViewTag => SDL_GetNumberProperty(
                        SDL_GetWindowProperties(window.raw.as_ptr()),
                        SDL_PROP_WINDOW_COCOA_METAL_VIEW_TAG_NUMBER,
                        0,
                    ),
                    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                    WindowNumberQuery::X11Window => SDL_GetNumberProperty(
                        SDL_GetWindowProperties(window.raw.as_ptr()),
                        SDL_PROP_WINDOW_X11_WINDOW_NUMBER,
                        0,
                    ),
                };
                SdlNativeResult::Number(value)
            }
            SdlNativeAction::WindowFloat(window, query) => {
                let value = match query {
                    WindowFloatQuery::SdrWhiteLevel => SDL_GetFloatProperty(
                        SDL_GetWindowProperties(window.raw.as_ptr()),
                        SDL_PROP_WINDOW_SDR_WHITE_LEVEL_FLOAT,
                        1.,
                    ),
                    WindowFloatQuery::DisplayScale => {
                        SDL_GetWindowDisplayScale(window.raw.as_ptr())
                    }
                    WindowFloatQuery::PixelDensity => {
                        SDL_GetWindowPixelDensity(window.raw.as_ptr())
                    }
                };
                SdlNativeResult::Float(value)
            }
            #[cfg(target_os = "windows")]
            SdlNativeAction::WindowsMonitor(display) => {
                let handle = NonNull::new(SDL_GetPointerProperty(
                    SDL_GetDisplayProperties(SDL_DisplayID(display)),
                    SDL_PROP_DISPLAY_WINDOWS_HMONITOR_POINTER,
                    ptr::null_mut(),
                ))
                // The Win32 monitor handle is passed to the capture thread as
                // an opaque integer. Mark provenance as exposed for the later
                // with_exposed_provenance_mut reconstruction.
                .map(|handle| handle.as_ptr().expose_provenance());
                SdlNativeResult::WindowsMonitor(handle)
            }
            SdlNativeAction::IndirectTouch(device) => SdlNativeResult::Success(matches!(
                SDL_GetTouchDeviceType(device),
                SDL_TOUCH_DEVICE_INDIRECT_ABSOLUTE | SDL_TOUCH_DEVICE_INDIRECT_RELATIVE
            )),
            SdlNativeAction::CaptureMouse(enabled) => {
                SdlNativeResult::Success(SDL_CaptureMouse(enabled))
            }

            SdlNativeAction::MouseButtonsReleased => {
                let (mut x, mut y) = (0.0, 0.0);
                #[cfg(target_os = "macos")]
                let buttons = SDL_GetGlobalMouseState(&mut x, &mut y);
                #[cfg(not(target_os = "macos"))]
                let buttons = SDL_GetMouseState(&mut x, &mut y);
                SdlNativeResult::Success(buttons.0 == 0)
            }
            SdlNativeAction::ReceiveEvent(event, timeout_ms) => {
                SdlNativeResult::Success(SDL_WaitEventTimeout(event, timeout_ms))
            }
            SdlNativeAction::PushEvent(event) => SdlNativeResult::Success(SDL_PushEvent(event)),
            #[cfg(target_os = "linux")]
            SdlNativeAction::FlushQuitEvent => {
                SDL_FlushEvent(SDL_EVENT_QUIT.0);
                SdlNativeResult::Done
            }
        }
    }
}

impl<T> Drop for SdlAllocation<T> {
    fn drop(&mut self) {
        let _ = sdl_native(SdlNativeAction::FreeAllocation(self.0.cast()));
    }
}

pub fn error() -> String {
    sdl_native(SdlNativeAction::ReadError)
        .text()
        .filter(|message| !message.is_empty())
        .unwrap_or_else(|| "SDL did not report an error message".into())
}
pub fn check(value: bool) -> Result<(), String> {
    if value { Ok(()) } else { Err(error()) }
}
pub fn event_type(event: &SdlEvent) -> SDL_EventType {
    event.raw.event_type()
}
fn without_nuls(value: &str) -> std::borrow::Cow<'_, str> {
    if value.contains('\0') {
        std::borrow::Cow::Owned(value.replace('\0', ""))
    } else {
        std::borrow::Cow::Borrowed(value)
    }
}

/// Read only the known Win32 HMONITOR SDL display property. This returns an
/// opaque handle value, not a dereferenceable pointer, and does not expose
/// the SDL properties table to asynchronous capture workers.
#[cfg(target_os = "windows")]
pub(crate) fn windows_monitor_handle(display: u32) -> Option<usize> {
    if !is_main_thread() || !SDL_VIDEO_READY.load(std::sync::atomic::Ordering::Acquire) {
        return None;
    }
    sdl_native(SdlNativeAction::WindowsMonitor(display)).windows_monitor()
}

pub fn is_wayland_session() -> bool {
    std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
        || ["WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}
/// SDL's video lifetime is confined to its creating main thread.
pub struct Runtime {
    video: sdl3::VideoSubsystem,
}
impl Runtime {
    pub fn new(x11: bool, wayland: bool, smoke: bool) -> Result<Self, String> {
        if !is_main_thread() {
            return Err("SDL video must initialize on the main thread".into());
        }
        // A second runtime could change process-wide hints while windows from
        // the first are still live.
        if SDL_VIDEO_READY.load(std::sync::atomic::Ordering::Acquire) {
            return Err("An SDL video runtime is already active".into());
        }
        let wayland = wayland
            && cfg!(any(target_os = "linux", target_os = "freebsd"))
            && is_wayland_session();
        let backend = startup_driver(x11, smoke, wayland);
        use sdl3::hint::{self, Hint};
        if let Some(name) = backend {
            sdl3::clear_error();
            check(hint::set_with_priority(
                "SDL_VIDEO_DRIVER",
                name,
                &Hint::Override,
            ))
            .map_err(|error| format!("Selecting {name} video failed ({error})"))?;
        }
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if backend == Some("x11") {
            // SDL may recreate the XID when choosing a renderer. Keep the
            // compositor active for the recreated overlay window as well.
            check(hint::set_with_priority(
                "SDL_VIDEO_X11_NET_WM_BYPASS_COMPOSITOR",
                "0",
                &Hint::Override,
            ))?;
        }
        // Suppress duplicate synthetic strokes and accept the first contact
        // even when it gives the canvas focus. Release drags over the toolbar.
        for (name, value) in [
            ("SDL_PEN_MOUSE_EVENTS", "0"),
            ("SDL_PEN_TOUCH_EVENTS", "0"),
            ("SDL_TOUCH_MOUSE_EVENTS", "0"),
            ("SDL_MOUSE_TOUCH_EVENTS", "0"),
            ("SDL_MOUSE_FOCUS_CLICKTHROUGH", "1"),
            ("SDL_MOUSE_AUTO_CAPTURE", "0"),
            ("SDL_IME_IMPLEMENTED_UI", "composition"),
        ] {
            hint::set(name, value);
        }
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        hint::set("SDL_WINDOW_ACTIVATE_WHEN_SHOWN", "0");
        let _ = sdl3::set_app_metadata(
            Some("OverInk"),
            Some(crate::VERSION),
            Some("org.overink.OverInk"),
        );
        sdl3::clear_error();
        let video = sdl3::init()
            .and_then(|context| context.video())
            .map_err(|error| {
                format!(
                    "Initializing {} video failed ({error})",
                    backend.unwrap_or("SDL")
                )
            })?;
        SDL_VIDEO_DRIVER.set(Some(video.current_video_driver()));
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        WAYLAND_SCALE_TO_DISPLAY_FORCED.store(
            sdl_native(SdlNativeAction::WaylandScaleToDisplay).succeeded(),
            std::sync::atomic::Ordering::Relaxed,
        );
        SDL_VIDEO_READY.store(true, std::sync::atomic::Ordering::Release);
        Ok(Self { video })
    }

    /// Wait for the first event and drain the rest of SDL's current batch.
    pub fn events(&self, timeout: std::time::Duration) -> impl Iterator<Item = SdlEvent> {
        let timeout_ms = timeout.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
        let mut first = Some(self.receive_event(timeout_ms));
        std::iter::from_fn(move || first.take().unwrap_or_else(|| self.receive_event(0))).fuse()
    }

    fn receive_event(&self, timeout_ms: i32) -> Option<SdlEvent> {
        // Runtime is created on the SDL main thread and its video subsystem
        // keeps this receiver and the event batch tied to that thread.
        let mut event = SdlEvent::default();
        if !sdl_native(SdlNativeAction::ReceiveEvent(&mut event.raw, timeout_ms)).succeeded() {
            return None;
        }
        event.text = event.copy_received_text();
        Some(event)
    }
}

fn startup_driver(x11: bool, smoke: bool, wayland: bool) -> Option<&'static str> {
    if smoke {
        Some("dummy")
    } else if x11 {
        Some("x11")
    } else if wayland {
        Some("wayland")
    } else if cfg!(any(target_os = "linux", target_os = "freebsd")) {
        Some("x11")
    } else {
        None
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        SDL_VIDEO_READY.store(false, std::sync::atomic::Ordering::Release);
        SDL_VIDEO_DRIVER.set(None);
    }
}

/// SDL's driver name is valid for the owning runtime. Cache it on its main
/// thread so window and input handling never allocate or query SDL for it.
pub fn driver() -> &'static str {
    SDL_VIDEO_DRIVER.get().unwrap_or("unknown")
}

/// Check SDL's native main-thread identity without exposing an FFI function.
fn is_main_thread() -> bool {
    sdl_native(SdlNativeAction::IsMainThread).succeeded()
}

/// SDL's Wayland scaling hint as observed at video initialization.
/// OverInk never mutates this hint after initialization.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub fn wayland_scale_to_display_forced() -> bool {
    WAYLAND_SCALE_TO_DISPLAY_FORCED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Display IDs come from SDL enumeration. Only these known queries can
/// cross into the native display backend; no foreign buffers escape.
enum DisplayBoundsKind {
    Full,
    Usable,
}
enum NativeDisplayQuery {
    Bounds(u32, DisplayBoundsKind),
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    DesktopMode(u32),
}
enum NativeDisplayResult {
    Bounds([i32; 4]),
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    DesktopMode([i32; 2], f32),
}

fn native_display_query(query: NativeDisplayQuery) -> Result<NativeDisplayResult, String> {
    if !is_main_thread() {
        return Err("SDL display query requires the main thread".into());
    }
    // SAFETY: The SDL video subsystem and display ID are checked by SDL.
    // These queries only borrow initialized output rectangles or SDL-owned
    // desktop-mode storage, and copy all scalar fields before returning.
    unsafe {
        match query {
            NativeDisplayQuery::Bounds(id, kind) => {
                let mut bounds = SDL_Rect::default();
                let display = SDL_DisplayID(id);
                check(match kind {
                    DisplayBoundsKind::Full => SDL_GetDisplayBounds(display, &mut bounds),
                    DisplayBoundsKind::Usable => SDL_GetDisplayUsableBounds(display, &mut bounds),
                })?;
                Ok(NativeDisplayResult::Bounds([
                    bounds.x, bounds.y, bounds.w, bounds.h,
                ]))
            }
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            NativeDisplayQuery::DesktopMode(id) => {
                let mode = SDL_GetDesktopDisplayMode(SDL_DisplayID(id))
                    .as_ref()
                    .ok_or_else(error)?;
                Ok(NativeDisplayResult::DesktopMode(
                    [mode.w, mode.h],
                    mode.pixel_density,
                ))
            }
        }
    }
}

fn query_display_bounds(id: u32, kind: DisplayBoundsKind) -> Result<[i32; 4], String> {
    match native_display_query(NativeDisplayQuery::Bounds(id, kind))? {
        NativeDisplayResult::Bounds(bounds) => Ok(bounds),
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        NativeDisplayResult::DesktopMode(..) => Err("Unexpected SDL display query result".into()),
    }
}

/// Return usable display bounds only when SDL provides them.
pub fn usable_display_bounds(id: u32) -> Option<[i32; 4]> {
    query_display_bounds(id, DisplayBoundsKind::Usable).ok()
}

/// Read the native mode's logical dimensions and pixel density.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub fn desktop_display_mode(id: u32) -> Option<([i32; 2], f32)> {
    match native_display_query(NativeDisplayQuery::DesktopMode(id)).ok()? {
        NativeDisplayResult::DesktopMode(size, density) => Some((size, density)),
        NativeDisplayResult::Bounds(_) => None,
    }
}

// Consolidate the checked SDL_Event union reads in one audited boundary.
macro_rules! tagged_event {
    ($event:expr, $field:ident, $($tag:pat_param)|+ $(if $guard:expr)?) => {{
        let event = $event;
        if matches!(event.event_type(), $($tag)|+ $(if $guard)?) {
            // SAFETY: The field is read only for SDL event tags that own it.
            Some(unsafe { event.$field })
        } else {
            None
        }
    }};
}

/// Read an SDL finger event only for a matching SDL event type.
pub fn finger_event(event: &SdlEvent) -> Option<SDL_TouchFingerEvent> {
    tagged_event!(
        &event.raw,
        tfinger,
        SDL_EVENT_FINGER_DOWN
            | SDL_EVENT_FINGER_MOTION
            | SDL_EVENT_FINGER_UP
            | SDL_EVENT_FINGER_CANCELED
    )
}

/// Returns the owning SDL window without reading an unchecked union
/// field. Every typed accessor verifies the event's *actual* tag.
pub fn event_window(event: &SdlEvent, ty: SDL_EventType) -> Option<SDL_WindowID> {
    // Never trust a caller-supplied tag as proof of a union's active field.
    if event_type(event) != ty {
        return None;
    }
    let window = match ty {
        SDL_EVENT_MOUSE_BUTTON_DOWN | SDL_EVENT_MOUSE_BUTTON_UP => {
            mouse_button_event(event)?.windowID
        }
        SDL_EVENT_MOUSE_MOTION => mouse_motion_event(event)?.windowID,
        SDL_EVENT_MOUSE_WHEEL => mouse_wheel_event(event)?.windowID,
        SDL_EVENT_FINGER_DOWN
        | SDL_EVENT_FINGER_MOTION
        | SDL_EVENT_FINGER_UP
        | SDL_EVENT_FINGER_CANCELED => finger_event(event)?.windowID,
        SDL_EVENT_PEN_PROXIMITY_IN | SDL_EVENT_PEN_PROXIMITY_OUT => {
            pen_proximity_event(event)?.windowID
        }
        SDL_EVENT_PEN_DOWN | SDL_EVENT_PEN_UP => pen_touch_event(event)?.windowID,
        SDL_EVENT_PEN_BUTTON_DOWN | SDL_EVENT_PEN_BUTTON_UP => pen_button_event(event)?.windowID,
        SDL_EVENT_PEN_MOTION => pen_motion_event(event)?.windowID,
        SDL_EVENT_PEN_AXIS => pen_axis_event(event)?.windowID,
        SDL_EVENT_KEY_DOWN | SDL_EVENT_KEY_UP => key_event(event)?.windowID,
        SDL_EVENT_WINDOW_FOCUS_GAINED
        | SDL_EVENT_WINDOW_FOCUS_LOST
        | SDL_EVENT_WINDOW_MOUSE_LEAVE => {
            tagged_event!(
                &event.raw,
                window,
                SDL_EVENT_WINDOW_FOCUS_GAINED
                    | SDL_EVENT_WINDOW_FOCUS_LOST
                    | SDL_EVENT_WINDOW_MOUSE_LEAVE
            )?
            .windowID
        }
        SDL_EVENT_TEXT_INPUT => tagged_event!(&event.raw, text, SDL_EVENT_TEXT_INPUT)?.windowID,
        SDL_EVENT_TEXT_EDITING => tagged_event!(&event.raw, edit, SDL_EVENT_TEXT_EDITING)?.windowID,
        _ => return None,
    };
    (window.0 != 0).then_some(window)
}

/// Query indirect touch device capability via SDL's native input API.
pub fn indirect_touch_device(device: SDL_TouchID) -> bool {
    // Query native devices only while the Runtime-owned SDL video subsystem
    // is live, and always on SDL's owning main thread.
    is_main_thread()
        && SDL_VIDEO_READY.load(std::sync::atomic::Ordering::Acquire)
        && sdl_native(SdlNativeAction::IndirectTouch(device)).succeeded()
}

/// Validate SDL-provided array counts before forming slices over foreign
/// allocations. Real desktop and locale lists are far below these limits.
fn bounded_sdl_count(count: i32, maximum: usize) -> Option<usize> {
    usize::try_from(count).ok().filter(|&n| n <= maximum)
}

/// Enumerate SDL preferred locales and release SDL-owned storage before return.
pub fn preferred_locales() -> Vec<(String, String)> {
    // SAFETY: SDL owns the returned array, whose bounded count is checked
    // before slicing. SdlAllocation releases it after copying each locale.
    unsafe {
        let mut count = 0;
        let Some(locales) = NonNull::new(SDL_GetPreferredLocales(&mut count)).map(SdlAllocation)
        else {
            return Vec::new();
        };
        let Some(count) = bounded_sdl_count(count, 256) else {
            return Vec::new();
        };
        // SDL allocated the returned pointer array, and the count is now
        // bounded before any pointer arithmetic or slice construction.
        let entries = NonNull::slice_from_raw_parts(locales.0, count).as_ref();
        let name = |ptr: Option<NonNull<std::ffi::c_char>>| {
            if let Some(ptr) = ptr {
                CStr::from_ptr(ptr.as_ptr())
                    .to_str()
                    .unwrap_or_default()
                    .to_owned()
            } else {
                String::new()
            }
        };
        entries
            .iter()
            .filter_map(|locale| locale.as_ref())
            .map(|locale| {
                (
                    name(NonNull::new(locale.language.cast_mut())),
                    name(NonNull::new(locale.country.cast_mut())),
                )
            })
            .collect()
    }
}

/// Query the operating system's theme through SDL.
pub fn system_theme() -> SDL_SystemTheme {
    // SDL's video/theme query must run on the main thread. Avoid querying
    // shared video state from arbitrary safe Rust worker threads.
    if is_main_thread() {
        use sdl3::video::SystemTheme;
        match sdl3::VideoSubsystem::get_system_theme() {
            SystemTheme::Dark => SDL_SYSTEM_THEME_DARK,
            SystemTheme::Light => SDL_SYSTEM_THEME_LIGHT,
            SystemTheme::Unknown => SDL_SYSTEM_THEME_UNKNOWN,
        }
    } else {
        SDL_SYSTEM_THEME_UNKNOWN
    }
}

/// Reserve one user event type while the video subsystem is active.
pub fn register_user_event() -> u32 {
    if !is_main_thread() || !SDL_VIDEO_READY.load(std::sync::atomic::Ordering::Acquire) {
        return 0;
    }
    sdl_native(SdlNativeAction::RegisterUserEvent).event_type()
}

/// Wake the SDL loop with a registered user event carrying no native data.
pub fn push_user_event(ty: u32) -> bool {
    if !(SDL_EVENT_USER.0..SDL_EVENT_LAST.0).contains(&ty) {
        return false;
    }
    // Only the SDL-defined type field is set. The rest of the union stays
    // zeroed and carries no borrowed native data.
    let mut event = SDL_Event::default();
    event.r#type = ty;
    sdl_native(SdlNativeAction::PushEvent(&mut event)).succeeded()
}

/// Owned display metadata, copied from SDL before its native allocation is freed.
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    pub bounds: [i32; 4],
    pub refresh: f64,
    pub scale: f32,
}

pub fn display_info() -> Result<Vec<DisplayInfo>, String> {
    // SAFETY: SDL returns a caller-owned display ID list. Validate the count,
    // copy native metadata synchronously, and release the list through RAII.
    unsafe {
        let mut count = 0;
        let list = NonNull::new(SDL_GetDisplays(&mut count))
            .map(SdlAllocation)
            .ok_or_else(error)?;
        let count = bounded_sdl_count(count, 256)
            .ok_or_else(|| "SDL returned an invalid display count".to_owned())?;
        // Keep the owned SDL allocation alive while iterating a bounded
        // borrowed slice; Rust performs subsequent indexing safely.
        let displays = NonNull::slice_from_raw_parts(list.0, count).as_ref();
        displays
            .iter()
            .copied()
            .enumerate()
            .map(|(i, id)| {
                let mut bounds = SDL_Rect::default();
                if !SDL_GetDisplayBounds(id, &mut bounds) {
                    return Err(error());
                }
                let name = SDL_GetDisplayName(id);
                let mode = SDL_GetCurrentDisplayMode(id);
                let refresh = if mode.is_null() {
                    0.0
                } else if (*mode).refresh_rate_numerator > 0 && (*mode).refresh_rate_denominator > 0
                {
                    (*mode).refresh_rate_numerator as f64 / (*mode).refresh_rate_denominator as f64
                } else {
                    (*mode).refresh_rate as f64
                };
                Ok(DisplayInfo {
                    id: id.0,
                    name: if name.is_null() {
                        format!("Display {}", i + 1)
                    } else {
                        CStr::from_ptr(name).to_string_lossy().into_owned()
                    },
                    bounds: [bounds.x, bounds.y, bounds.w, bounds.h],
                    refresh,
                    scale: SDL_GetDisplayContentScale(id),
                })
            })
            .collect::<Result<Vec<_>, String>>()
    }
}

/// SDL event union accessors: check the tag before reading the corresponding
/// field. Do not use `then_some(unsafe { ... })`: it evaluates eagerly.
/// Read the wheel payload only for a mouse-wheel event.
pub fn mouse_wheel_event(event: &SdlEvent) -> Option<SDL_MouseWheelEvent> {
    tagged_event!(&event.raw, wheel, SDL_EVENT_MOUSE_WHEEL)
}

/// Read keyboard modifiers only on SDL's owning thread.
pub fn mod_state() -> SDL_Keymod {
    if is_main_thread() && SDL_VIDEO_READY.load(std::sync::atomic::Ordering::Acquire) {
        sdl_native(SdlNativeAction::ModState).mod_state()
    } else {
        SDL_KMOD_NONE
    }
}

/// Copy text to the native clipboard, removing embedded NULs as SDL expects.
pub fn set_clipboard_text(value: &str) {
    if !is_main_thread() || !SDL_VIDEO_READY.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let Ok(video) = sdl3::init().and_then(|context| context.video()) else {
        return;
    };
    let _ = video.clipboard().set_clipboard_text(&without_nuls(value));
}

/// Copy SDL-owned clipboard text before releasing its allocation through RAII.
pub fn clipboard_text() -> Option<String> {
    sdl_native(SdlNativeAction::ClipboardRead).text()
}

/// Owns the text from the native queue before SDL can release it.
/// Only this module can construct an event with a native SDL payload.
#[derive(Default)]
pub struct SdlEvent {
    raw: SDL_Event,
    text: Option<String>,
}

/// Synthetic scalar events used by the smoke test and input tests.
macro_rules! synthetic_event {
    ($field:ident, $payload:ty, $($tag:pat_param)|+ $(if $guard:expr)?) => {
        impl From<$payload> for SdlEvent {
            fn from(payload: $payload) -> Self {
                let mut event = Self::default();
                if matches!(payload.r#type, $($tag)|+ $(if $guard)?) {
                    event.raw.$field = payload;
                }
                event
            }
        }
    };
}

synthetic_event!(
    ptouch,
    SDL_PenTouchEvent,
    SDL_EVENT_PEN_DOWN | SDL_EVENT_PEN_UP
);
synthetic_event!(paxis, SDL_PenAxisEvent, SDL_EVENT_PEN_AXIS);
synthetic_event!(
    pproximity,
    SDL_PenProximityEvent,
    SDL_EVENT_PEN_PROXIMITY_IN | SDL_EVENT_PEN_PROXIMITY_OUT
);
synthetic_event!(
    tfinger,
    SDL_TouchFingerEvent,
    SDL_EVENT_FINGER_DOWN
        | SDL_EVENT_FINGER_MOTION
        | SDL_EVENT_FINGER_UP
        | SDL_EVENT_FINGER_CANCELED
);
synthetic_event!(
    button,
    SDL_MouseButtonEvent,
    SDL_EVENT_MOUSE_BUTTON_DOWN | SDL_EVENT_MOUSE_BUTTON_UP
);
#[cfg(test)]
synthetic_event!(pmotion, SDL_PenMotionEvent, SDL_EVENT_PEN_MOTION);
#[cfg(test)]
synthetic_event!(
    pbutton,
    SDL_PenButtonEvent,
    SDL_EVENT_PEN_BUTTON_DOWN | SDL_EVENT_PEN_BUTTON_UP
);
#[cfg(test)]
synthetic_event!(motion, SDL_MouseMotionEvent, SDL_EVENT_MOUSE_MOTION);
#[cfg(test)]
synthetic_event!(wheel, SDL_MouseWheelEvent, SDL_EVENT_MOUSE_WHEEL);
#[cfg(test)]
synthetic_event!(
    key,
    SDL_KeyboardEvent,
    SDL_EVENT_KEY_DOWN | SDL_EVENT_KEY_UP
);
#[cfg(test)]
synthetic_event!(window, SDL_WindowEvent, tag if (SDL_EVENT_WINDOW_FIRST..=SDL_EVENT_WINDOW_LAST).contains(&tag));

impl SdlEvent {
    pub fn text_input(window: SDL_WindowID, timestamp: u64, value: &str) -> Self {
        let mut event = Self::default();
        event.raw.text = SDL_TextInputEvent {
            r#type: SDL_EVENT_TEXT_INPUT,
            windowID: window,
            timestamp,
            ..Default::default()
        };
        event.text = Some(value.to_owned());
        event
    }

    #[cfg(test)]
    pub fn text_editing(window: SDL_WindowID, timestamp: u64, value: &str) -> Self {
        let mut event = Self::default();
        event.raw.edit = SDL_TextEditingEvent {
            r#type: SDL_EVENT_TEXT_EDITING,
            windowID: window,
            timestamp,
            ..Default::default()
        };
        event.text = Some(value.to_owned());
        event
    }

    fn copy_received_text(&mut self) -> Option<String> {
        let (pointer, null_is_empty) = match self.raw.event_type() {
            SDL_EVENT_TEXT_INPUT => {
                let input = tagged_event!(&self.raw, text, SDL_EVENT_TEXT_INPUT)?;
                self.raw.text = SDL_TextInputEvent {
                    text: Default::default(),
                    ..input
                };
                (input.text, false)
            }
            SDL_EVENT_TEXT_EDITING => {
                let edit = tagged_event!(&self.raw, edit, SDL_EVENT_TEXT_EDITING)?;
                self.raw.edit = SDL_TextEditingEvent {
                    text: Default::default(),
                    ..edit
                };
                (edit.text, true)
            }
            _ => return None,
        };
        if pointer.is_null() {
            return null_is_empty.then(String::new);
        }
        // SAFETY: A freshly received SDL packet holds terminated text.
        // The copy completes before SDL dequeues another event.
        Some(
            unsafe { CStr::from_ptr(pointer) }
                .to_string_lossy()
                .into_owned(),
        )
    }
}

pub fn text_input_data(event: &SdlEvent, window: SDL_WindowID) -> Option<(&str, u64)> {
    let input = tagged_event!(&event.raw, text, SDL_EVENT_TEXT_INPUT)?;
    if input.windowID != window {
        return None;
    }
    Some((event.text.as_deref()?, input.timestamp))
}

pub struct TextEditingData<'a> {
    pub timestamp: u64,
    pub text: &'a str,
    pub start: i32,
    pub length: i32,
}

pub fn text_editing_data(event: &SdlEvent, window: SDL_WindowID) -> Option<TextEditingData<'_>> {
    let edit = tagged_event!(&event.raw, edit, SDL_EVENT_TEXT_EDITING)?;
    if edit.windowID != window {
        return None;
    }
    Some(TextEditingData {
        timestamp: edit.timestamp,
        text: event.text.as_deref()?,
        start: edit.start,
        length: edit.length,
    })
}

pub fn mouse_button_event(event: &SdlEvent) -> Option<SDL_MouseButtonEvent> {
    tagged_event!(
        &event.raw,
        button,
        SDL_EVENT_MOUSE_BUTTON_DOWN | SDL_EVENT_MOUSE_BUTTON_UP
    )
}

pub fn mouse_motion_event(event: &SdlEvent) -> Option<SDL_MouseMotionEvent> {
    tagged_event!(&event.raw, motion, SDL_EVENT_MOUSE_MOTION)
}

/// Mouse packets synthesized from pen or touch are handled by their native paths.
pub fn real_mouse_motion(event: &SdlEvent) -> Option<SDL_MouseMotionEvent> {
    mouse_motion_event(event)
        .filter(|motion| motion.which != SDL_PEN_MOUSEID && motion.which != SDL_TOUCH_MOUSEID)
}

pub fn pen_touch_event(event: &SdlEvent) -> Option<SDL_PenTouchEvent> {
    tagged_event!(&event.raw, ptouch, SDL_EVENT_PEN_DOWN | SDL_EVENT_PEN_UP)
}

pub fn pen_button_event(event: &SdlEvent) -> Option<SDL_PenButtonEvent> {
    tagged_event!(
        &event.raw,
        pbutton,
        SDL_EVENT_PEN_BUTTON_DOWN | SDL_EVENT_PEN_BUTTON_UP
    )
}

pub fn pen_axis_event(event: &SdlEvent) -> Option<SDL_PenAxisEvent> {
    tagged_event!(&event.raw, paxis, SDL_EVENT_PEN_AXIS)
}

pub fn pen_motion_event(event: &SdlEvent) -> Option<SDL_PenMotionEvent> {
    tagged_event!(&event.raw, pmotion, SDL_EVENT_PEN_MOTION)
}

pub fn pen_proximity_event(event: &SdlEvent) -> Option<SDL_PenProximityEvent> {
    tagged_event!(
        &event.raw,
        pproximity,
        SDL_EVENT_PEN_PROXIMITY_IN | SDL_EVENT_PEN_PROXIMITY_OUT
    )
}

pub fn key_event(event: &SdlEvent) -> Option<SDL_KeyboardEvent> {
    tagged_event!(&event.raw, key, SDL_EVENT_KEY_DOWN | SDL_EVENT_KEY_UP)
}

pub fn capture_mouse(enable: bool) -> bool {
    if !is_main_thread() {
        return false;
    }
    sdl_native(SdlNativeAction::CaptureMouse(enable)).succeeded()
}

/// An SDL-owned cursor. SDL restores the default when dropping the active cursor.
pub struct SystemCursor {
    _cursor: sdl3::mouse::Cursor,
    #[cfg(target_os = "macos")]
    activation: u64,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
struct CrosshairActivation {
    latest: u64,
    active: Option<u64>,
}

#[cfg(any(target_os = "macos", test))]
impl CrosshairActivation {
    fn install(&mut self) -> u64 {
        self.latest = self.latest.wrapping_add(1);
        self.active = Some(self.latest);
        self.latest
    }

    fn release(&mut self, activation: u64) -> bool {
        if self.active == Some(activation) {
            self.active = None;
            true
        } else {
            false
        }
    }
}

#[cfg(target_os = "macos")]
thread_local! {
    static CROSSHAIR_ACTIVATION: std::cell::RefCell<CrosshairActivation> =
        std::cell::RefCell::new(CrosshairActivation::default());
}

impl SystemCursor {
    pub fn crosshair() -> Option<Self> {
        if !is_main_thread() || !SDL_VIDEO_READY.load(std::sync::atomic::Ordering::Acquire) {
            return None;
        }
        let cursor = sdl3::mouse::Cursor::from_system(sdl3::mouse::SystemCursor::Crosshair).ok()?;
        #[cfg(target_os = "macos")]
        let activation = CROSSHAIR_ACTIVATION.with(|state| {
            let activation = state.borrow_mut().install();
            crate::native::macos::overink_macos_overlay_crosshair(true);
            activation
        });
        cursor.set();
        Some(Self {
            _cursor: cursor,
            #[cfg(target_os = "macos")]
            activation,
        })
    }
}

#[cfg(target_os = "macos")]
impl Drop for SystemCursor {
    fn drop(&mut self) {
        if CROSSHAIR_ACTIVATION.with(|state| state.borrow_mut().release(self.activation)) {
            // Update external Cocoa views before SDL redraws the default cursor.
            crate::native::macos::overink_macos_overlay_crosshair(false);
        }
    }
}

/// Local timestamp for screenshot filenames, using SDL's platform clock.
pub fn screenshot_file_stem() -> String {
    sdl_native(SdlNativeAction::ScreenshotTimestamp).screenshot_timestamp()
}

/// Remove the leftover SDL quit event when dismissing a temporary guide.
#[cfg(target_os = "linux")]
pub fn flush_quit_event() {
    if is_main_thread() {
        let _ = sdl_native(SdlNativeAction::FlushQuitEvent);
    }
}

/// Read an SDL display-removal event only after checking its union tag.
pub fn removed_display_id(event: &SdlEvent) -> Option<u32> {
    tagged_event!(&event.raw, display, SDL_EVENT_DISPLAY_REMOVED).map(|display| display.displayID.0)
}

/// Read a window event's owning ID only for a tagged window event.
pub fn window_event_id(event: &SdlEvent) -> Option<SDL_WindowID> {
    tagged_event!(&event.raw, window, tag if (SDL_EVENT_WINDOW_FIRST..=SDL_EVENT_WINDOW_LAST).contains(&tag))
        .map(|event| event.windowID)
}

/// A reset may apply to an individual window, or all windows (ID zero).
pub fn render_reset_window_id(event: &SdlEvent) -> Option<SDL_WindowID> {
    tagged_event!(
        &event.raw,
        render,
        SDL_EVENT_RENDER_TARGETS_RESET | SDL_EVENT_RENDER_DEVICE_RESET
    )
    .map(|render| render.windowID)
}

/// Check physical buttons on macOS, and SDL's per-window state elsewhere.
pub fn mouse_buttons_released() -> bool {
    is_main_thread() && sdl_native(SdlNativeAction::MouseButtonsReleased).succeeded()
}

/// Boolean window queries return owned scalars rather than native flags.
enum WindowBooleanQuery<'a> {
    TextInputActive,
    Flag(SDL_WindowFlags),
    HdrEnabled,
    // Typed output borrows are valid for the synchronous SDL queries.
    Size(bool, &'a mut [i32; 2]),
    Position(&'a mut [i32; 4]),
    #[cfg(not(target_os = "windows"))]
    Borders(&'a mut [i32; 4]),
}

/// Numeric SDL property reads must use one of these known keys.
enum WindowNumberQuery {
    DisplayId,
    #[cfg(target_os = "macos")]
    CocoaMetalViewTag,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    X11Window,
}

/// Coordinate outputs share one audited SDL boundary.
enum WindowCoordinateQuery {
    Position,
    #[cfg(not(target_os = "windows"))]
    Borders,
}

/// Window floating-point metrics are read using one constrained SDL boundary.
enum WindowFloatQuery {
    SdrWhiteLevel,
    DisplayScale,
    PixelDensity,
}

/// Allowed state changes for one live SDL window. Callers provide only
/// ordinary values and borrowed, initialized rectangles.
enum WindowCommand<'a> {
    InputArea(&'a SDL_Rect),
    SyncInput(bool),
    #[cfg(target_os = "linux")]
    RequestScreenKeyboard,
    ClearComposition,
    SyncAndPumpEvents,
    SetSize([i32; 2]),
    SetPosition([i32; 2]),
    SyncWindow(bool),
    Maximize,
    CenterOnDisplay(u32),
    SetGeometry {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    },
    AlwaysOnTop(bool),
    RaiseIfCurrent {
        keyboard: bool,
    },
    Show(bool),
    SetParent(Option<&'a Window>),
    #[cfg(not(target_os = "windows"))]
    Shape(Option<&'a sdl3::surface::SurfaceRef>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowStyle {
    Normal,
    Overlay,
    Toolbar,
}

thread_local! {
    // Only one controller exists on the SDL thread. Its display events
    // refresh the scale; native hit tests only check the saved dimensions.
    static TOOLBAR_GRIP_SCALE: std::cell::Cell<f32> = const { std::cell::Cell::new(1.) };
}

fn toolbar_grip_contains(x: i32, y: i32, scale: f32) -> bool {
    x >= 0
        && y >= 0
        && (x as f32) < crate::toolbar::WIDTH * scale
        && (y as f32) < crate::toolbar::GRIP_HEIGHT * scale
}

pub struct Window {
    // Only the SDL adapter may use or destroy this owned native handle.
    raw: NonNull<SDL_Window>,
    pub id: SDL_WindowID,
    // Ordinary windows use the Rust SDL owner, including any hit-test callback.
    owner: Option<sdl3::video::Window>,
}
impl Window {
    /// Resolve an ID just returned by an SDL window constructor.
    fn lookup_created(id: SDL_WindowID) -> Result<NonNull<SDL_Window>, String> {
        match sdl_native(SdlNativeAction::LookupWindow(id)) {
            SdlNativeResult::Window(Some(window)) => Ok(window),
            _ => Err(format!(
                "SDL could not find the window it just created: {}",
                error()
            )),
        }
    }

    /// Copy only a known numeric SDL window property; never expose a
    /// property handle or unchecked key to higher-level callers.
    fn query_number(&self, query: WindowNumberQuery) -> i64 {
        sdl_native(SdlNativeAction::WindowNumber(self, query)).number()
    }

    /// Copy initialized coordinate outputs from the already-audited native
    /// Window query boundary. Position failures remain errors; unsupported
    /// decorations still return the zero defaults.
    fn query_coordinates(&self, query: WindowCoordinateQuery) -> Result<[i32; 4], String> {
        if !is_main_thread() {
            return Err("SDL window position query requires the main thread".into());
        }
        let mut output = [0; 4];
        match query {
            WindowCoordinateQuery::Position => {
                check(self.query_bool(WindowBooleanQuery::Position(&mut output)))?;
            }
            #[cfg(not(target_os = "windows"))]
            WindowCoordinateQuery::Borders => {
                let _ = self.query_bool(WindowBooleanQuery::Borders(&mut output));
            }
        }
        Ok(output)
    }

    /// Read native Window state or checked, synchronous output coordinates.
    /// An existing unsafe FFI block handles all SDL_Window pointer queries.
    fn query_bool(&self, query: WindowBooleanQuery<'_>) -> bool {
        // SAFETY: Window owns the live SDL window on the SDL thread.
        // Each branch reads only scalar flags or boolean SDL properties.
        unsafe {
            match query {
                WindowBooleanQuery::Size(in_pixels, output) => {
                    let (mut width, mut height) = (0, 0);
                    let success = if in_pixels {
                        SDL_GetWindowSizeInPixels(self.raw.as_ptr(), &mut width, &mut height)
                    } else {
                        SDL_GetWindowSize(self.raw.as_ptr(), &mut width, &mut height)
                    };
                    if success {
                        *output = [width, height];
                    }
                    success
                }
                WindowBooleanQuery::Position(output) => {
                    let (mut x, mut y) = (0, 0);
                    let success = SDL_GetWindowPosition(self.raw.as_ptr(), &mut x, &mut y);
                    if success {
                        *output = [x, y, 0, 0];
                    }
                    success
                }
                #[cfg(not(target_os = "windows"))]
                WindowBooleanQuery::Borders(output) => {
                    let (mut top, mut left, mut bottom, mut right) = (0, 0, 0, 0);
                    let success = SDL_GetWindowBordersSize(
                        self.raw.as_ptr(),
                        &mut top,
                        &mut left,
                        &mut bottom,
                        &mut right,
                    );
                    *output = [top, left, bottom, right];
                    success
                }
                WindowBooleanQuery::TextInputActive => SDL_TextInputActive(self.raw.as_ptr()),
                WindowBooleanQuery::Flag(flag) => {
                    let flags = self.owner.as_ref().map_or_else(
                        || SDL_GetWindowFlags(self.raw.as_ptr()),
                        sdl3::video::Window::window_flags,
                    );
                    flags & flag != 0
                }
                WindowBooleanQuery::HdrEnabled => {
                    SDL_GetBooleanProperty(
                        SDL_GetWindowProperties(self.raw.as_ptr()),
                        SDL_PROP_WINDOW_HDR_ENABLED_BOOLEAN,
                        false,
                    ) || {
                        let display = SDL_GetDisplayForWindow(self.raw.as_ptr());
                        display.0 != 0
                            && SDL_GetBooleanProperty(
                                SDL_GetDisplayProperties(display),
                                SDL_PROP_DISPLAY_HDR_ENABLED_BOOLEAN,
                                false,
                            )
                    }
                }
            }
        }
    }

    /// Read one SDL-owned window metric without exporting native handles.
    fn query_float(&self, query: WindowFloatQuery) -> f32 {
        sdl_native(SdlNativeAction::WindowFloat(self, query)).float()
    }

    /// Dispatch a closed set of window operations on SDL's owning thread.
    /// Input rectangles remain borrowed only for the synchronous FFI call.
    fn run_command(&self, command: WindowCommand<'_>) -> Result<(), String> {
        // SAFETY: Window holds the live native SDL_Window. Callers can only
        // select the operations listed above and supply initialized Rust
        // scalars or a borrowed SDL_Rect, never an arbitrary native pointer.
        unsafe {
            match command {
                WindowCommand::InputArea(area) => {
                    check(SDL_SetTextInputArea(self.raw.as_ptr(), area, 0))
                }
                WindowCommand::SyncInput(enabled) => {
                    if enabled != SDL_TextInputActive(self.raw.as_ptr()) {
                        if enabled {
                            // Mouse/pen editor activation must not summon an OSK.
                            // The explicit touch/button request below opts in.
                            sdl3::hint::set("SDL_ENABLE_SCREEN_KEYBOARD", "0");
                            check(SDL_StartTextInput(self.raw.as_ptr()))
                        } else {
                            check(SDL_StopTextInput(self.raw.as_ptr()))
                        }
                    } else {
                        Ok(())
                    }
                }
                #[cfg(target_os = "linux")]
                WindowCommand::RequestScreenKeyboard => {
                    // SDL's hint must be set before StartTextInput. Restart
                    // just this editor's input method, then restore the normal
                    // non-OSK policy for subsequent mouse/pen editor activation.
                    check(sdl3::hint::set("SDL_ENABLE_SCREEN_KEYBOARD", "1"))?;
                    if SDL_TextInputActive(self.raw.as_ptr()) {
                        let _ = SDL_StopTextInput(self.raw.as_ptr());
                    }
                    let result = check(SDL_StartTextInput(self.raw.as_ptr()));
                    sdl3::hint::set("SDL_ENABLE_SCREEN_KEYBOARD", "0");
                    result
                }
                WindowCommand::ClearComposition => {
                    SDL_ClearComposition(self.raw.as_ptr());
                    Ok(())
                }
                WindowCommand::SyncAndPumpEvents => {
                    SDL_SyncWindow(self.raw.as_ptr());
                    SDL_PumpEvents();
                    Ok(())
                }
                WindowCommand::SetSize([width, height]) => {
                    check(SDL_SetWindowSize(self.raw.as_ptr(), width, height))
                }
                WindowCommand::SetPosition([x, y]) => {
                    check(SDL_SetWindowPosition(self.raw.as_ptr(), x, y))
                }
                WindowCommand::SyncWindow(clear_error) => {
                    if clear_error {
                        SDL_ClearError();
                    }
                    check(SDL_SyncWindow(self.raw.as_ptr()))
                }
                WindowCommand::Maximize => check(SDL_MaximizeWindow(self.raw.as_ptr())),
                WindowCommand::CenterOnDisplay(id) => {
                    let center = SDL_WINDOWPOS_CENTERED_DISPLAY(SDL_DisplayID(id));
                    check(SDL_SetWindowPosition(self.raw.as_ptr(), center, center))
                }
                WindowCommand::SetGeometry { x, y, w, h } => {
                    check(SDL_SetWindowSize(self.raw.as_ptr(), w, h))?;
                    check(SDL_SetWindowPosition(self.raw.as_ptr(), x, y))
                }
                WindowCommand::AlwaysOnTop(enabled) => {
                    let _ = SDL_SetWindowAlwaysOnTop(self.raw.as_ptr(), enabled);
                    Ok(())
                }
                WindowCommand::RaiseIfCurrent { keyboard } => {
                    let window = SDL_GetWindowFromID(self.id);
                    if !window.is_null() && window == self.raw.as_ptr() {
                        #[cfg(target_os = "macos")]
                        if crate::native::macos::overink_macos_raise_overlay(self.id.0, keyboard) {
                            return Ok(());
                        }
                        #[cfg(target_os = "windows")]
                        if !keyboard && !self.hidden() && self.win32_hwnd().is_some() {
                            return crate::native::raise_win32_overlay(self);
                        }
                        let _ = keyboard;
                        SDL_RaiseWindow(window);
                    }
                    Ok(())
                }
                WindowCommand::Show(show) => {
                    SDL_ClearError();
                    check(if show {
                        SDL_ShowWindow(self.raw.as_ptr())
                    } else {
                        SDL_HideWindow(self.raw.as_ptr())
                    })?;
                    #[cfg(target_os = "macos")]
                    if show {
                        crate::native::macos::overink_macos_raise_overlay(self.id.0, false);
                    }
                    Ok(())
                }
                WindowCommand::SetParent(parent) => {
                    let raw = parent.map_or(ptr::null_mut(), |window| window.raw.as_ptr());
                    if SDL_GetWindowParent(self.raw.as_ptr()) == raw {
                        return Ok(());
                    }
                    check(SDL_SetWindowParent(self.raw.as_ptr(), raw))
                }
                #[cfg(not(target_os = "windows"))]
                WindowCommand::Shape(mask) => check(SDL_SetWindowShape(
                    self.raw.as_ptr(),
                    mask.map_or_else(ptr::null_mut, sdl3::surface::SurfaceRef::raw),
                )),
            }
        }
    }

    /// Query whether this window currently accepts text input.
    pub fn text_input_active(&self) -> bool {
        self.query_bool(WindowBooleanQuery::TextInputActive)
    }

    pub fn set_text_input_area(&self, area: &SDL_Rect) -> bool {
        self.run_command(WindowCommand::InputArea(area)).is_ok()
    }

    pub fn sync_text_input(&self, enabled: bool) {
        let _ = self.run_command(WindowCommand::SyncInput(enabled));
    }

    #[cfg(target_os = "linux")]
    pub fn request_screen_keyboard(&self) -> Result<(), String> {
        self.run_command(WindowCommand::RequestScreenKeyboard)
    }

    pub fn clear_composition(&self) {
        let _ = self.run_command(WindowCommand::ClearComposition);
    }

    pub fn sync_and_pump_events(&self) {
        let _ = self.run_command(WindowCommand::SyncAndPumpEvents);
    }

    pub fn sdr_white_level(&self) -> f32 {
        self.query_float(WindowFloatQuery::SdrWhiteLevel)
    }

    #[cfg(target_os = "linux")]
    pub fn set_size(&self, width: i32, height: i32) -> Result<(), String> {
        self.run_command(WindowCommand::SetSize([width, height]))
    }

    pub fn set_geometry(&self, x: i32, y: i32, w: i32, h: i32) -> Result<(), String> {
        self.run_command(WindowCommand::SetGeometry { x, y, w, h })
    }

    pub fn set_always_on_top(&self, enabled: bool) {
        let _ = self.run_command(WindowCommand::AlwaysOnTop(enabled));
    }

    pub fn raise(&self) {
        let _ = self.run_command(WindowCommand::RaiseIfCurrent { keyboard: false });
    }

    pub fn focus_keyboard(&self) {
        let _ = self.run_command(WindowCommand::RaiseIfCurrent { keyboard: true });
    }

    pub fn input_focused(&self) -> bool {
        self.query_bool(WindowBooleanQuery::Flag(SDL_WINDOW_INPUT_FOCUS))
    }

    pub fn hidden(&self) -> bool {
        self.query_bool(WindowBooleanQuery::Flag(SDL_WINDOW_HIDDEN))
    }

    /// Read the actual SDL window transparency flag.
    pub fn transparent(&self) -> bool {
        self.query_bool(WindowBooleanQuery::Flag(SDL_WINDOW_TRANSPARENT))
    }

    /// Protect the controller from canvas input, or clear the canvas mask.
    #[cfg(not(target_os = "windows"))]
    pub fn set_shape_cutout(
        &self,
        size: [i32; 2],
        cutout: Option<crate::controller::Rect>,
    ) -> Result<(), String> {
        let mask = cutout
            .map(|cutout| canvas_mask_surface(size, cutout))
            .transpose()?;
        self.run_command(WindowCommand::Shape(mask.as_deref()))
    }

    #[cfg(target_os = "macos")]
    fn cocoa_overlay(width: i32, height: i32, style: WindowStyle) -> Result<Self, String> {
        let [grip_width, grip_height] = if style == WindowStyle::Toolbar {
            [crate::toolbar::WIDTH, crate::toolbar::GRIP_HEIGHT]
        } else {
            [0.; 2]
        };
        sdl3::clear_error();
        let id = SDL_WindowID(crate::native::macos::overink_macos_create_overlay(
            width,
            height,
            main_window_flags(style).0,
            grip_width,
            grip_height,
        ));
        if id.0 == 0 {
            return Err(format!(
                "Creating the nonactivating OverInk panel failed ({})",
                error()
            ));
        }
        Ok(Self {
            raw: Self::lookup_created(id)?,
            id,
            owner: None,
        })
    }

    pub fn canvas(runtime: &Runtime, overlay: bool) -> Result<Self, String> {
        const SIZE: [i32; 2] = [1100, 720];
        let style = if overlay {
            WindowStyle::Overlay
        } else {
            WindowStyle::Normal
        };
        #[cfg(target_os = "macos")]
        if overlay && driver() == "cocoa" {
            return Self::cocoa_overlay(SIZE[0], SIZE[1], style);
        }
        let owner = Self::build_owned(runtime, "OverInk - canvas", SIZE, style)?;
        let window = Self::from_owner(owner)?;
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if overlay {
            window.keep_x11_composited()?;
        }
        Ok(window)
    }

    #[cfg(target_os = "linux")]
    pub fn normal(runtime: &Runtime, title: &str, size: [i32; 2]) -> Result<Self, String> {
        Self::from_owner(Self::build_owned(
            runtime,
            title,
            size,
            WindowStyle::Normal,
        )?)
    }

    fn build_owned(
        runtime: &Runtime,
        title: &str,
        [width, height]: [i32; 2],
        style: WindowStyle,
    ) -> Result<sdl3::video::Window, String> {
        let width = u32::try_from(width).map_err(|_| "Invalid SDL window width")?;
        let height = u32::try_from(height).map_err(|_| "Invalid SDL window height")?;
        sdl3::clear_error();
        runtime
            .video
            .window(&without_nuls(title), width, height)
            .set_flags(main_window_flags(style).into())
            .build()
            .map_err(|error| format!("Creating {title} on {} failed ({error})", driver()))
    }

    fn from_owner(owner: sdl3::video::Window) -> Result<Self, String> {
        let id = SDL_WindowID(owner.id());
        if id.0 == 0 {
            return Err(format!("SDL did not assign a window ID: {}", error()));
        }
        Ok(Self {
            raw: Self::lookup_created(id)?,
            id,
            owner: Some(owner),
        })
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    fn keep_x11_composited(&self) -> Result<(), String> {
        if driver() == "x11" {
            let id = self.x11_window_number().ok_or("No X11 overlay window")?;
            crate::x11::keep_composited(id)?;
        }
        Ok(())
    }

    /// The controller needs a transparent back buffer for its rounded hit mask.
    pub fn toolbar(runtime: &Runtime) -> Result<Self, String> {
        const TITLE: &str = "OverInk";
        let width = crate::toolbar::WIDTH as i32;
        let height = crate::toolbar::HEIGHT as i32;
        #[cfg(target_os = "macos")]
        if driver() == "cocoa" {
            return Self::cocoa_overlay(width, height, WindowStyle::Toolbar);
        }

        let mut owner = Self::build_owned(runtime, TITLE, [width, height], WindowStyle::Toolbar)?;
        TOOLBAR_GRIP_SCALE.set(owner.display_scale() / owner.pixel_density().max(0.1));
        // Some video drivers, including the smoke test's dummy driver, have
        // no native window movement. They can still display the controller.
        let _ = owner.set_hit_test(|point| {
            use sdl3::video::HitTestResult;
            if toolbar_grip_contains(point.x(), point.y(), TOOLBAR_GRIP_SCALE.get()) {
                HitTestResult::Draggable
            } else {
                HitTestResult::Normal
            }
        });
        #[cfg(not(target_os = "macos"))]
        set_toolbar_icon(&mut owner);
        let window = Self::from_owner(owner)?;
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        window.keep_x11_composited()?;
        Ok(window)
    }

    pub fn refresh_toolbar_grip(&self) {
        if let Some(owner) = &self.owner {
            TOOLBAR_GRIP_SCALE.set(owner.display_scale() / owner.pixel_density().max(0.1));
        }
    }

    pub fn tooltip(parent: &Self, x: i32, y: i32, w: i32, h: i32) -> Result<Self, String> {
        // SAFETY: The parent is live. SDL transfers ownership of a new popup,
        // which we destroy if it cannot be registered by ID.
        unsafe {
            let raw = SDL_CreatePopupWindow(
                parent.raw.as_ptr(),
                x,
                y,
                w,
                h,
                SDL_WINDOW_TOOLTIP
                    | SDL_WINDOW_HIDDEN
                    | SDL_WINDOW_HIGH_PIXEL_DENSITY
                    | SDL_WINDOW_NOT_FOCUSABLE,
            );
            let raw = NonNull::new(raw).ok_or_else(error)?;
            let id = SDL_GetWindowID(raw.as_ptr());
            if id.0 == 0 {
                let message = error();
                SDL_DestroyWindow(raw.as_ptr());
                return Err(format!("SDL did not assign a window ID: {message}"));
            }
            Ok(Self {
                raw,
                id,
                owner: None,
            })
        }
    }
    /// Read either window geometry in one audited FFI boundary. Each call
    /// performs exactly one SDL query, preserving the rendering fast path.
    fn query_size(&self, in_pixels: bool) -> Option<[i32; 2]> {
        if !is_main_thread() {
            return None;
        }
        let mut output = [0; 2];
        self.query_bool(WindowBooleanQuery::Size(in_pixels, &mut output))
            .then_some(output)
    }

    /// Unclamped dimensions for converting X11 input into screen pixels.
    /// Render sizes may be clamped to one; direct X11 sampling rejects zero.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn capture_coordinate_sizes(&self) -> Option<([f32; 2], [i32; 2])> {
        let [width, height] = self.query_size(false)?;
        let [px, py] = self.query_size(true)?;
        (width > 0 && height > 0 && px > 0 && py > 0)
            .then_some(([width as f32, height as f32], [px, py]))
    }

    pub fn size(&self) -> [f32; 2] {
        let [width, height] = self.query_size(false).unwrap_or([0, 0]);
        [width.max(1) as f32, height.max(1) as f32]
    }
    /// Rebuild the native shape only after an actual pixel-size/DPI change.
    pub fn update_rounded_shape(
        &self,
        applied: &mut Option<([i32; 2], i32)>,
    ) -> Result<bool, String> {
        let pixels = self.pixel_size();
        // SDL's native hit-test uses physical pixels. UI layout uses
        // gui::window_units instead; these are deliberately different spaces.
        // The display scale already includes pixel density, so do not multiply
        // both a UI scale and pixel density here.
        let radius = (f32::from(crate::toolbar::OUTER_RADIUS) * self.scale()).round() as i32;
        let key = (pixels, radius.max(1));
        if *applied == Some(key) {
            return Ok(false);
        }
        *applied = Some(key);
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if let Some(id) = self.x11_window_number() {
            let size = self.query_size(false).ok_or("No X11 toolbar size")?;
            let radius = (f32::from(crate::toolbar::OUTER_RADIUS) * self.ui_scale()).round() as i32;
            crate::x11::set_rounded_input(id, size, radius.max(1))?;
            return Ok(true);
        }
        self.apply_toolbar_mask(key.0, key.1)?;
        Ok(true)
    }

    fn apply_toolbar_mask(&self, size: [i32; 2], radius: i32) -> Result<(), String> {
        let surface = toolbar_mask_surface(size, radius)?;
        if let Some(owner) = &self.owner {
            return owner.set_shape(surface).map_err(|error| error.to_string());
        }
        #[cfg(target_os = "macos")]
        {
            self.run_command(WindowCommand::Shape(Some(&surface)))
        }
        #[cfg(not(target_os = "macos"))]
        Err("Rounded toolbar mask requires an SDL toolbar window".into())
    }

    pub fn arrange_toolbar(&self, expanded: bool, on_display: Option<u32>) -> Result<(), String> {
        let units = self.ui_scale();
        let width = crate::toolbar::WIDTH
            + if expanded {
                crate::toolbar::PANEL_WIDTH
            } else {
                0.
            };
        let (mut w, mut h) = (
            (width * units).round() as i32,
            (crate::toolbar::HEIGHT * units).round() as i32,
        );
        let bounds = on_display
            .or_else(|| self.display_id())
            .and_then(usable_display_bounds);
        if let Some([_, _, available_width, available_height]) = bounds {
            w = w.min((available_width - 16).max(1));
            h = h.min((available_height - 16).max(1));
        }
        let size = [w, h];
        let resized = self.query_size(false) != Some(size);
        if resized {
            self.run_command(WindowCommand::SetSize(size))?;
        }
        let video = driver();
        if let Some([left, top, available_width, available_height]) =
            bounds.filter(|_| video != "wayland")
        {
            let current = self.position().ok();
            let [current_x, current_y] = current.unwrap_or([0, 0]);
            let (x, y) = if on_display.is_some() || current.is_none() {
                (
                    left + if video == "x11" { 0 } else { 8 },
                    top + (available_height - h) / 2,
                )
            } else {
                (current_x, current_y)
            };
            let x = x.clamp(left, left + (available_width - w).max(0));
            let y = y.clamp(top, top + (available_height - h).max(0));
            let moved = current.is_none() || (x, y) != (current_x, current_y);
            if moved {
                self.run_command(WindowCommand::SetPosition([x, y]))?;
            }
            // X11 reports the actual geometry through ConfigureNotify.
            if video != "x11" && (resized || moved) {
                self.run_command(WindowCommand::SyncWindow(false))?;
            }
        }
        Ok(())
    }
    /// Maintain an SDL Wayland transient parent only when it actually changes.
    pub fn set_parent(&self, parent: Option<&Window>) -> Result<(), String> {
        self.run_command(WindowCommand::SetParent(parent))
    }

    /// SDL's border query can fail on window managers without server-side
    /// decoration. Preserve the undecorated default in that case.
    #[cfg(not(target_os = "windows"))]
    pub fn border_size(&self) -> [i32; 4] {
        self.query_coordinates(WindowCoordinateQuery::Borders)
            .unwrap_or([0; 4])
    }

    pub fn position(&self) -> Result<[i32; 2], String> {
        let [x, y, _, _] = self.query_coordinates(WindowCoordinateQuery::Position)?;
        Ok([x, y])
    }
    pub fn pixel_size(&self) -> [i32; 2] {
        let [width, height] = self.query_size(true).unwrap_or([0, 0]);
        [width.max(1), height.max(1)]
    }
    pub fn render_size(&self) -> ([i32; 2], [f32; 2]) {
        let logical = self.size();
        let pixels = self.pixel_size();
        (
            pixels,
            std::array::from_fn(|axis| pixels[axis] as f32 / logical[axis]),
        )
    }
    pub fn scale(&self) -> f32 {
        self.query_float(WindowFloatQuery::DisplayScale).max(1.)
    }
    pub fn pixel_density(&self) -> f32 {
        let density = self.query_float(WindowFloatQuery::PixelDensity);
        if density.is_finite() && density > 0. {
            density
        } else {
            1.
        }
    }
    pub fn ui_scale(&self) -> f32 {
        self.scale() / self.pixel_density()
    }
    pub fn show(&self, show: bool) -> Result<(), String> {
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        if show && self.hidden() && self.transparent() {
            // The renderer may have recreated the native window after the
            // constructor. Apply the explicit no-bypass policy to its live XID.
            self.keep_x11_composited()?;
        }
        self.run_command(WindowCommand::Show(show))
    }
    pub fn display_id(&self) -> Option<u32> {
        let id = self.query_number(WindowNumberQuery::DisplayId) as u32;
        (id != 0).then_some(id)
    }
    /// Borrow a native backend handle from the window property list.
    /// The returned handle cannot outlive this Window in safe Rust.
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "freebsd"))]
    fn native_pointer_property(
        &self,
        property: NativeWindowProperty,
    ) -> Option<NativeWindowHandle<'_>> {
        sdl_native(SdlNativeAction::WindowPointer(self, property))
            .native_pointer()
            .map(|raw| NativeWindowHandle {
                raw,
                _window: PhantomData,
            })
    }

    /// Borrow the Win32 HWND backing this live SDL window.
    #[cfg(target_os = "windows")]
    pub fn win32_hwnd(&self) -> Option<NativeWindowHandle<'_>> {
        self.native_pointer_property(NativeWindowProperty::Win32Hwnd)
    }

    /// Read the Cocoa Metal view tag without exposing the SDL property handle.
    #[cfg(target_os = "macos")]
    pub fn cocoa_metal_view_tag(&self) -> Option<isize> {
        let tag = self.query_number(WindowNumberQuery::CocoaMetalViewTag);
        (tag != 0)
            .then_some(tag)
            .and_then(|tag| tag.try_into().ok())
    }

    /// Borrow the Wayland wl_surface from SDL for the lifetime of this window.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn wayland_surface(&self) -> Option<NativeWindowHandle<'_>> {
        self.native_pointer_property(NativeWindowProperty::WaylandSurface)
    }

    /// Borrow SDL's Wayland display connection while the window remains live.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn wayland_display(&self) -> Option<NativeWindowHandle<'_>> {
        self.native_pointer_property(NativeWindowProperty::WaylandDisplay)
    }

    /// Return the X11 drawable ID associated with this window.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn x11_window_number(&self) -> Option<u32> {
        u32::try_from(self.query_number(WindowNumberQuery::X11Window))
            .ok()
            .filter(|&id| id != 0)
    }

    pub fn icc_profile(&self) -> Option<Vec<u8>> {
        sdl_native(SdlNativeAction::WindowIccProfile(self)).profile()
    }

    pub fn hdr_enabled(&self) -> bool {
        self.query_bool(WindowBooleanQuery::HdrEnabled)
    }
    pub fn place_on_display(&self, id: u32, overlay: bool) -> Result<(), String> {
        let video = driver();
        let [x, y, width, height] = query_display_bounds(id, DisplayBoundsKind::Full)?;
        if overlay && video == "wayland" {
            // XDG fullscreen hides unrelated content behind transparent
            // surfaces. Maximizing keeps the desktop in the compositor.
            self.run_command(WindowCommand::Maximize)?;
        } else if overlay {
            self.set_geometry(x, y, width, height)?;
            // Give the resize time to settle before allocating a software
            // framebuffer. X11 can time out before the window manager's
            // configure event. SDL will still report the later resize.
            let synced = self.run_command(WindowCommand::SyncWindow(true));
            if video != "x11" {
                synced?;
            }
        } else {
            self.run_command(WindowCommand::CenterOnDisplay(id))?;
        }
        Ok(())
    }
    pub fn recover_on_display(&self, id: u32) -> Result<(), String> {
        if driver() == "wayland" {
            return Ok(());
        }
        // The display bounds and window position already have safe SDL
        // adapters. Compare in i64 to avoid overflow on unusual virtual
        // desktop layouts, without another raw FFI call here.
        let [left, top, width, height] = query_display_bounds(id, DisplayBoundsKind::Usable)?;
        let [x, y] = self.position()?;
        let size = self.size();
        let center_x = i64::from(x) + (size[0] * 0.5) as i64;
        let center_y = i64::from(y) + (size[1] * 0.5) as i64;
        let right = i64::from(left) + i64::from(width);
        let bottom = i64::from(top) + i64::from(height);
        if center_x < i64::from(left)
            || center_x >= right
            || center_y < i64::from(top)
            || center_y >= bottom
        {
            self.place_on_display(id, false)?;
        }
        Ok(())
    }
}
impl Drop for Window {
    fn drop(&mut self) {
        if self.owner.is_some() {
            return;
        }
        // Only destroy the SDL-owned window while its ID still resolves to our
        // handle; its native identity can be invalidated by parent teardown.
        let _ = sdl_native(SdlNativeAction::DestroyWindow(self.id, self.raw));
    }
}

fn main_window_flags(style: WindowStyle) -> SDL_WindowFlags {
    let mut flags = SDL_WINDOW_HIDDEN | SDL_WINDOW_HIGH_PIXEL_DENSITY | SDL_WINDOW_ALWAYS_ON_TOP;
    if style != WindowStyle::Toolbar {
        flags |= SDL_WINDOW_RESIZABLE;
    }
    if style != WindowStyle::Normal {
        flags |= SDL_WINDOW_BORDERLESS | SDL_WINDOW_TRANSPARENT;
    }
    flags
}
#[cfg(not(target_os = "macos"))]
fn set_toolbar_icon(owner: &mut sdl3::video::Window) {
    use sdl3::{pixels::PixelFormat, surface::Surface};
    let icon = crate::toolbar::image();
    let (width, height) = icon.dimensions();
    let Ok(mut surface) = Surface::new(width, height, PixelFormat::RGBA32) else {
        return;
    };
    let pitch = surface.pitch() as usize;
    let row_bytes = width as usize * 4;
    surface.with_lock_mut(|pixels| {
        for (dst, src) in pixels
            .chunks_exact_mut(pitch)
            .zip(icon.as_raw().chunks_exact(row_bytes))
        {
            dst[..row_bytes].copy_from_slice(src);
        }
    });
    owner.set_icon(surface);
}

fn mask_surface([width, height]: [i32; 2]) -> Result<sdl3::surface::Surface<'static>, String> {
    use sdl3::{pixels::PixelFormat, surface::Surface};
    if width <= 0 || height <= 0 {
        return Err("Invalid window shape geometry".into());
    }
    // SDL converts window shapes to ARGB32. Allocate in that format and
    // keep the zeroed pixels outside the mask transparent.
    Surface::new(width as u32, height as u32, PixelFormat::ARGB32)
        .map_err(|error| error.to_string())
}

fn write_mask_rect(pixels: &mut [u8], pitch: usize, rect: SDL_Rect, alpha: u8) {
    let SDL_Rect { x, y, w, h } = rect;
    for row in pixels
        .chunks_exact_mut(pitch)
        .skip(y as usize)
        .take(h as usize)
    {
        let span = &mut row[x as usize * 4..(x + w) as usize * 4];
        span.fill(255);
        if alpha != 255 {
            for pixel in span.as_chunks_mut::<4>().0 {
                pixel[0] = alpha;
            }
        }
    }
}

fn toolbar_mask_surface(
    size: [i32; 2],
    radius: i32,
) -> Result<sdl3::surface::Surface<'static>, String> {
    let mut surface = mask_surface(size)?;
    let pitch = surface.pitch() as usize;
    // ARGB32 is alpha-first in memory on both endian orders.
    surface.with_lock_mut(|pixels| {
        paint_toolbar_mask(size, radius, |rects, alpha| {
            for &rect in rects {
                write_mask_rect(pixels, pitch, rect, alpha);
            }
            Ok(())
        })
    })?;
    Ok(surface)
}

#[cfg(not(target_os = "windows"))]
fn canvas_mask_surface(
    size: [i32; 2],
    cutout: crate::controller::Rect,
) -> Result<sdl3::surface::Surface<'static>, String> {
    let mut surface = mask_surface(size)?;
    let pitch = surface.pitch() as usize;
    surface.with_lock_mut(|pixels| {
        for rect in crate::controller::outside(size, Some(cutout)) {
            write_mask_rect(pixels, pitch, rect.sdl(), 255);
        }
    });
    Ok(surface)
}

/// Paint the same corner coverage into safe SDL surfaces and Cocoa panels.
fn paint_toolbar_mask(
    [width, height]: [i32; 2],
    radius: i32,
    mut fill: impl FnMut(&[SDL_Rect], u8) -> Result<(), String>,
) -> Result<(), String> {
    if width <= 0 || height <= 0 || radius <= 0 {
        return Err("Invalid toolbar shape geometry".into());
    }
    let radius = radius.min(width / 2).min(height / 2);
    if radius == 0 {
        return Err("Toolbar window is too small for rounded corners".into());
    }
    let middle = SDL_Rect {
        x: 0,
        y: radius,
        w: width,
        h: height - radius * 2,
    };
    if middle.h > 0 {
        fill(&[middle], 255)?;
    }
    for y in 0..radius {
        let vertical = f64::from(radius) - (f64::from(y) + 0.5);
        let x_edge = f64::from(radius)
            - (f64::from(radius).powi(2) - vertical.powi(2))
                .max(0.)
                .sqrt();
        let inset = (x_edge.ceil() as i32).clamp(0, radius);
        let bottom = height - y - 1;
        let top_row = SDL_Rect {
            x: inset,
            y,
            w: width - inset * 2,
            h: 1,
        };
        if top_row.w > 0 {
            fill(
                &[
                    top_row,
                    SDL_Rect {
                        y: bottom,
                        ..top_row
                    },
                ],
                255,
            )?;
        }
        let edge_alpha = ((f64::from(inset) - x_edge).clamp(0., 1.) * 255.).round() as u8;
        if inset > 0 && edge_alpha > 0 {
            let left = SDL_Rect {
                x: inset - 1,
                y,
                w: 1,
                h: 1,
            };
            let right = SDL_Rect {
                x: width - inset,
                ..left
            };
            fill(
                &[
                    left,
                    right,
                    SDL_Rect { y: bottom, ..left },
                    SDL_Rect { y: bottom, ..right },
                ],
                edge_alpha,
            )?;
        }
    }
    Ok(())
}

/// SDL properties have unique caller ownership and must be destroyed even
/// when renderer or texture construction returns early or unwinds.
struct OwnedProperties {
    id: SDL_PropertiesID,
    owner: sdl3::properties::Properties,
}

impl OwnedProperties {
    fn new() -> Result<Self, String> {
        // No caller can construct a property ID except the SDL lifecycle
        // boundary. The unique owner frees it through Drop.
        let id = sdl_native(SdlNativeAction::CreateProperties)
            .properties()
            .ok_or_else(error)?;
        if id.0 == 0 {
            return Err(error());
        }
        Ok(Self {
            id,
            owner: sdl3::properties::Properties::from_ll(id),
        })
    }

    fn id(&self) -> SDL_PropertiesID {
        self.id
    }
}

/// Release a uniquely owned SDL surface via the native resource dispatcher.
fn destroy_owned_surface(raw: NonNull<SDL_Surface>) {
    let _ = sdl_native(SdlNativeAction::DestroySurface(raw));
}

/// Temporary SDL surface whose native allocation is released even when an
/// operation returns early or unwinds.
struct OwnedSurface(NonNull<SDL_Surface>);

impl OwnedSurface {
    /// Read back an SDL-owned surface and copy its dimensions and format.
    fn readback(
        renderer: &Renderer,
        region: Option<&SDL_Rect>,
    ) -> Result<(Self, [i32; 2], SDL_PixelFormat), String> {
        let renderer = renderer.raw.ok_or("Renderer has been destroyed")?;
        // SAFETY: The live renderer and optional rectangle are borrowed
        // through the call. SDL transfers ownership of a new surface.
        unsafe {
            let raw =
                SDL_RenderReadPixels(renderer.as_ptr(), region.map_or(ptr::null(), |rect| rect));
            let surface = Self(NonNull::new(raw).ok_or_else(error)?);
            let details = surface.as_non_null().as_ref();
            let dimensions = [details.w, details.h];
            let format = details.format;
            if dimensions[0] <= 0 || dimensions[1] <= 0 {
                return Err("SDL returned invalid surface dimensions".into());
            }
            Ok((surface, dimensions, format))
        }
    }

    fn as_non_null(&self) -> NonNull<SDL_Surface> {
        self.0
    }
}

impl Drop for OwnedSurface {
    fn drop(&mut self) {
        destroy_owned_surface(self.0);
    }
}

/// Consume one uniquely owned SDL texture via the native resource dispatcher.
fn destroy_owned_texture(raw: NonNull<SDL_Texture>) {
    let _ = sdl_native(SdlNativeAction::DestroyTexture(raw));
}

/// Uniquely owned, non-null SDL texture shared by the ink and GUI layers.
/// Texture configuration is transactional: on error, the guard destroys the
/// newly created native texture before returning to the caller.
struct OwnedTexture(NonNull<SDL_Texture>);

impl OwnedTexture {
    fn create(
        renderer: &Renderer,
        format: SDL_PixelFormat,
        access: SDL_TextureAccess,
        size: [i32; 2],
        blend: SDL_BlendMode,
        scale: SDL_ScaleMode,
    ) -> Result<Self, String> {
        let [width, height] = size;
        let renderer = renderer.raw.ok_or("Renderer has been destroyed")?;
        // SAFETY: SDL_CreateTexture yields a unique, caller-owned handle on
        // the SDL thread. The NonNull guard releases it if configuration
        // fails, and only one OwnedTexture takes ownership on success.
        unsafe {
            let raw = NonNull::new(SDL_CreateTexture(
                renderer.as_ptr(),
                format,
                access,
                width,
                height,
            ))
            .ok_or_else(error)?;
            let texture = Self(raw);
            check(SDL_SetTextureBlendMode(
                texture.as_non_null().as_ptr(),
                blend,
            ))?;
            check(SDL_SetTextureScaleMode(
                texture.as_non_null().as_ptr(),
                scale,
            ))?;
            Ok(texture)
        }
    }

    fn as_non_null(&self) -> NonNull<SDL_Texture> {
        self.0
    }
}

impl Drop for OwnedTexture {
    fn drop(&mut self) {
        destroy_owned_texture(self.0);
    }
}

/// Owned SDL texture used by the ink renderer. Native calls and its
/// destructor stay in this adapter; live textures are dropped normally
/// before their renderer is recreated.
pub struct InkTexture {
    raw: OwnedTexture,
    dimensions: [i32; 2],
}

impl InkTexture {
    pub fn new(
        renderer: &Renderer,
        dimensions: [i32; 2],
        access: SDL_TextureAccess,
        blend: SDL_BlendMode,
    ) -> Result<Self, String> {
        Self::with_format(renderer, dimensions, access, blend, SDL_PIXELFORMAT_RGBA32)
    }

    pub fn with_format(
        renderer: &Renderer,
        [width, height]: [i32; 2],
        access: SDL_TextureAccess,
        blend: SDL_BlendMode,
        format: SDL_PixelFormat,
    ) -> Result<Self, String> {
        if width <= 0 || height <= 0 {
            return Err("Ink texture dimensions must be positive".into());
        }
        let raw = OwnedTexture::create(
            renderer,
            format,
            access,
            [width, height],
            blend,
            SDL_SCALEMODE_NEAREST,
        )?;
        Ok(Self {
            raw,
            dimensions: [width, height],
        })
    }

    pub fn dimensions(&self) -> [i32; 2] {
        self.dimensions
    }

    pub fn update_rgba8(&self, pixels: &[u8]) -> Result<(), String> {
        let [width, height] = self.dimensions;
        let pitch = usize::try_from(width)
            .ok()
            .and_then(|w| w.checked_mul(4))
            .and_then(|row| i32::try_from(row).ok())
            .ok_or("Invalid ink texture upload pitch")?;
        let expected = usize::try_from(height)
            .ok()
            .and_then(|h| h.checked_mul(pitch as usize))
            .ok_or("Invalid ink texture upload dimensions")?;
        if pixels.len() != expected {
            return Err("Ink texture pixel buffer size mismatch".into());
        }
        // The dimensions, pitch, and byte count were validated above; the
        // native dispatcher synchronously borrows the owned texture and pixels.
        check(
            sdl_native(SdlNativeAction::TextureUpload(
                &self.raw, None, pixels, pitch,
            ))
            .succeeded(),
        )
    }

    pub fn set_modulation(&self, rgb: [f32; 3], alpha: f32) -> Result<(), String> {
        // Both native modulation calls use only the live texture and copied
        // scalar values. A failed color update never performs the alpha update.
        check(sdl_native(SdlNativeAction::TextureModulation(&self.raw, rgb, alpha)).succeeded())
    }

    pub fn draw(
        &self,
        renderer: &Renderer,
        source: Option<&SDL_FRect>,
        destination: Option<&SDL_FRect>,
    ) -> Result<(), String> {
        renderer.draw_owned_texture(OwnedTextureRef::Ink(self), source, destination)
    }
}

/// Owned background snapshot texture, including HDR linear-sRGB textures.
pub struct SnapshotTexture {
    raw: OwnedTexture,
    size: [i32; 2],
    pitch: i32,
    linear: bool,
}

impl SnapshotTexture {
    pub fn new(renderer: &Renderer, dimensions: [u32; 2], linear: bool) -> Result<Self, String> {
        let [width, height] = dimensions;
        let w = i32::try_from(width).map_err(|_| "Snapshot width is too large")?;
        let h = i32::try_from(height).map_err(|_| "Snapshot height is too large")?;
        let bytes_per_pixel = if linear { 8usize } else { 4usize };
        let row_bytes = (width as usize)
            .checked_mul(bytes_per_pixel)
            .ok_or("Snapshot row is too wide")?;
        let pitch = i32::try_from(row_bytes).map_err(|_| "Snapshot row is too wide")?;
        if w <= 0 || h <= 0 {
            return Err("Invalid snapshot image dimensions".into());
        }
        let size = [w, h];
        if !linear {
            let raw = OwnedTexture::create(
                renderer,
                SDL_PIXELFORMAT_RGBA32,
                SDL_TEXTUREACCESS_STATIC,
                size,
                SDL_BLENDMODE_NONE,
                SDL_SCALEMODE_LINEAR,
            )?;
            return Ok(Self {
                raw,
                size,
                pitch,
                linear,
            });
        }
        if !renderer.extended {
            return Err("The renderer cannot display the captured HDR range".into());
        }
        let renderer = renderer.raw.ok_or("Renderer has been destroyed")?;
        // SAFETY: The live renderer, properties and texture each have
        // one Rust owner through native configuration.
        unsafe {
            let props = OwnedProperties::new()?;
            check(SDL_SetNumberProperty(
                props.id(),
                SDL_PROP_TEXTURE_CREATE_FORMAT_NUMBER,
                SDL_PIXELFORMAT_RGBA64_FLOAT.0 as i64,
            ))?;
            check(SDL_SetNumberProperty(
                props.id(),
                SDL_PROP_TEXTURE_CREATE_COLORSPACE_NUMBER,
                SDL_COLORSPACE_SRGB_LINEAR.0 as i64,
            ))?;
            check(SDL_SetNumberProperty(
                props.id(),
                SDL_PROP_TEXTURE_CREATE_WIDTH_NUMBER,
                width as i64,
            ))?;
            check(SDL_SetNumberProperty(
                props.id(),
                SDL_PROP_TEXTURE_CREATE_HEIGHT_NUMBER,
                height as i64,
            ))?;
            // A display snapshot is already mapped. Do not tone-map it again.
            check(SDL_SetFloatProperty(
                props.id(),
                SDL_PROP_TEXTURE_CREATE_HDR_HEADROOM_FLOAT,
                0.,
            ))?;
            let raw = SDL_CreateTextureWithProperties(renderer.as_ptr(), props.id());
            let texture = OwnedTexture(NonNull::new(raw).ok_or_else(error)?);
            check(SDL_SetTextureBlendMode(
                texture.as_non_null().as_ptr(),
                SDL_BLENDMODE_NONE,
            ))?;
            check(SDL_SetTextureScaleMode(
                texture.as_non_null().as_ptr(),
                SDL_SCALEMODE_LINEAR,
            ))?;
            Ok(Self {
                raw: texture,
                size,
                pitch,
                linear,
            })
        }
    }

    pub fn update_rows(&self, first: usize, pixels: &[u8]) -> Result<(), String> {
        let pitch = self.pitch as usize;
        let height = i32::try_from(pixels.len() / pitch).map_err(|_| "Too many snapshot rows")?;
        let first = i32::try_from(first).map_err(|_| "Invalid snapshot row offset")?;
        if height == 0
            || !pixels.len().is_multiple_of(pitch)
            || first
                .checked_add(height)
                .is_none_or(|end| end > self.size[1])
        {
            return Err("Invalid snapshot upload rows".into());
        }
        let rect = SDL_Rect {
            x: 0,
            y: first,
            w: self.size[0],
            h: height,
        };
        let partial = first != 0 || height != self.size[1];
        check(
            sdl_native(SdlNativeAction::TextureUpload(
                &self.raw,
                partial.then_some(&rect),
                pixels,
                self.pitch,
            ))
            .succeeded(),
        )
    }

    pub fn draw(&self, renderer: &Renderer, destination: &SDL_FRect) -> Result<(), String> {
        let draw = || {
            renderer.draw_owned_texture(OwnedTextureRef::Snapshot(self), None, Some(destination))
        };
        if !self.linear {
            return draw();
        }
        let white = renderer.sdr_white_point();
        if !white.is_finite() || white <= 0. {
            return Err("Invalid SDR reference white level".into());
        }
        // SDL applies the SDR reference white to draws of linear snapshots.
        // Cancel only that multiplier without changing the caller's color scale.
        renderer.with_absolute_color_scale(1. / white, draw)
    }
}

/// Validate an egui upload without dereferencing any native SDL texture.
/// The SDL backend is allowed to read only the advertised source rectangle.
fn gui_upload_valid(texture: [i32; 2], source: [i32; 2], rect: Option<&SDL_Rect>) -> bool {
    match rect {
        None => source == texture,
        Some(area) => {
            area.x >= 0
                && area.y >= 0
                && area.w > 0
                && area.h > 0
                && [area.w, area.h] == source
                && area
                    .x
                    .checked_add(area.w)
                    .is_some_and(|end| end <= texture[0])
                && area
                    .y
                    .checked_add(area.h)
                    .is_some_and(|end| end <= texture[1])
        }
    }
}

/// Owned SDL texture backing egui's font atlas and custom UI images.
pub struct GuiTexture {
    raw: OwnedTexture,
    dimensions: [i32; 2],
}

impl GuiTexture {
    pub fn new(renderer: &Renderer, width: usize, height: usize) -> Result<Self, String> {
        let w = i32::try_from(width).map_err(|_| "egui texture width is too large")?;
        let h = i32::try_from(height).map_err(|_| "egui texture height is too large")?;
        if w <= 0 || h <= 0 {
            return Err("egui texture dimensions must be positive".into());
        }
        let raw = OwnedTexture::create(
            renderer,
            SDL_PIXELFORMAT_RGBA32,
            SDL_TEXTUREACCESS_STATIC,
            [w, h],
            SDL_BLENDMODE_BLEND,
            SDL_SCALEMODE_LINEAR,
        )?;
        Ok(Self {
            raw,
            dimensions: [w, h],
        })
    }

    pub fn update(
        &self,
        dimensions: [usize; 2],
        rgba: &[u8],
        rect: Option<&SDL_Rect>,
    ) -> Result<(), String> {
        let [width, height] = dimensions;
        let pitch = width
            .checked_mul(4)
            .and_then(|n| i32::try_from(n).ok())
            .ok_or("egui texture row is too wide")?;
        let bytes = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(4))
            .ok_or("egui texture is too large")?;
        if rgba.len() != bytes {
            return Err("egui texture pixel buffer size mismatch".into());
        }
        let dimensions = [
            i32::try_from(width).map_err(|_| "egui texture width exceeds i32")?,
            i32::try_from(height).map_err(|_| "egui texture height exceeds i32")?,
        ];
        if !gui_upload_valid(self.dimensions, dimensions, rect) {
            return Err("egui texture upload has invalid dimensions or bounds".into());
        }
        // SDL receives only the checked borrowed region and the exact RGBA
        // payload through the existing native operation dispatcher.
        check(sdl_native(SdlNativeAction::TextureUpload(&self.raw, rect, rgba, pitch)).succeeded())
    }

    pub fn geometry(
        &self,
        renderer: &Renderer,
        vertices: &[SDL_Vertex],
        indices: &[u32],
    ) -> Result<(), String> {
        renderer.geometry(GeometryTexture::Gui(self), vertices, indices)
    }
}

/// Run a cleanup action if a rendering callback unwinds. Normal paths
/// explicitly restore and disarm it so SDL failures can still be reported.
struct RestoreOnDrop<F: FnOnce()> {
    cleanup: Option<F>,
}

impl<F: FnOnce()> RestoreOnDrop<F> {
    fn new(cleanup: F) -> Self {
        Self {
            cleanup: Some(cleanup),
        }
    }

    fn disarm(&mut self) {
        self.cleanup = None;
    }
}

impl<F: FnOnce()> Drop for RestoreOnDrop<F> {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

/// One of the only legal sources for a geometry texture. The native pointer
/// cannot outlive the borrowed Rust texture.
pub enum GeometryTexture<'a> {
    Solid,
    Ink(&'a InkTexture),
    Gui(&'a GuiTexture),
}

impl GeometryTexture<'_> {
    fn raw(&self) -> Option<NonNull<SDL_Texture>> {
        match self {
            Self::Solid => None,
            Self::Ink(texture) => Some(texture.raw.0),
            Self::Gui(texture) => Some(texture.raw.0),
        }
    }
}

/// A borrow of a live, adapter-owned texture, not an arbitrary SDL handle.
enum OwnedTextureRef<'a> {
    Ink(&'a InkTexture),
    Snapshot(&'a SnapshotTexture),
}

impl OwnedTextureRef<'_> {
    fn raw(&self) -> NonNull<SDL_Texture> {
        match self {
            Self::Ink(texture) => texture.raw.0,
            Self::Snapshot(texture) => texture.raw.0,
        }
    }
}

/// Query only the renderer color-space information that callers need.
enum RendererPropertyQuery {
    HdrState,
    SdrWhitePoint,
}

/// Renderer target changes only borrow an owned ink target or restore the
/// previous native target returned by SDL; no higher-level caller can pass
/// an arbitrary texture pointer.
enum RenderTarget<'a> {
    Ink(&'a InkTexture),
    Previous(Option<NonNull<SDL_Texture>>),
}

/// Closed set of SDL renderer commands; callers cannot supply native function
/// pointers or arbitrary memory for the renderer to access.
enum RenderCommand<'a> {
    Clear([f32; 4]),
    ReplaceRect(&'a SDL_FRect, [f32; 4]),
    Clip(Option<&'a SDL_Rect>),
    Viewport(&'a SDL_Rect),
    Scale([f32; 2]),
    GetColorScale(&'a mut f32),
    SetColorScale(f32),
    ReadTarget(&'a mut Option<NonNull<SDL_Texture>>),
    SetTarget(RenderTarget<'a>),
    Geometry(GeometryTexture<'a>, &'a [SDL_Vertex], &'a [u32], i32, i32),
    Flush,
    Present,
}

pub struct Renderer {
    // Only the SDL adapter may create, use or destroy this native handle.
    // Callers draw through checked, borrowed APIs rather than raw pointers.
    raw: Option<NonNull<SDL_Renderer>>,
    pub extended: bool,
    pub name: String,
}
impl Renderer {
    /// Read only known SDL renderer color properties at the FFI boundary.
    /// HDR uses both fields from the same property handle.
    fn query_color_property(&self, query: RendererPropertyQuery) -> (bool, f32) {
        sdl_native(SdlNativeAction::RendererColorProperty(self, query)).color_property()
    }

    /// Render an adapter-owned texture. The enum keeps the native pointer
    /// tied to an active Rust borrow, including across color-scale callbacks.
    fn draw_owned_texture(
        &self,
        texture: OwnedTextureRef<'_>,
        source: Option<&SDL_FRect>,
        destination: Option<&SDL_FRect>,
    ) -> Result<(), String> {
        if self.raw.is_none() {
            return Err("Renderer has been destroyed".into());
        }
        check(
            sdl_native(SdlNativeAction::RenderOwnedTexture(
                self,
                texture,
                source,
                destination,
            ))
            .succeeded(),
        )
    }

    /// The only FFI dispatch for ordinary clear, clip, scale, flush and
    /// presentation commands. Borrowed rectangles remain live through each
    /// synchronous call; the renderer is owned by this adapter.
    fn run_command(&self, command: RenderCommand<'_>) -> Result<(), String> {
        let Some(renderer) = self.raw else {
            return Err("Renderer has been destroyed".into());
        };
        // SAFETY: Renderer owns a live SDL_Renderer on SDL's main thread.
        // Each command passes only initialized scalars or a borrowed SDL_Rect
        // whose lifetime covers the synchronous native call.
        unsafe {
            match command {
                RenderCommand::Clear([r, g, b, a]) => {
                    check(SDL_SetRenderDrawColorFloat(renderer.as_ptr(), r, g, b, a))?;
                    check(SDL_RenderClear(renderer.as_ptr()))
                }
                RenderCommand::ReplaceRect(rect, [r, g, b, a]) => {
                    check(SDL_SetRenderDrawColorFloat(renderer.as_ptr(), r, g, b, a))?;
                    check(SDL_SetRenderDrawBlendMode(
                        renderer.as_ptr(),
                        SDL_BLENDMODE_NONE,
                    ))?;
                    let draw = check(SDL_RenderFillRect(renderer.as_ptr(), rect));
                    let restore = check(SDL_SetRenderDrawBlendMode(
                        renderer.as_ptr(),
                        SDL_BLENDMODE_BLEND,
                    ));
                    draw.and(restore)
                }
                RenderCommand::Clip(clip) => check(SDL_SetRenderClipRect(
                    renderer.as_ptr(),
                    clip.map_or(ptr::null(), |rect| rect),
                )),
                RenderCommand::Viewport(viewport) => {
                    check(SDL_SetRenderViewport(renderer.as_ptr(), viewport))
                }
                RenderCommand::Scale([x, y]) => check(SDL_SetRenderScale(renderer.as_ptr(), x, y)),
                RenderCommand::GetColorScale(previous) => {
                    check(SDL_GetRenderColorScale(renderer.as_ptr(), previous))
                }
                RenderCommand::SetColorScale(scale) => {
                    check(SDL_SetRenderColorScale(renderer.as_ptr(), scale))
                }
                RenderCommand::ReadTarget(previous) => {
                    *previous = NonNull::new(SDL_GetRenderTarget(renderer.as_ptr()));
                    Ok(())
                }
                RenderCommand::SetTarget(target) => {
                    let raw = match target {
                        RenderTarget::Ink(texture) => texture.raw.as_non_null().as_ptr(),
                        RenderTarget::Previous(previous) => {
                            previous.map_or(ptr::null_mut(), NonNull::as_ptr)
                        }
                    };
                    check(SDL_SetRenderTarget(renderer.as_ptr(), raw))
                }
                RenderCommand::Geometry(texture, vertices, indices, vertex_count, index_count) => {
                    check(SDL_RenderGeometry(
                        renderer.as_ptr(),
                        texture.raw().map_or(ptr::null_mut(), NonNull::as_ptr),
                        vertices.as_ptr(),
                        vertex_count,
                        indices.as_ptr().cast(),
                        index_count,
                    ))
                }
                RenderCommand::Flush => check(SDL_FlushRenderer(renderer.as_ptr())),
                RenderCommand::Present => check(SDL_RenderPresent(renderer.as_ptr())),
            }
        }
    }

    /// Release this renderer once, including when macOS recreates the Metal
    /// output. Drop uses the same path to avoid accidental double-destruction.
    fn destroy_native(&mut self) {
        let Some(raw) = self.raw.take() else {
            return;
        };
        // Taking this handle preserves single ownership and prevents a
        // second release during renderer or Metal output recreation.
        let _ = sdl_native(SdlNativeAction::DestroyRenderer(raw));
    }

    pub fn new(window: &Window, force_sdr: bool) -> Result<Self, String> {
        Self::create(window, force_sdr, None)
    }
    pub fn software(window: &Window) -> Result<Self, String> {
        Self::create(window, true, Some("software"))
    }
    fn create(window: &Window, force_sdr: bool, driver: Option<&str>) -> Result<Self, String> {
        use sdl3::properties::{Properties, Setter};
        let props = OwnedProperties::new()?;
        if let Some(driver) = driver {
            props
                .owner
                .set("SDL.renderer.create.name", driver)
                .map_err(|error| error.to_string())?;
        }
        // SAFETY: The window is live and the properties remain owned through
        // renderer creation. The resulting renderer handle is checked.
        unsafe {
            if !SDL_SetPointerProperty(
                props.id(),
                SDL_PROP_RENDERER_CREATE_WINDOW_POINTER,
                window.raw.as_ptr().cast(),
            ) {
                let message = error();
                return Err(message);
            }
            let mut raw = None;
            // Windows uses D3D11's legacy blit swap chain for transparent
            // windows. Some HDR drivers can still create an FP16 scRGB
            // renderer on that path; attempt it only on an HDR display, then
            // fall back to SDR if SDL rejects it. Do not make all translucent
            // SDR windows pay for an unnecessary 16-bit-per-channel surface.
            let extended_output = cfg!(target_os = "macos")
                || (cfg!(target_os = "windows") && (!window.transparent() || window.hdr_enabled()));
            if !force_sdr && extended_output {
                SDL_SetNumberProperty(
                    props.id(),
                    SDL_PROP_RENDERER_CREATE_OUTPUT_COLORSPACE_NUMBER,
                    SDL_COLORSPACE_SRGB_LINEAR.0 as i64,
                );
                SDL_ClearError();
                raw = NonNull::new(SDL_CreateRendererWithProperties(props.id()));
                #[cfg(target_os = "macos")]
                if raw.is_none() {
                    crate::native::macos::remove_metal_view(window);
                }
            }
            if raw.is_none() {
                SDL_SetNumberProperty(
                    props.id(),
                    SDL_PROP_RENDERER_CREATE_OUTPUT_COLORSPACE_NUMBER,
                    SDL_COLORSPACE_SRGB.0 as i64,
                );
                SDL_ClearError();
                raw = NonNull::new(SDL_CreateRendererWithProperties(props.id()));
            }
            let Some(raw) = raw else {
                let message = error();
                return Err(message);
            };
            drop(props);
            let p = SDL_GetRendererProperties(raw.as_ptr());
            let extended = SDL_GetNumberProperty(p, SDL_PROP_RENDERER_OUTPUT_COLORSPACE_NUMBER, 0)
                == SDL_COLORSPACE_SRGB_LINEAR.0 as i64;
            let name = Properties::const_from_ll(p)
                .get_string("SDL.renderer.name", "unknown")
                .unwrap_or_else(|_| "unknown".into());
            #[cfg(target_os = "macos")]
            if name == "metal" {
                crate::native::macos::configure_metal(window, extended);
            }
            SDL_SetRenderDrawBlendMode(raw.as_ptr(), SDL_BLENDMODE_BLEND);
            // One shared frame clock paces both windows. Two blocking presents
            // would halve the requested rate on some desktop drivers.
            SDL_SetRenderVSync(raw.as_ptr(), 0);
            Ok(Self {
                raw: Some(raw),
                extended,
                name,
            })
        }
    }
    #[cfg(target_os = "macos")]
    pub fn change_color_output(&mut self, window: &Window, extended: bool) -> Result<(), String> {
        self.destroy_native();
        // SDL keeps its view attached for reuse. A fresh view gives SDR its
        // own BGRA8 drawable pool after previously presenting FP16.
        if self.name == "metal" {
            crate::native::macos::remove_metal_view(window);
        }
        *self = Self::new(window, !extended)?;
        Ok(())
    }
    /// Write a renderer snapshot to BMP for headless smoke tests.
    /// The returned surface is always destroyed, including on write failures.
    pub fn save_bmp(&self, path: &std::path::Path) -> Result<(), String> {
        let (surface, ..) = OwnedSurface::readback(self, None)?;
        let name = CString::new(without_nuls(&path.to_string_lossy()).as_ref())
            .map_err(|error| error.to_string())?;
        // The owned surface and filename remain borrowed for the duration of
        // SDL's synchronous save. The native dispatcher keeps the FFI private.
        check(sdl_native(SdlNativeAction::SaveBmp(&surface, &name)).succeeded())
    }

    /// Probe one pixel on the software target to verify its channel precision.
    /// The display mode's pixel format can differ from the window's surface.
    pub fn software_output_is_rgb8(&self) -> bool {
        let pixel = SDL_Rect {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        };
        OwnedSurface::readback(self, Some(&pixel)).is_ok_and(|(_, _, format)| {
            matches!(
                format,
                SDL_PIXELFORMAT_XRGB8888
                    | SDL_PIXELFORMAT_RGBX8888
                    | SDL_PIXELFORMAT_XBGR8888
                    | SDL_PIXELFORMAT_BGRX8888
                    | SDL_PIXELFORMAT_ARGB8888
                    | SDL_PIXELFORMAT_RGBA8888
                    | SDL_PIXELFORMAT_ABGR8888
                    | SDL_PIXELFORMAT_BGRA8888
            )
        })
    }

    pub fn hdr(&self) -> (bool, f32) {
        self.query_color_property(RendererPropertyQuery::HdrState)
    }
    pub fn begin(&self, window: &Window, color: [f32; 4]) -> Result<([i32; 2], [f32; 2]), String> {
        let (pixels, scale) = window.render_size();
        self.set_render_scale(scale)?;
        self.try_set_clip_rect(None)?;
        self.clear(color)?;
        Ok((pixels, scale))
    }
    pub fn clear(&self, color: [f32; 4]) -> Result<(), String> {
        self.run_command(RenderCommand::Clear(color))
    }
    /// Borrow the entire render target for the duration of the draw.
    /// A caller cannot supply an arbitrary or previously destroyed pointer.
    pub fn with_target(
        &self,
        target: &InkTexture,
        draw: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        // The SDL command boundary copies the previous native target.
        // Draw and panic-safe restoration now happen entirely in safe Rust.
        let mut previous = None;
        self.run_command(RenderCommand::ReadTarget(&mut previous))?;
        let mut unwind_restore = RestoreOnDrop::new(|| {
            let _ = self.run_command(RenderCommand::SetTarget(RenderTarget::Previous(previous)));
        });
        self.run_command(RenderCommand::SetTarget(RenderTarget::Ink(target)))?;
        let result = draw();
        let restore = self.run_command(RenderCommand::SetTarget(RenderTarget::Previous(previous)));
        if restore.is_ok() {
            unwind_restore.disarm();
        }
        result.and(restore)
    }
    /// Query the renderer's SDR reference white, keeping SDL properties internal.
    pub fn sdr_white_point(&self) -> f32 {
        self.query_color_property(RendererPropertyQuery::SdrWhitePoint)
            .1
    }

    /// Clear a damaged rectangle without blending, restoring normal draw
    /// blending even if rendering the rectangle returns an error.
    pub fn clear_rect_transparent(&self, rect: &SDL_FRect) -> Result<(), String> {
        self.replace_rect(rect, [0.; 4])
    }

    pub fn replace_rect(&self, rect: &SDL_FRect, color: [f32; 4]) -> Result<(), String> {
        self.run_command(RenderCommand::ReplaceRect(rect, color))
    }

    pub fn set_render_scale(&self, scale: [f32; 2]) -> Result<(), String> {
        self.run_command(RenderCommand::Scale(scale))
    }

    /// Draw pixel-aligned cached content without a logical-coordinate round trip.
    pub fn with_pixel_scale(
        &self,
        previous: [f32; 2],
        draw: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        self.with_pixel_scale_and_clip(previous, None, draw)
    }

    /// Preserve a logical-space clip while compositing in device pixels.
    pub fn with_pixel_scale_and_clip(
        &self,
        previous: [f32; 2],
        clip: Option<&SDL_Rect>,
        draw: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        if previous == [1.; 2] {
            return draw();
        }
        self.set_render_scale([1.; 2])?;
        let restore = || {
            let clip_result = clip.map_or(Ok(()), |rect| self.try_set_clip_rect(Some(rect)));
            clip_result.and(self.set_render_scale(previous))
        };
        let mut unwind_restore = RestoreOnDrop::new(|| {
            let _ = restore();
        });
        if let Some(&rect) = clip {
            self.try_set_clip_rect(Some(&pixel_clip_rect(rect, previous)))?;
        }
        let result = draw();
        let restored = restore();
        if restored.is_ok() {
            unwind_restore.disarm();
        }
        result.and(restored)
    }

    /// Set a clip region and return failures (unlike the UI's best-effort clip).
    pub fn try_set_clip_rect(&self, clip: Option<&SDL_Rect>) -> Result<(), String> {
        self.run_command(RenderCommand::Clip(clip))
    }

    pub(super) fn set_viewport(&self, viewport: &SDL_Rect) -> Result<(), String> {
        self.run_command(RenderCommand::Viewport(viewport))
    }

    /// Temporarily replace SDL's color scale and restore it after drawing.
    pub fn with_absolute_color_scale(
        &self,
        scale: f32,
        draw: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        self.with_temporary_color_scale(scale, false, draw)
    }

    pub fn with_color_scale(
        &self,
        scale: f32,
        draw: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        if scale == 1. {
            return draw();
        }
        self.with_temporary_color_scale(scale, true, draw)
    }

    /// Single SDL FFI boundary for both relative and absolute color scaling;
    /// use the same read/set/restore sequence for either path.
    fn with_temporary_color_scale(
        &self,
        scale: f32,
        relative: bool,
        draw: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        // The renderer command adapter copies the native color-scale value.
        // The drawing callback and RAII restoration now run in safe Rust.
        let mut previous = 1.;
        self.run_command(RenderCommand::GetColorScale(&mut previous))?;
        let target = if relative { previous * scale } else { scale };
        self.run_command(RenderCommand::SetColorScale(target))?;
        let mut unwind_restore = RestoreOnDrop::new(|| {
            let _ = self.run_command(RenderCommand::SetColorScale(previous));
        });
        let result = draw();
        let restore = self.run_command(RenderCommand::SetColorScale(previous));
        if restore.is_ok() {
            unwind_restore.disarm();
        }
        result.and(restore)
    }

    pub fn flush(&self) -> Result<(), String> {
        self.run_command(RenderCommand::Flush)
    }

    pub fn geometry(
        &self,
        texture: GeometryTexture<'_>,
        vertices: &[SDL_Vertex],
        indices: &[u32],
    ) -> Result<(), String> {
        if self.raw.is_none() {
            return Err("Renderer has been destroyed".into());
        }
        if vertices.is_empty() || indices.is_empty() {
            return Ok(());
        }
        let vertex_count =
            i32::try_from(vertices.len()).map_err(|_| "SDL geometry vertex count exceeds i32")?;
        let index_count =
            i32::try_from(indices.len()).map_err(|_| "SDL geometry index count exceeds i32")?;
        if indices.iter().any(|&index| index >= vertex_count as u32) {
            return Err("SDL geometry index refers outside the vertex buffer".into());
        }
        // A closed command variant holds the live texture and both checked
        // input slices through SDL's synchronous native geometry submission.
        self.run_command(RenderCommand::Geometry(
            texture,
            vertices,
            indices,
            vertex_count,
            index_count,
        ))
    }
    pub fn present(&self) -> Result<(), String> {
        self.run_command(RenderCommand::Present)
    }
}

pub fn pixel_clip_rect(rect: SDL_Rect, [sx, sy]: [f32; 2]) -> SDL_Rect {
    // Match SDL's renderer view when it applies scale to the logical clip.
    SDL_Rect {
        x: (rect.x as f32 * sx).floor() as i32,
        y: (rect.y as f32 * sy).floor() as i32,
        w: (rect.w as f32 * sx).ceil() as i32,
        h: (rect.h as f32 * sy).ceil() as i32,
    }
}
impl Drop for Renderer {
    fn drop(&mut self) {
        self.destroy_native();
    }
}

/// The safe SDL surface transfers ownership to its software canvas.
#[cfg(test)]
pub struct TestSurface {
    surface: sdl3::surface::Surface<'static>,
    dimensions: [i32; 2],
}

#[cfg(test)]
pub struct TestRenderer {
    renderer: Renderer,
    canvas: sdl3::render::SurfaceCanvas<'static>,
}

#[cfg(test)]
impl Drop for TestRenderer {
    fn drop(&mut self) {
        // The test adapter only borrows the renderer. The canvas drops it.
        self.renderer.raw = None;
    }
}

#[cfg(test)]
impl std::ops::Deref for TestRenderer {
    type Target = Renderer;

    fn deref(&self) -> &Self::Target {
        &self.renderer
    }
}

#[cfg(test)]
impl TestSurface {
    pub fn new([width, height]: [i32; 2]) -> Result<Self, String> {
        if width <= 0 || height <= 0 {
            return Err("Test surface dimensions must be positive".into());
        }
        let surface = sdl3::surface::Surface::new(
            width as u32,
            height as u32,
            sdl3::pixels::PixelFormat::RGBA32,
        )
        .map_err(|error| error.to_string())?;
        Ok(Self {
            surface,
            dimensions: [width, height],
        })
    }

    pub fn software_renderer(self) -> Result<TestRenderer, String> {
        let mut canvas = self
            .surface
            .into_canvas()
            .map_err(|error| error.to_string())?;
        canvas.set_blend_mode(sdl3::render::BlendMode::Blend);
        let raw = NonNull::new(canvas.raw()).ok_or("Missing SDL software renderer")?;
        Ok(TestRenderer {
            renderer: Renderer {
                raw: Some(raw),
                extended: false,
                name: "software".into(),
            },
            canvas,
        })
    }

    pub fn size(&self) -> [i32; 2] {
        self.dimensions
    }
}

#[cfg(test)]
impl TestRenderer {
    fn readback(&self) -> Result<sdl3::surface::Surface<'static>, String> {
        use sdl3::pixels::PixelFormat;
        let surface = self
            .canvas
            .read_pixels(None)
            .map_err(|error| error.to_string())?;
        if surface.pixel_format_enum() == PixelFormat::RGBA32 {
            Ok(surface)
        } else {
            surface
                .convert_format(PixelFormat::RGBA32)
                .map_err(|error| error.to_string())
        }
    }

    pub fn pixel(&self, x: i32, y: i32) -> Result<[u8; 4], String> {
        let surface = self.readback()?;
        let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y)) else {
            return Err("Pixel is outside the test surface".into());
        };
        let (width, height) = surface.size();
        if x >= width || y >= height {
            return Err("Pixel is outside the test surface".into());
        }
        let offset = y as usize * surface.pitch() as usize + x as usize * 4;
        surface.with_lock(|pixels| {
            pixels
                .get(offset..offset + 4)
                .and_then(|pixel| pixel.try_into().ok())
                .ok_or_else(|| "Incomplete SDL pixel readback".into())
        })
    }

    pub fn pixels(&self) -> Result<Vec<[u8; 4]>, String> {
        let surface = self.readback()?;
        let (width, height) = surface.size();
        let pitch = surface.pitch() as usize;
        let row_bytes = width as usize * 4;
        surface.with_lock(|pixels| {
            if pitch == 0 || row_bytes > pitch || pixels.len() / pitch < height as usize {
                return Err("Incomplete SDL pixel readback".into());
            }
            let mut result = Vec::with_capacity(width as usize * height as usize);
            for row in pixels.chunks_exact(pitch).take(height as usize) {
                result.extend_from_slice(row[..row_bytes].as_chunks::<4>().0);
            }
            Ok(result)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_latest_crosshair_clears_the_cocoa_overlay() {
        let mut state = CrosshairActivation::default();
        let original = state.install();
        let replacement = state.install();
        assert!(!state.release(original));
        assert!(state.release(replacement));
        assert!(!state.release(replacement));
        let next = state.install();
        assert!(!state.release(original));
        assert!(state.release(next));
    }

    #[test]
    fn toolbar_mask_preserves_transparent_and_antialiased_corners() -> Result<(), String> {
        let surface = toolbar_mask_surface([8, 8], 3)?;
        let pitch = surface.pitch() as usize;
        surface.with_lock(|pixels| {
            let row = |y| &pixels[y * pitch..y * pitch + 32];
            let alpha = row(0)
                .as_chunks::<4>()
                .0
                .iter()
                .map(|pixel| pixel[0])
                .collect::<Vec<_>>();
            assert_eq!(alpha, [0, 168, 255, 255, 255, 255, 168, 0]);
            assert_eq!(row(0), row(7));
            assert_eq!(&row(0)[0..8], &[0, 0, 0, 0, 168, 255, 255, 255]);
            assert!(row(3).iter().all(|&channel| channel == 255));
        });
        assert!(toolbar_mask_surface([1, 8], 3).is_err());
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn canvas_mask_leaves_a_clipped_controller_cutout_transparent() -> Result<(), String> {
        let size = [5, 4];
        let surface = canvas_mask_surface(
            size,
            crate::controller::Rect {
                x: -1,
                y: 1,
                w: 3,
                h: 2,
            },
        )?;
        let pitch = surface.pitch() as usize;
        surface.with_lock(|pixels| {
            for (y, row) in pixels.chunks_exact(pitch).enumerate() {
                for (x, pixel) in row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .take(size[0] as usize)
                    .enumerate()
                {
                    let expected = if x < 2 && (1..=2).contains(&y) {
                        0
                    } else {
                        255
                    };
                    assert_eq!(*pixel, [expected; 4]);
                }
            }
        });
        Ok(())
    }

    #[test]
    fn toolbar_grip_excludes_buttons_and_the_expanded_panel() {
        for scale in [1., 1.25, 1.5, 2.] {
            let width = (crate::toolbar::WIDTH * scale).ceil() as i32;
            let height = (crate::toolbar::GRIP_HEIGHT * scale).ceil() as i32;
            assert!(toolbar_grip_contains(0, 0, scale));
            assert!(toolbar_grip_contains(width - 1, height - 1, scale));
            assert!(!toolbar_grip_contains(width, 0, scale));
            assert!(!toolbar_grip_contains(0, height, scale));
            assert!(!toolbar_grip_contains(-1, 0, scale));
            assert!(!toolbar_grip_contains(0, -1, scale));
        }
    }

    #[test]
    fn destroyed_renderer_is_idempotent_and_rejects_commands() {
        let mut renderer = Renderer {
            raw: None,
            extended: false,
            name: String::new(),
        };
        renderer.destroy_native();
        renderer.destroy_native();
        assert_eq!(renderer.hdr(), (false, 1.));
        assert!(renderer.clear([0.; 4]).is_err());
        assert!(renderer.flush().is_err());
        assert!(renderer.present().is_err());
    }

    #[test]
    fn native_strings_strip_embedded_nuls() {
        assert_eq!(without_nuls("OverInk"), "OverInk");
        assert_eq!(without_nuls("Over\0Ink\0"), "OverInk");
        assert_eq!(without_nuls("\0"), "");
    }

    #[test]
    fn rejects_invalid_native_array_counts() {
        assert_eq!(bounded_sdl_count(0, 256), Some(0));
        assert_eq!(bounded_sdl_count(1, 256), Some(1));
        assert_eq!(bounded_sdl_count(256, 256), Some(256));
        assert_eq!(bounded_sdl_count(-1, 256), None);
        assert_eq!(bounded_sdl_count(257, 256), None);
        assert_eq!(bounded_sdl_count(i32::MAX, 256), None);
    }

    #[test]
    fn snapshot_upload_rejects_invalid_ranges_and_draws_rows_in_order() -> Result<(), String> {
        let renderer = TestSurface::new([2, 3])?.software_renderer()?;
        let texture = SnapshotTexture::new(&renderer, [2, 3], false)?;
        assert!(texture.update_rows(0, &[]).is_err());
        assert!(texture.update_rows(1, &[0; 7]).is_err());
        assert!(texture.update_rows(2, &[0; 16]).is_err());
        assert!(texture.update_rows(usize::MAX, &[0; 8]).is_err());
        texture.update_rows(0, &[21, 35, 53, 255].repeat(2))?;
        texture.update_rows(1, &[38, 61, 80, 255].repeat(4))?;
        texture.draw(
            &renderer,
            &SDL_FRect {
                x: 0.,
                y: 0.,
                w: 2.,
                h: 3.,
            },
        )?;
        assert_eq!(renderer.pixel(1, 0)?, [21, 35, 53, 255]);
        assert_eq!(renderer.pixel(0, 2)?, [38, 61, 80, 255]);
        Ok(())
    }

    #[test]
    fn gui_upload_rejects_invalid_full_and_partial_regions() {
        let texture = [64, 32];
        assert!(gui_upload_valid(texture, texture, None));
        assert!(!gui_upload_valid(texture, [32, 32], None));

        let valid = SDL_Rect {
            x: 56,
            y: 28,
            w: 8,
            h: 4,
        };
        assert!(gui_upload_valid(texture, [8, 4], Some(&valid)));
        assert!(!gui_upload_valid(texture, [8, 5], Some(&valid)));

        let outside = SDL_Rect { x: 57, ..valid };
        assert!(!gui_upload_valid(texture, [8, 4], Some(&outside)));
        let negative = SDL_Rect { x: -1, ..valid };
        assert!(!gui_upload_valid(texture, [8, 4], Some(&negative)));
        let overflowing = SDL_Rect {
            x: i32::MAX,
            ..valid
        };
        assert!(!gui_upload_valid(texture, [8, 4], Some(&overflowing)));
    }

    #[test]
    fn restore_guard_runs_on_unwind_and_disarms_on_success() {
        use std::cell::Cell;
        use std::panic::{AssertUnwindSafe, catch_unwind};

        let calls = Cell::new(0);
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _restore = RestoreOnDrop::new(|| calls.set(calls.get() + 1));
            panic!("simulated rendering callback failure");
        }));
        assert!(result.is_err());
        assert_eq!(calls.get(), 1);

        {
            let mut restore = RestoreOnDrop::new(|| calls.set(calls.get() + 1));
            restore.disarm();
        }
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn tagged_event_accessors_reject_other_union_members() {
        let mut event = SdlEvent::default();
        event.raw.r#type = SDL_EVENT_MOUSE_MOTION.0;
        assert!(mouse_motion_event(&event).is_some());
        assert!(mouse_button_event(&event).is_none());
        assert!(pen_touch_event(&event).is_none());
        assert!(pen_motion_event(&event).is_none());
        assert!(pen_proximity_event(&event).is_none());
        assert!(key_event(&event).is_none());

        event.raw.r#type = SDL_EVENT_PEN_MOTION.0;
        assert!(pen_motion_event(&event).is_some());
        assert!(mouse_motion_event(&event).is_none());

        event.raw.r#type = SDL_EVENT_KEY_DOWN.0;
        assert!(key_event(&event).is_some());
        assert!(pen_motion_event(&event).is_none());
    }

    #[test]
    fn null_text_event_semantics_remain_distinct() -> Result<(), &'static str> {
        let mut event = SdlEvent::default();
        event.raw.r#type = SDL_EVENT_TEXT_EDITING.0;
        event.text = event.copy_received_text();
        let edit = text_editing_data(&event, SDL_WindowID(0))
            .ok_or("SDL text editing event should have a payload")?;
        assert!(edit.text.is_empty());
        assert_eq!(edit.start, 0);
        assert_eq!(edit.length, 0);

        event.raw.r#type = SDL_EVENT_TEXT_INPUT.0;
        event.text = event.copy_received_text();
        assert!(text_input_data(&event, SDL_WindowID(0)).is_none());
        assert!(text_editing_data(&event, SDL_WindowID(0)).is_none());
        Ok(())
    }

    #[test]
    fn event_window_rejects_a_mismatched_union_tag() {
        let mut event = SdlEvent::default();
        event.raw.r#type = SDL_EVENT_MOUSE_MOTION.0;
        assert!(event_window(&event, SDL_EVENT_KEY_DOWN).is_none());
        assert!(event_window(&event, SDL_EVENT_TEXT_EDITING).is_none());
    }

    #[test]
    fn x11_is_default_and_wayland_is_opt_in() {
        assert_eq!(startup_driver(false, false, true), Some("wayland"));
        assert_eq!(startup_driver(true, false, true), Some("x11"));
        assert_eq!(startup_driver(true, true, true), Some("dummy"));
        assert_eq!(startup_driver(true, false, false), Some("x11"));
        assert_eq!(
            startup_driver(false, false, false),
            if cfg!(any(target_os = "linux", target_os = "freebsd")) {
                Some("x11")
            } else {
                None
            }
        );
    }
}
