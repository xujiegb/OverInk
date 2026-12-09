#![forbid(unsafe_code)]

mod damage;

use super::{
    App, Options,
    ink::{Ink, PaintScope},
    screenshot::SoftwareSelection,
};
use crate::{
    appearance::{Text, text},
    background::{self, Background, SnapshotMode},
    controller::{Guard, Rect},
    display::Display,
    gui::{self, Gui},
    icc::ColorManager,
    model::TextBox,
    native::{self, Passthrough},
    sdl::*,
};
use std::{
    collections::BTreeSet,
    sync::{Arc, Weak},
    time::{Duration, Instant},
};

/// Only measured when OVERINK_PROFILE is set. Separates layout, geometry
/// upload and Metal present from the ink compositor without per-frame logging.
#[derive(Default)]
pub(super) struct CanvasPaintTimings {
    pub ink: Duration,
    pub text_ui: Duration,
    pub text_geometry: Duration,
    pub static_text: Duration,
    pub present: Duration,
}

pub(super) struct PaintFlags {
    pub picker_choosing: bool,
    pub keep_editor_open: bool,
}

/// A redraw is not necessarily a document change. Pointer hover, native
/// surface changes and committed ink/text invalidate different GPU resources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DirtyReason {
    Overlay,
    Content,
    Surface,
}

// The old ink layer is already retained by Ink. Committed text gets a
// separate transparent GPU texture; live editors, menus, IME and OSK remain
// immediate-mode and are composited on top. The GUI owns its glyph atlas.
// Full-screen text targets waste tens of MiB for a few labels. Keep only
// the text's clipped pixel bounds, capped to 8 MiB per visible canvas.
const LARGE_SOFTWARE_SURFACE_BYTES: usize = 128 * 1024 * 1024;
const MAX_STATIC_TEXT_TEXTURE_BYTES: usize = 8 * 1024 * 1024;
const MAX_STATIC_TEXT_REGIONS: usize = 16;
const STATIC_TEXT_ATLAS_IDLE: Duration = Duration::from_secs(15);

/// Group overlapping, pixel-aligned labels while keeping empty space out
/// of the retained textures.
fn static_text_regions(
    rects: impl Iterator<Item = egui::Rect>,
    logical: [f32; 2],
    pixels: [i32; 2],
    bytes_per_pixel: usize,
) -> Vec<[i32; 4]> {
    if logical.iter().any(|v| !v.is_finite() || *v <= 0.) || pixels.iter().any(|v| *v <= 0) {
        return Vec::new();
    }
    let frame = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::from(logical));
    let [sx, sy] = [pixels[0] as f32 / logical[0], pixels[1] as f32 / logical[1]];
    let mut regions: Vec<[i32; 4]> = Vec::new();
    for rect in rects
        .map(|rect| rect.intersect(frame))
        .filter(|rect| rect.is_positive())
    {
        let x = (rect.min.x * sx).floor() as i32;
        let y = (rect.min.y * sy).floor() as i32;
        let right = ((rect.max.x * sx).ceil() as i32).min(pixels[0]);
        let bottom = ((rect.max.y * sy).ceil() as i32).min(pixels[1]);
        if right <= x || bottom <= y {
            continue;
        }
        let mut region = [x, y, right - x, bottom - y];
        // Composite intersecting labels together in their original order.
        while let Some(index) = regions
            .iter()
            .position(|&other| regions_touch(region, other))
        {
            region = region_union(region, regions.swap_remove(index));
        }
        regions.push(region);
    }

    let bytes = |[_, _, w, h]: [i32; 4]| {
        (w as usize)
            .saturating_mul(h as usize)
            .saturating_mul(bytes_per_pixel)
    };
    if regions.len() <= MAX_STATIC_TEXT_REGIONS
        && regions
            .iter()
            .fold(0usize, |sum, &region| sum.saturating_add(bytes(region)))
            <= MAX_STATIC_TEXT_TEXTURE_BYTES
    {
        return regions;
    }
    regions
        .into_iter()
        .reduce(region_union)
        .filter(|&region| bytes(region) <= MAX_STATIC_TEXT_TEXTURE_BYTES)
        .into_iter()
        .collect()
}

fn regions_touch([x, y, w, h]: [i32; 4], [a, b, c, d]: [i32; 4]) -> bool {
    x <= a + c && a <= x + w && y <= b + d && b <= y + h
}

fn region_union([x, y, w, h]: [i32; 4], [a, b, c, d]: [i32; 4]) -> [i32; 4] {
    let left = x.min(a);
    let top = y.min(b);
    [
        left,
        top,
        (x + w).max(a + c) - left,
        (y + h).max(b + d) - top,
    ]
}

#[derive(Clone, Copy, PartialEq)]
struct StaticTextKey {
    full_pixels: [i32; 2],
    logical_size: [f32; 2],
    format: SDL_PixelFormat,
    text_revision: u64,
    selected: Option<usize>,
    style: (u64, u64),
    theme: egui::Theme,
}

impl StaticTextKey {
    fn same_raster(self, next: Self) -> bool {
        Self {
            text_revision: next.text_revision,
            selected: next.selected,
            ..self
        } == next
    }
}

struct StaticTextLayer {
    gui: Option<Gui>,
    built_at: Instant,
    tiles: Vec<StaticTextTile>,
}

struct StaticTextTile {
    texture: InkTexture,
    pixels: [i32; 4],
    destination: egui::Rect,
    items: Box<[Weak<TextBox>]>,
}

impl StaticTextTile {
    fn matches_items<'a>(&self, items: impl Iterator<Item = &'a Arc<TextBox>>) -> bool {
        let mut previous = self.items.iter();
        items.into_iter().all(|item| {
            previous
                .next()
                .and_then(Weak::upgrade)
                .is_some_and(|old| Arc::ptr_eq(&old, item))
        }) && previous.next().is_none()
    }
}

#[derive(Default)]
pub(super) enum StaticTextPaint {
    #[default]
    Uncached,
    Cached,
    Partial(Vec<egui::Rect>),
}

impl StaticTextPaint {
    pub fn contains(&self, rect: egui::Rect) -> bool {
        match self {
            Self::Uncached => false,
            Self::Cached => true,
            Self::Partial(drawn) => drawn
                .iter()
                .any(|region| region.intersect(rect).is_positive()),
        }
    }
}

// Cache unavailable work areas too: native Wayland and some window managers
// cannot expose global usable bounds. Only an explicit invalidation may retry.
#[derive(Default)]
enum KeyboardWorkArea {
    #[default]
    Unqueried,
    Unavailable,
    Available(egui::Rect),
}

impl KeyboardWorkArea {
    fn resolve(
        &mut self,
        visible: bool,
        query: impl FnOnce() -> Option<egui::Rect>,
    ) -> Option<egui::Rect> {
        if !visible {
            self.invalidate();
            return None;
        }
        if matches!(self, Self::Unqueried) {
            *self = query().map_or(Self::Unavailable, Self::Available);
        }
        match self {
            Self::Available(area) => Some(*area),
            Self::Unqueried | Self::Unavailable => None,
        }
    }

    fn invalidate(&mut self) -> bool {
        !matches!(std::mem::take(self), Self::Unqueried)
    }
}

pub(super) struct Canvas {
    // SDL destroys textures with their renderer, and renderers with their window.
    pub background: Background,
    ink: Ink,
    damage: Option<damage::DamageLayer>,
    text: Option<Gui>,
    text_style: Option<(u64, u64)>,
    static_text: Option<StaticTextLayer>,
    static_text_key: Option<StaticTextKey>,
    pub text_repaint_at: Option<Instant>,
    keyboard_work_area: KeyboardWorkArea,
    pub render: Renderer,
    force_sdr: bool,
    native: Passthrough,
    // Must drop before the SDL window; AppKit owns this view-attached monitor.
    #[cfg(target_os = "macos")]
    _direct_touch: Option<crate::native::macos::DirectTouchMonitor>,
    pub window: Window,
    pub color: ColorManager,
    guard: Guard,
    pub output: Option<u32>,
    bounds: Option<[i32; 4]>,
    pub protected: Option<Rect>,
    pub visible: bool,
    dirty: bool,
    pub guard_dirty: bool,
    animation: bool,
    mouse: bool,
    #[cfg(target_os = "macos")]
    extended_unavailable: bool,
}

fn large_surface(window: &Window) -> bool {
    super::ink::layer_bytes(window.pixel_size(), SDL_PIXELFORMAT_RGBA32)
        >= LARGE_SOFTWARE_SURFACE_BYTES
}

impl Canvas {
    pub fn new(
        window: Window,
        display: Option<&Display>,
        options: &Options,
    ) -> Result<Self, String> {
        if let Some(display) = display.filter(|_| !options.smoke)
            && let Err(error) = window.place_on_display(display.id, true)
            && driver() != "wayland"
        {
            return Err(format!("Positioning the drawing canvas failed ({error})"));
        }
        let force_sdr = options.sdr || cfg!(target_os = "macos");
        let render = if large_surface(&window) {
            Renderer::default()
        } else {
            Renderer::new(&window, force_sdr)?
        };
        let native = Passthrough::new(&window);
        #[cfg(target_os = "macos")]
        let direct_touch = if options.smoke {
            None
        } else {
            match crate::native::macos::DirectTouchMonitor::install(&window) {
                Ok(monitor) => monitor,
                Err(error) => {
                    eprintln!("OverInk: {error}");
                    None
                }
            }
        };
        let mut color = ColorManager::default();
        color.refresh(&window, render.extended);
        Ok(Self {
            background: Background::default(),
            ink: Ink::default(),
            damage: None,
            text: None,
            text_style: None,
            static_text: None,
            static_text_key: None,
            text_repaint_at: None,
            keyboard_work_area: KeyboardWorkArea::default(),
            render,
            force_sdr,
            native,
            #[cfg(target_os = "macos")]
            _direct_touch: direct_touch,
            window,
            color,
            guard: Guard::default(),
            output: display.map(|d| d.id),
            bounds: display.map(|d| d.bounds),
            protected: None,
            visible: false,
            dirty: true,
            guard_dirty: true,
            animation: false,
            mouse: false,
            #[cfg(target_os = "macos")]
            extended_unavailable: false,
        })
    }

    pub fn animating(&self) -> bool {
        self.visible && self.animation
    }

    pub fn trim_idle_gpu_cache(&mut self, now: Instant) -> Option<Instant> {
        let ink = self.ink.release_idle_layer(now);
        let atlas = self
            .static_text
            .as_mut()
            .filter(|layer| layer.gui.is_some())
            .and_then(|layer| {
                let deadline = layer.built_at + STATIC_TEXT_ATLAS_IDLE;
                if now < deadline {
                    return Some(deadline);
                }
                // The baked textures still contain the labels. Rasterizing the
                // next edit can recreate the CPU and SDL glyph atlases on demand.
                layer.gui = None;
                None
            });
        ink.into_iter().chain(atlas).min()
    }

    pub fn invalidate(&mut self, reason: DirtyReason) {
        self.dirty = true;
        if reason == DirtyReason::Surface {
            self.damage = None;
            self.static_text = None;
            self.static_text_key = None;
        }
    }

    pub fn invalidate_if(&mut self, changed: bool, reason: DirtyReason) {
        if changed {
            self.invalidate(reason);
        }
    }

    fn attach(&mut self, display: Option<&Display>, toolbar: &Window) -> Result<(), String> {
        let output = display.map(|d| d.id);
        let bounds = display.map(|d| d.bounds);
        if self.output == output
            && self.bounds == bounds
            && (output.is_none() || driver() == "wayland" || self.on_output(false))
        {
            return Ok(());
        }
        if let Some(display) = display {
            if driver() != "wayland" || self.output.is_none() {
                self.show(toolbar, false)?;
                self.window.place_on_display(display.id, true)?;
            }
        } else {
            self.show(toolbar, false)?;
            self.background.live();
        }
        self.output = output;
        self.bounds = bounds;
        self.suspend_text_input();
        self.ink.invalidate_layer();
        self.surface_changed();
        self.guard_dirty = true;
        Ok(())
    }

    pub fn can_hide_empty_canvas(&self, app: &App) -> bool {
        !app.multi
            && !app.picking
            && !app.screenshot.active()
            && app.history.active.is_none()
            && app.history.strokes().is_empty()
            && app.history.text_boxes().is_empty()
            && app.input.laser.is_empty()
            && !app.input.text.editing()
            && !app.has_contacts()
            && (self.render.name.is_empty() || self.render.name == "software")
            && large_surface(&self.window)
    }

    pub fn show(&mut self, toolbar: &Window, visible: bool) -> Result<(), String> {
        if visible && !self.render.is_allocated() {
            self.render = if self.render.name == "software" {
                Renderer::software(&self.window)?
            } else {
                Renderer::new(&self.window, self.force_sdr)?
            };
            self.color.refresh(&self.window, self.render.extended);
        }
        if self.visible != visible {
            native::show_canvas(&self.window, toolbar, visible).map_err(|error| {
                format!(
                    "Updating canvas visibility on {} failed ({error})",
                    driver()
                )
            })?;
            self.visible = visible;
            self.guard_dirty = true;
            self.invalidate(DirtyReason::Surface);
            self.native.invalidate();
            if !visible {
                self.animation = false;
                self.ink.reset_textures();
                self.background.invalidate_texture();
                self.suspend_text_input();
            }
            if visible {
                if let Some(id) = self.output
                    && let Some([x, y, w, h]) = self.bounds
                    && driver() != "wayland"
                    && (self.window.position().ok() != Some([x, y])
                        || self.window.size() != [w as f32, h as f32])
                {
                    self.window.place_on_display(id, true).map_err(|error| {
                        format!("Positioning the drawing canvas failed ({error})")
                    })?;
                }
                self.window.set_always_on_top(true);
                self.keep_toolbar_above(toolbar);
            }
        }
        if !visible
            && self.render.name == "software"
            && self.render.is_allocated()
            && large_surface(&self.window)
        {
            // SDL's software renderer owns its window framebuffer. Drop
            // renderer-backed textures first, then reclaim the framebuffer.
            self.renderer_reset();
            self.render.destroy_native();
        }
        Ok(())
    }

    pub fn on_output(&self, smoke: bool) -> bool {
        smoke || self.output.is_some() && self.window.display_id() == self.output
    }

    pub fn set_page_geometry(&self, app: &mut App) {
        app.input.protected = self.protected;
        app.input.canvas_units = gui::window_units(&self.window);
    }

    pub fn keep_toolbar_above(&mut self, toolbar: &Window) {
        if toolbar.hidden() {
            return;
        }
        if self.output == toolbar.display_id() || driver() == "wayland" {
            native::keep_controller_above(&self.window, toolbar, &mut self.native);
        }
    }

    pub fn surface_changed(&mut self) {
        self.keyboard_work_area.invalidate();
        self.color.refresh(&self.window, self.render.extended);
        self.background.invalidate_texture();
        self.invalidate(DirtyReason::Surface);
    }

    pub fn renderer_reset(&mut self) {
        self.damage = None;
        // Release live SDL texture objects before rebuilding their contents
        // or destroying the old renderer.
        self.ink.reset_textures();
        self.suspend_text_input();
        // Dropping the old text GUI releases its SDL texture handles.
        self.text = None;
        self.text_style = None;
        self.background.invalidate_texture();
        self.invalidate(DirtyReason::Surface);
    }

    pub fn suspend_text_input(&mut self) {
        if let Some(gui) = &mut self.text {
            gui.suspend_input(&self.window);
        }
        self.text_repaint_at = None;
    }

    pub fn has_text_touch(&self, key: crate::touch::TouchKey) -> bool {
        self.text.as_ref().is_some_and(|gui| gui.has_touch(key))
    }

    pub fn cancel_text_touches(&mut self, app: &mut App) -> bool {
        self.text
            .as_mut()
            .is_some_and(|gui| app.cancel_text_touches(gui))
    }

    pub fn cancel_text_pen(&mut self, app: &mut App, id: SDL_PenID) -> bool {
        if self.text.as_mut().is_some_and(|gui| gui.cancel_pen(id)) {
            app.input.text.cancel_press();
            true
        } else {
            false
        }
    }

    pub fn text_event(&mut self, app: &mut App, event: &SDL_Event) -> bool {
        let ty = event_type(event);
        let editing = app.input.text.editing();
        if !editing
            && matches!(
                ty,
                SDL_EVENT_KEY_DOWN
                    | SDL_EVENT_KEY_UP
                    | SDL_EVENT_TEXT_INPUT
                    | SDL_EVENT_TEXT_EDITING
            )
        {
            return false;
        }
        if ty == SDL_EVENT_FINGER_DOWN
            && (!app.touch_enabled || !app.input.pen_proximity.is_empty())
        {
            return false;
        }
        let gui = self.text.get_or_insert_with(Gui::new);
        let changed = app.text_event(gui, event, self.window.id, self.window.size());
        if !editing && app.input.text.editing() {
            self.activate_text_editor();
        } else if editing
            && matches!(
                ty,
                SDL_EVENT_WINDOW_FOCUS_GAINED | SDL_EVENT_WINDOW_FOCUS_LOST
            )
        {
            // Windows TabTip and macOS Keyboard Viewer are separate processes:
            // their activation can temporarily change SDL_WINDOW_INPUT_FOCUS.
            // Do not send SDL_StopTextInput on their FocusLost event. That
            // destroys the IME context and immediately collapses TabTip.
            if self.window.input_focused() || !app.input.text.screen_keyboard_session() {
                gui.sync_text_input(&self.window, self.window.input_focused());
            }
        }
        changed
    }

    /// Pending egui input must be replayed before any stable-hover short circuit.
    /// Otherwise the final cursor coordinate in a rapid motion batch can be lost.
    pub fn pending_screenshot_input(&self) -> bool {
        self.text
            .as_ref()
            .is_some_and(|gui| !gui.raw.events.is_empty())
    }

    pub fn screenshot_event(&mut self, event: &SDL_Event) -> bool {
        let gui = self.text.get_or_insert_with(Gui::new);
        // Adjacent mouse motions can replace the final egui event without
        // increasing the queue length. A new screenshot hover still requires
        // a frame even when the event count stays unchanged.
        let before = gui.raw.events.len();
        let previous_pos = gui.raw.events.last().and_then(|event| match event {
            egui::Event::PointerMoved(pos) => Some(*pos),
            _ => None,
        });
        gui.event(event, self.window.id, self.window.size());
        screenshot_input_changed(
            before,
            previous_pos,
            &gui.raw.events,
            event_type(event) == SDL_EVENT_MOUSE_MOTION,
        )
    }

    pub fn activate_text_editor(&mut self) {
        self.text.get_or_insert_with(Gui::new).clear_events();
        self.focus_text_editor();
    }

    pub fn focus_text_editor(&mut self) {
        if !self.window.input_focused() {
            self.window.focus_keyboard();
        }
        self.text
            .get_or_insert_with(Gui::new)
            .sync_text_input(&self.window, true);
        self.invalidate(DirtyReason::Overlay);
    }

    pub(super) fn queue_text_input(&mut self, text: String) {
        self.text
            .get_or_insert_with(Gui::new)
            .queue_text_input(text, 0);
    }

    pub fn flush_text_events(&mut self, app: &mut App, theme: egui::Theme) -> Result<(), String> {
        if app.input.text.editing()
            && self
                .text
                .as_ref()
                .is_some_and(|gui| !gui.raw.events.is_empty())
            && let Some(mut output) = self.text_frame(app, theme, true, &StaticTextPaint::Uncached)
        {
            // Apply input and upload texture deltas before a toolbar action changes the draft.
            // The next canvas frame will paint the resulting document.
            output.shapes.clear();
            if let Some(gui) = self.text.as_mut() {
                gui.paint(&self.render, &self.window, &self.color, output)?;
                self.invalidate(DirtyReason::Overlay);
            }
        }
        Ok(())
    }

    pub fn finish_text_editor(&mut self, app: &mut App, theme: egui::Theme) -> Result<(), String> {
        self.flush_text_events(app, theme)?;
        app.input.text.finish(&mut app.history);
        self.suspend_text_input();
        self.invalidate(DirtyReason::Content);
        Ok(())
    }

    pub fn ink_texture_bytes(&self) -> usize {
        self.ink.cached_bytes() + self.damage.as_ref().map_or(0, damage::DamageLayer::bytes)
    }

    pub fn update_guard(&mut self, toolbar: &Window, mouse: bool) -> Result<(), String> {
        if self.guard_dirty || self.mouse != mouse {
            let (protected, shape_changed) =
                self.guard
                    .update(&self.window, toolbar, mouse, self.render.name != "software")?;
            if self.guard_dirty || shape_changed {
                self.native.invalidate();
            }
            self.invalidate_if(
                self.protected != protected || shape_changed || self.mouse != mouse,
                DirtyReason::Overlay,
            );
            self.protected = protected;
            self.guard_dirty = false;
            self.mouse = mouse;
        }
        Ok(())
    }

    pub fn apply_input(&mut self, mouse: bool) -> Result<(), String> {
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        let result = self.native.set_guarded(&self.window, mouse, self.protected);
        #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
        let result = self.native.set(&self.window, mouse);
        result
    }

    pub fn snapshot_mode(&self, video: &str, xwayland: bool, _force_sdr: bool) -> SnapshotMode {
        let extended = self.render.extended;
        #[cfg(target_os = "macos")]
        let extended = extended || (!_force_sdr && !self.extended_unavailable);
        // An explicit --sdr request is also an opt-in to SDR desktop capture
        // on HDR Windows monitors, where a transparent SDL swap chain cannot
        // preserve the FP16 scRGB output. Do not silently discard HDR otherwise.
        let hdr = self.window.hdr_enabled() && !_force_sdr;
        background::snapshot_mode(hdr, extended, video, xwayland)
    }

    pub fn update_background(
        &mut self,
        displays: &[Display],
        connected: &BTreeSet<u32>,
        mode: SnapshotMode,
        drawing: bool,
    ) -> Result<(), Text> {
        let display = displays.iter().find(|d| Some(d.id) == self.output);
        self.background.display(display, connected, mode, drawing)
    }

    /// Rebuild committed text only when its document, font, color or surface
    /// changes. Unlike the interactive egui context this one never receives
    /// pointer events, so hovering a keyboard does not re-tessellate labels.
    /// If an SDL backend cannot create a target, preserve the original path.
    fn paint_static_text(
        &mut self,
        app: &App,
        theme: egui::Theme,
        scale: [f32; 2],
    ) -> StaticTextPaint {
        let interactive =
            !app.screenshot.active() && !app.picking && app.tool.is_text() && !app.pass;
        let selected = if interactive {
            app.input.text.selected
        } else {
            None
        };
        if app.history.text_boxes().len() <= usize::from(selected.is_some()) {
            self.static_text = None;
            self.static_text_key = None;
            return StaticTextPaint::Uncached;
        }
        let key = StaticTextKey {
            full_pixels: self.window.pixel_size(),
            logical_size: self.window.size(),
            format: if self.render.extended {
                SDL_PIXELFORMAT_RGBA64_FLOAT
            } else {
                SDL_PIXELFORMAT_RGBA32
            },
            text_revision: app.history.text_revision(),
            selected,
            style: (app.text_fonts.revision, self.color.revision),
            theme,
        };
        let previous = self.static_text_key.replace(key);
        if previous == Some(key) {
            // Also remember when there was no visible or affordable texture.
            return self.draw_static_text(scale);
        }
        let previous_layer = self.static_text.take();
        let regions = static_text_regions(
            app.history
                .text_boxes()
                .iter()
                .enumerate()
                .filter(|(index, _)| Some(*index) != selected)
                .map(|(_, item)| item.text_rect()),
            key.logical_size,
            key.full_pixels,
            if self.render.extended { 8 } else { 4 },
        );
        if regions.is_empty() {
            return StaticTextPaint::Uncached;
        }

        let mut built_at = previous_layer
            .as_ref()
            .map_or_else(Instant::now, |layer| layer.built_at);
        let can_reuse = previous.is_some_and(|old| old.same_raster(key));
        let (mut gui, mut old_tiles) = match previous_layer.zip(previous) {
            Some((layer, previous)) if previous.style.1 == key.style.1 => {
                if previous.style.0 != key.style.0
                    && let Some(gui) = &layer.gui
                {
                    gui.ctx.set_fonts(app.text_fonts.definitions());
                }
                let tiles = if previous.format == key.format {
                    layer.tiles
                } else {
                    Vec::new()
                };
                (layer.gui, tiles)
            }
            _ => (None, Vec::new()),
        };
        let dx = key.logical_size[0] / key.full_pixels[0] as f32;
        let dy = key.logical_size[1] / key.full_pixels[1] as f32;
        old_tiles.retain(|tile| {
            let [w, h] = tile.texture.dimensions();
            regions
                .iter()
                .any(|&[_, _, width, height]| [w, h] == [width, height])
        });
        let mut tiles = Vec::with_capacity(regions.len());
        for (index, &region @ [x, y, width, height]) in regions.iter().enumerate() {
            let size = [width, height];
            let destination = egui::Rect::from_min_max(
                egui::pos2(x as f32 * dx, y as f32 * dy),
                egui::pos2((x + width) as f32 * dx, (y + height) as f32 * dy),
            );
            let existing = old_tiles.iter().position(|tile| tile.pixels == region);
            // Weak references identify immutable labels without keeping an
            // edited or removed text string alive just for the texture cache.
            if can_reuse
                && let Some(existing) = existing
                && old_tiles[existing].matches_items(app.static_text_items(selected, destination))
            {
                tiles.push(old_tiles.swap_remove(existing));
                continue;
            }
            let reusable = existing.or_else(|| {
                old_tiles.iter().position(|tile| {
                    tile.texture.dimensions() == size
                        && (!can_reuse || !regions[index + 1..].contains(&tile.pixels))
                })
            });
            let texture = if let Some(old) = reusable {
                old_tiles.swap_remove(old).texture
            } else {
                let Ok(texture) = InkTexture::with_format(
                    &self.render,
                    size,
                    SDL_TEXTUREACCESS_TARGET,
                    SDL_BLENDMODE_BLEND_PREMULTIPLIED,
                    key.format,
                ) else {
                    return StaticTextPaint::Uncached;
                };
                texture
            };
            let gui = gui.get_or_insert_with(|| Gui::with_fonts(app.text_fonts.definitions()));
            if gui.ctx.theme() != theme {
                gui.ctx.set_theme(theme);
            }
            let paint = self.render.with_target(&texture, || {
                self.render.try_set_clip_rect(None)?;
                self.render.clear([0.; 4])?;
                let input = gui.canvas_input(&self.window);
                let output = gui
                    .ctx
                    .run_ui(input, |ui| app.static_text_ui(ui, selected, destination));
                gui.paint_region(
                    &self.render,
                    &self.window,
                    &self.color,
                    output,
                    Some(region),
                )
            });
            if paint.is_err() {
                return StaticTextPaint::Uncached;
            }
            built_at = Instant::now();
            tiles.push(StaticTextTile {
                texture,
                pixels: region,
                destination,
                items: app
                    .static_text_items(selected, destination)
                    .map(Arc::downgrade)
                    .collect(),
            });
        }
        self.static_text = Some(StaticTextLayer {
            gui,
            built_at,
            tiles,
        });
        self.draw_static_text(scale)
    }

    fn draw_static_text(&mut self, scale: [f32; 2]) -> StaticTextPaint {
        let Some(layer) = self.static_text.as_ref() else {
            return StaticTextPaint::Uncached;
        };
        let mut drawn = 0;
        let result = self.render.with_pixel_scale(scale, || {
            for tile in &layer.tiles {
                let [x, y, w, h] = tile.pixels;
                let destination = SDL_FRect {
                    x: x as f32,
                    y: y as f32,
                    w: w as f32,
                    h: h as f32,
                };
                tile.texture.draw(&self.render, None, Some(&destination))?;
                drawn += 1;
            }
            Ok(())
        });
        if result.is_ok() {
            return StaticTextPaint::Cached;
        }
        // Draw the untouched labels via egui if the driver fails halfway
        // through compositing. Avoid blending successful tiles twice.
        let fallback = if drawn == 0 {
            StaticTextPaint::Uncached
        } else {
            StaticTextPaint::Partial(
                layer.tiles[..drawn]
                    .iter()
                    .map(|tile| tile.destination)
                    .collect(),
            )
        };
        self.static_text = None;
        fallback
    }

    pub fn paint(
        &mut self,
        app: &mut App,
        options: &Options,
        flags: PaintFlags,
        theme: egui::Theme,
        ink_budget: usize,
        mut timings: Option<&mut CanvasPaintTimings>,
    ) -> Result<bool, String> {
        let PaintFlags {
            picker_choosing,
            keep_editor_open,
        } = flags;
        let text_repaint = self.text_repaint_at.is_some_and(|at| Instant::now() >= at);
        if !self.visible || !(options.smoke || self.dirty || self.animation || text_repaint) {
            return Ok(false);
        }
        let on_output = self.on_output(options.smoke);
        if picker_choosing || !on_output {
            // Neither the ink nor the text editor advances while this canvas
            // is suppressed. Their old deadlines must not keep waking SDL.
            self.animation = false;
            self.text_repaint_at = None;
        }
        if picker_choosing || !on_output && driver() == "wayland" {
            self.damage = None;
            self.render.begin(
                &self.window,
                [0., 0., 0., if picker_choosing { 1. / 255. } else { 0. }],
            )?;
            self.render.present()?;
        } else if on_output {
            app.on_page(self.output, |page| -> Result<(), String> {
                self.set_page_geometry(page);
                #[cfg(target_os = "macos")]
                if !options.sdr && !self.extended_unavailable {
                    let extended = (self.background.frozen && self.window.hdr_enabled())
                        || page.has_wide_ink();
                    if extended != self.render.extended {
                        page.input.text.refocus();
                        self.renderer_reset();
                        self.render.change_color_output(&self.window, extended)?;
                        self.extended_unavailable = extended && !self.render.extended;
                        self.color.refresh(&self.window, self.render.extended);
                        self.guard_dirty = true;
                        self.native.invalidate();
                    }
                }
                page.history.set_size(self.window.size());
                // Expire samples before measuring damage, so the previous
                // footprint clears a disappearing trail without rescanning it.
                let laser_now = Instant::now();
                page.input.prune_laser(laser_now);
                if self.paint_damaged_overlay(
                    page,
                    laser_now,
                    ink_budget,
                    timings.as_deref_mut(),
                )? {
                    return Ok(());
                }
                let ink_started = timings.as_ref().map(|_| Instant::now());
                let scale = if page.hidden {
                    self.render.begin(&self.window, [0.; 4])?.1
                } else {
                    self.ink.paint(
                        page,
                        &self.render,
                        &self.window,
                        &self.color,
                        &mut self.background,
                        PaintScope {
                            texture_budget: ink_budget,
                            damage: None,
                        },
                    )?
                };
                if let (Some(start), Some(metrics)) = (ink_started, timings.as_deref_mut()) {
                    metrics.ink += start.elapsed();
                }

                let static_started = timings.as_ref().map(|_| Instant::now());
                let cached_static_text = if page.hidden {
                    StaticTextPaint::Uncached
                } else {
                    self.paint_static_text(page, theme, scale)
                };
                if let (Some(start), Some(metrics)) = (static_started, timings.as_deref_mut()) {
                    metrics.static_text += start.elapsed();
                }
                let text_started = timings.as_ref().map(|_| Instant::now());
                let text_output =
                    self.text_frame(page, theme, keep_editor_open, &cached_static_text);
                if let (Some(start), Some(metrics)) = (text_started, timings.as_deref_mut()) {
                    metrics.text_ui += start.elapsed();
                }
                let mesh_started = timings.as_ref().map(|_| Instant::now());
                let has_text_output = text_output.is_some();
                if let Some(output) = text_output
                    && let Some(gui) = self.text.as_mut()
                {
                    gui.paint(&self.render, &self.window, &self.color, output)?;
                }
                if page.screenshot.targets(self.window.id) && page.screenshot.selecting() {
                    let software = (self.render.name == "software"
                        && !self.render.extended
                        && !has_text_output
                        && page.history.text_boxes().is_empty()
                        && (!self.background.frozen || page.pass)
                        && page.history.active.is_none()
                        && page.input.touches.is_empty()
                        && page.input.pending_erasures.is_empty())
                    .then(|| Ink::clear_color(page))
                    .filter(|clear| clear[..3] == [0.; 3] || self.render.software_output_is_rgb8())
                    .map(|clear| SoftwareSelection {
                        clear,
                        scale,
                        ink: if page.hidden {
                            None
                        } else {
                            self.ink.committed_coverage(
                                &page.history,
                                self.window.pixel_size(),
                                scale,
                            )
                        },
                    });
                    let [r, g, b, _] = crate::toolbar::ACTIVE.to_array();
                    page.screenshot.paint_selection(
                        &self.render,
                        self.window.size(),
                        page.input.canvas_units,
                        self.color.map([r, g, b].map(|v| f32::from(v) / 255.)),
                        software,
                    )?;
                }
                if let (Some(start), Some(metrics)) = (mesh_started, timings.as_deref_mut()) {
                    metrics.text_geometry += start.elapsed();
                }
                let present_started = timings.as_ref().map(|_| Instant::now());
                if page.hidden {
                    self.render.present()?;
                } else {
                    self.ink.present(
                        page,
                        &self.render,
                        &self.window,
                        &self.color,
                        scale,
                        laser_now,
                    )?;
                }
                if let (Some(start), Some(metrics)) = (present_started, timings) {
                    metrics.present += start.elapsed();
                }
                self.animation = !page.hidden && !page.input.laser.is_empty();
                Ok(())
            })?;
        } else {
            return Ok(false);
        }
        self.dirty = false;
        Ok(true)
    }

    /// Query only on opening or native geometry invalidation. SDL Cocoa
    /// uses NSScreen.visibleFrame, including the real Dock and menu bar.
    /// Native Wayland uses the compositor-placed canvas instead of
    /// guessing a global position or reserving arbitrary margins.
    fn keyboard_work_area(&mut self, visible: bool) -> Option<egui::Rect> {
        let window = &self.window;
        self.keyboard_work_area.resolve(visible, || {
            if driver() == "wayland" {
                return None;
            }
            let id = window.display_id()?;
            let bounds = usable_display_bounds(id)?;
            let origin = window.position().ok()?;
            work_area_in_canvas(origin, bounds)
        })
    }

    pub fn invalidate_keyboard_work_area(&mut self) {
        if self.keyboard_work_area.invalidate() {
            self.invalidate(DirtyReason::Overlay);
        }
    }

    fn text_frame(
        &mut self,
        app: &mut App,
        theme: egui::Theme,
        keep_editor_open: bool,
        cached_static_text: &StaticTextPaint,
    ) -> Option<egui::FullOutput> {
        let screenshot = app.screenshot.targets(self.window.id) && app.screenshot.ready();
        let interactive =
            !app.screenshot.active() && !app.picking && app.tool.is_text() && !app.pass;
        let editing = interactive && app.input.text.editing();
        let keyboard_visible = editing && !app.hidden && app.input.text.osk_visible();
        let keyboard_work_area = self.keyboard_work_area(keyboard_visible);
        if !app.touch_enabled {
            self.cancel_text_touches(app);
        }
        if (app.hidden || matches!(cached_static_text, StaticTextPaint::Cached))
            && !interactive
            && !screenshot
        {
            // Mouse/pass-through mode needs no interactive egui run at all:
            // the committed labels already live in the retained GPU layer.
            self.stop_text_input(false);
            return None;
        }
        if app.history.text_boxes().is_empty() && !editing && !screenshot {
            self.stop_text_input(interactive);
            return None;
        }
        let style = (app.text_fonts.revision, self.color.revision);
        if self.text_style.is_some_and(|(_, color)| color != style.1) {
            self.suspend_text_input();
            self.text = None;
            app.input.text.refocus();
        }
        let gui = self.text.get_or_insert_with(|| {
            self.text_style = Some(style);
            Gui::with_fonts(app.text_fonts.definitions())
        });
        if self.text_style != Some(style) {
            gui.ctx.set_fonts(app.text_fonts.definitions());
            self.text_style = Some(style);
        }
        if gui.ctx.theme() != theme {
            gui.ctx.set_theme(theme);
        }
        // egui normally surrenders TextEdit focus when the pointer clicks
        // outside its bounds. A virtual keyboard key is such a click, even
        // when the button itself is not focusable. Keep focus only while the
        // embedded keyboard is shown; text_ui already handles explicit
        // clicks outside the editor, and normal focus resumes when it closes.
        gui.preserve_embedded_keyboard_focus(editing && app.input.text.osk_visible());
        if editing {
            if self.window.input_focused() {
                gui.sync_text_input(&self.window, true);
            }
        } else if interactive || screenshot {
            gui.sync_text_input(&self.window, false);
        } else {
            gui.suspend_input(&self.window);
        }
        let mut input = gui.canvas_input(&self.window);
        if editing && app.input.text.screen_keyboard_session() {
            // The separate keyboard's window does not own the egui editor.
            // Keep its focus/IME state while native key/text events are
            // delivered to our SDL canvas. Real pointer clicks outside the
            // text still finish editing via text_ui's hit test.
            input.focused = true;
            input
                .events
                .retain(|event| !matches!(event, egui::Event::WindowFocused(false)));
        }
        let focused = input.focused;
        let composing = gui.composing();
        let mut output = gui.ctx.run_ui(input, |ui| {
            if !app.hidden {
                app.text_ui(
                    ui,
                    interactive,
                    composing,
                    keep_editor_open,
                    keyboard_work_area,
                    cached_static_text,
                );
            }
            if screenshot {
                app.screenshot.ui(ui, app.language, app.input.canvas_units);
            }
        });
        self.text_repaint_at = gui::repaint_at(&output);
        if !app.input.text.osk_visible() {
            self.keyboard_work_area.invalidate();
        }
        if !focused {
            output.platform_output.ime = None;
        }
        if editing && !app.input.text.editing() {
            gui.sync_text_input(&self.window, false);
            output.platform_output.ime = None;
            self.text_repaint_at = Some(Instant::now());
        }
        Some(output)
    }

    fn stop_text_input(&mut self, interactive: bool) {
        self.keyboard_work_area.invalidate();
        if interactive {
            if let Some(gui) = &mut self.text {
                gui.sync_text_input(&self.window, false);
                gui.clear_events();
            }
            self.text_repaint_at = None;
        } else {
            self.suspend_text_input();
            self.text = None;
            self.text_style = None;
        }
    }
}

/// SDL display and canvas positions use the same logical coordinates.
fn work_area_in_canvas([x, y]: [i32; 2], [left, top, w, h]: [i32; 4]) -> Option<egui::Rect> {
    if w <= 0 || h <= 0 {
        return None;
    }
    let left = (i64::from(left) - i64::from(x)) as f32;
    let top = (i64::from(top) - i64::from(y)) as f32;
    Some(egui::Rect::from_min_size(
        egui::pos2(left, top),
        egui::vec2(w as f32, h as f32),
    ))
}

// Replacing a queued SDL mouse move must still mark the screenshot UI dirty.
// A queue-length-only check would swallow rapid transitions across buttons.
fn screenshot_input_changed(
    before: usize,
    previous_pos: Option<egui::Pos2>,
    events: &[egui::Event],
    mouse_motion: bool,
) -> bool {
    events.len() != before
        || (mouse_motion
            && previous_pos.is_some_and(|pos| {
                matches!(events.last(), Some(egui::Event::PointerMoved(current)) if *current != pos)
            }))
}

pub(super) fn active_index(canvases: &[Canvas], output: Option<u32>) -> usize {
    canvases
        .iter()
        .position(|canvas| canvas.output == output)
        .unwrap_or(0)
}

pub(super) fn reconcile(
    canvases: &mut Vec<Canvas>,
    app: &mut App,
    toolbar: &Window,
    options: &Options,
    runtime: &Runtime,
) -> Result<(), String> {
    if let Err(error) = reconcile_windows(canvases, app, toolbar, options, runtime) {
        if !app.multi {
            return Err(error);
        }
        app.finish_all_contacts();
        app.parked_input.clear();
        app.multi = false;
        app.status =
            text("Using one canvas because a display window could not be opened").detail(error);
        reconcile_windows(canvases, app, toolbar, options, runtime)?;
    }
    Ok(())
}

fn reconcile_windows(
    canvases: &mut Vec<Canvas>,
    app: &App,
    toolbar: &Window,
    options: &Options,
    runtime: &Runtime,
) -> Result<(), String> {
    if app.multi && !app.displays.is_empty() {
        let mut added = Vec::new();
        for display in &app.displays {
            if !canvases
                .iter()
                .any(|canvas| canvas.output == Some(display.id))
            {
                let window = Window::new(runtime, "OverInk - canvas", 1100, 720, true)?;
                added.push(Canvas::new(window, Some(display), options)?);
            }
        }
        canvases.retain(|canvas| app.displays.iter().any(|d| Some(d.id) == canvas.output));
        canvases.extend(added);
    } else {
        let index = active_index(canvases, app.pages.active);
        canvases.swap(0, index);
        canvases.truncate(1);
    }
    for canvas in canvases {
        let output = if app.multi {
            canvas.output
        } else {
            app.pages.active
        };
        canvas.attach(app.displays.iter().find(|d| Some(d.id) == output), toolbar)?;
    }
    Ok(())
}

pub(super) fn failure(error: impl ToString) -> crate::appearance::Status {
    text("Drawing layer update failed").detail(error)
}

#[cfg(test)]
mod screenshot_input_tests {
    use super::{
        KeyboardWorkArea, screenshot_input_changed, static_text_regions, work_area_in_canvas,
    };
    use egui::{Event, Rect, pos2, vec2};

    #[test]
    fn keyboard_work_area_is_queried_only_on_open_or_invalidation() {
        let mut cache = KeyboardWorkArea::default();
        let first = Rect::from_min_size(pos2(0., 24.), vec2(1920., 990.));
        let second = Rect::from_min_size(pos2(80., 24.), vec2(1840., 1056.));

        assert_eq!(cache.resolve(false, || panic!("Keyboard is closed")), None);
        assert_eq!(cache.resolve(true, || Some(first)), Some(first));
        for _ in 0..120 {
            assert_eq!(cache.resolve(true, || panic!("Cached area")), Some(first));
        }

        assert!(cache.invalidate());
        assert_eq!(cache.resolve(true, || Some(second)), Some(second));
        assert_eq!(cache.resolve(false, || panic!("Keyboard is closed")), None);
        assert!(!cache.invalidate());

        assert_eq!(cache.resolve(true, || None), None);
        assert_eq!(
            cache.resolve(true, || panic!("Cached unavailable area")),
            None
        );
        assert!(cache.invalidate());
        assert_eq!(cache.resolve(true, || Some(first)), Some(first));
    }

    #[test]
    fn keyboard_work_area_translates_negative_and_offset_monitor_origins() {
        assert_eq!(
            work_area_in_canvas([-1920, -100], [-1840, -76, 1840, 1056]),
            Some(Rect::from_min_size(pos2(80., 24.), vec2(1840., 1056.))),
        );
        assert_eq!(
            work_area_in_canvas([1920, 300], [1920, 324, 1680, 950]),
            Some(Rect::from_min_size(pos2(0., 24.), vec2(1680., 950.))),
        );
        assert!(work_area_in_canvas([0, 0], [0, 0, 0, 1080]).is_none());
    }

    #[test]
    fn static_text_uses_pixel_aligned_bounds_instead_of_full_canvas() {
        let rect = Rect::from_min_size(pos2(11.2, 20.2), vec2(150.5, 70.5));
        assert_eq!(
            static_text_regions([rect].into_iter(), [1000., 600.], [2000, 1200], 4),
            [[22, 40, 302, 142]]
        );
        assert!(
            static_text_regions(
                [Rect::from_min_size(pos2(1100., 800.), vec2(10., 10.))].into_iter(),
                [1000., 600.],
                [2000, 1200],
                4,
            )
            .is_empty()
        );
    }

    #[test]
    fn far_apart_labels_share_a_budget_without_caching_empty_4k_space() {
        let top = Rect::from_min_size(pos2(8., 8.), vec2(150., 40.));
        let bottom = Rect::from_min_size(pos2(1762., 1032.), vec2(150., 40.));
        for bytes_per_pixel in [4, 8] {
            assert_eq!(
                static_text_regions(
                    [top, bottom].into_iter(),
                    [1920., 1080.],
                    [3840, 2160],
                    bytes_per_pixel
                ),
                [[16, 16, 300, 80], [3524, 2064, 300, 80]]
            );
            let neighbor = Rect::from_min_size(pos2(120., 28.), vec2(100., 20.));
            let regions = static_text_regions(
                [top, bottom, neighbor].into_iter(),
                [1920., 1080.],
                [3840, 2160],
                bytes_per_pixel,
            );
            assert_eq!(regions.len(), 2);
            assert!(regions.contains(&[16, 16, 424, 80]));
        }
    }

    #[test]
    fn coalesced_screenshot_mouse_move_still_repaints() {
        let events = [Event::PointerMoved(pos2(22., 30.))];
        assert!(screenshot_input_changed(
            1,
            Some(pos2(10., 30.)),
            &events,
            true
        ));
        assert!(!screenshot_input_changed(
            1,
            Some(pos2(22., 30.)),
            &events,
            true
        ));
        assert!(!screenshot_input_changed(
            1,
            Some(pos2(10., 30.)),
            &events,
            false
        ));
        assert!(screenshot_input_changed(0, None, &events, false));
    }
}
