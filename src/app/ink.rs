#![forbid(unsafe_code)]

use super::{App, LASER_LIFETIME};
use crate::{
    appearance::text,
    background::Background,
    color::InkColor,
    controller::Rect,
    geometry::{self, Mesh},
    icc::ColorManager,
    model::{
        Bounds, Erasure, History, Point, PointSpan, STROKE_BLOCK_SEGMENTS, Stroke, StrokeBounds,
        Tool,
    },
    sdl::*,
};
use std::time::{Duration, Instant};

const ORDINARY_BACKGROUND: [f32; 4] = [0., 0., 0., 1. / 255.];
const PAPER_SIZE: i32 = 64;
const MARKER_TILE: i32 = 1024;
const MESH_SEGMENTS: usize = 1024;
// One bounded prefix per canvas. Keep the moving end cap out of these batches.
const LIVE_PREFIX_BATCHES: usize = 8;
// SDL expands indexed geometry before upload. Bound each upload, including
// those for a large document rebuild or one unusually long stroke.
const GEOMETRY_BATCH: usize = 24_576;
// SDL software blending allocates a temporary surface the size of each
// triangle's clipped bounding rectangle, even for a very thin diagonal.
const SOFTWARE_TRIANGLE_PIXELS: i64 = 512 * 1024;
const SOFTWARE_CLIPPED_SURFACE_PIXELS: i64 = 4 * 1024 * 1024;
const SOFTWARE_TRIANGLE_BAND_ROWS: i32 = 64;
const SOFTWARE_THIN_TRIANGLE_BAND_ROWS: i32 = 8;
// Bound all retained ink and composition targets across displays, regardless
// of pixel format. Dense HDR pages can replay directly without a second FP16 surface.
pub(super) const MAX_INK_TEXTURE_BYTES: usize = 32 * 1024 * 1024;
// Cheap documents should not reserve a large render target for a few strokes.
// Small SDR targets still benefit from incremental painting immediately.
const MAX_EAGER_SDR_BYTES: usize = 4 * 1024 * 1024;
const CACHE_STROKES: usize = 64;
const CACHE_POINTS: usize = 8192;
const CACHE_ALIGNMENT: i32 = 128;
const INK_TILE_EDGE: i32 = 512;
const MAX_INK_TILES: usize = 32;
const INK_BAND_HEIGHT: i32 = u32::BITS as i32;
const MAX_INK_BANDS: usize = 512;
const REPLAY_WINDOW: Duration = Duration::from_millis(900);
const EXPENSIVE_REPLAY: Duration = Duration::from_micros(500);
const CACHE_IDLE_EXPIRY: Duration = Duration::from_secs(20);

use crate::sdl::InkTexture as Texture;

#[derive(Clone, Copy, PartialEq)]
enum InkBase {
    Other,
    Transparent,
    Ordinary,
}

struct Frame<'a> {
    renderer: &'a Renderer,
    color: &'a ColorManager,
    pixels: [i32; 2],
    scale: [f32; 2],
    aa: f32,
    texture_budget: usize,
    clip: Option<SDL_Rect>,
    base: InkBase,
}

impl Frame<'_> {
    fn software_clip(&self) -> Option<InkClip> {
        self.clip
            .filter(|_| self.renderer.name == "software")
            .map(|rect| InkClip::new(pixel_clip_rect(rect, self.scale), [0; 2], self.scale))
    }
}

pub(super) struct PaintScope {
    pub texture_budget: usize,
    pub damage: Option<(SDL_Rect, [i32; 2])>,
}

#[derive(PartialEq)]
struct RibbonStyle {
    tool: Tool,
    paint: [f32; 7],
    pressure: bool,
    paper: bool,
}

struct RibbonBatch {
    vertices: Vec<SDL_Vertex>,
    indices: Vec<u32>,
}

#[derive(Default)]
struct RibbonInput<'a> {
    paper: bool,
    borrowed_samples: Option<&'a [Point]>,
    blocks: &'a [StrokeBounds],
}

#[derive(Default)]
struct LiveRibbon {
    style: Option<RibbonStyle>,
    samples: Vec<Point>,
    batches: Vec<RibbonBatch>,
}

impl LiveRibbon {
    fn eligible(stroke: &Stroke) -> bool {
        matches!(stroke.tool, Tool::Pen | Tool::Pencil)
            && stroke.points.len() > MESH_SEGMENTS + 1
            && stroke.opacity > 0.
    }

    fn retain_stable(&mut self, style: RibbonStyle, samples: &[Point]) {
        let common = if self.style.as_ref() == Some(&style) {
            let bits = |point: &Point| {
                [
                    point.x,
                    point.y,
                    point.pressure,
                    point.tilt[0],
                    point.tilt[1],
                ]
                .map(f32::to_bits)
            };
            self.samples
                .iter()
                .zip(samples)
                .take_while(|(old, new)| bits(old) == bits(new))
                .count()
        } else {
            0
        };
        // A batch ending at sample k depends on sample k+1 for its final
        // joint. Pressure correction can change any part of the prefix.
        self.batches
            .truncate(common.saturating_sub(2) / MESH_SEGMENTS);
        let count = self.batches.len();
        self.samples.truncate(if count == 0 {
            0
        } else {
            count * MESH_SEGMENTS + 2
        });
        self.style = Some(style);
    }
}

#[derive(PartialEq)]
struct LayerRevision {
    scale: [f32; 2],
    color: u64,
    history: u64,
    white: f32,
    ordinary: bool,
}

struct InkTile {
    texture: Texture,
    region: SDL_Rect,
    fresh: bool,
}

struct CommittedLayer {
    tiles: Vec<InkTile>,
    region: SDL_Rect,
    surface: [i32; 2],
    format: SDL_PixelFormat,
    blend: SDL_BlendMode,
    revision: Option<LayerRevision>,
    count: usize,
    append: u64,
    erase: u64,
}

#[derive(Clone, Copy, PartialEq)]
struct LayerPlanKey {
    surface: [i32; 2],
    scale: [f32; 2],
    region: SDL_Rect,
    strokes: [u64; 3],
}

struct LayerPlan {
    key: LayerPlanKey,
    tiles: Vec<SDL_Rect>,
}

#[derive(Default)]
struct InkBounds {
    revision: [u64; 2],
    count: usize,
    bounds: Option<Bounds>,
}

impl InkBounds {
    fn get(&mut self, history: &History) -> Option<Bounds> {
        let revision = [history.ink_revision(), history.erase_revision()];
        if self.revision != revision || self.count > history.strokes().len() {
            *self = Self {
                revision,
                ..Self::default()
            };
        }
        if self.count != history.strokes().len() {
            include_stroke_bounds(history, self.count, &mut self.bounds);
            self.count = history.strokes().len();
        }
        self.bounds
    }
}

#[derive(Clone, Copy)]
struct InkClip {
    pixels: SDL_Rect,
    bounds: Bounds,
    origin: [i32; 2],
}

impl InkClip {
    fn new(region: SDL_Rect, origin: [i32; 2], scale: [f32; 2]) -> Self {
        Self {
            pixels: region,
            bounds: Bounds {
                min: [region.x as f32 / scale[0], region.y as f32 / scale[1]],
                max: [
                    (region.x + region.w) as f32 / scale[0],
                    (region.y + region.h) as f32 / scale[1],
                ],
            },
            origin,
        }
    }

    fn intersects(self, bounds: Bounds) -> bool {
        self.bounds.intersects(bounds)
    }
}

#[derive(Default)]
struct ReplayActivity {
    previous: [Option<Instant>; 2],
    last_use: Option<Instant>,
}

impl ReplayActivity {
    fn observe(&mut self, now: Instant, cost: Duration) {
        if cost < EXPENSIVE_REPLAY {
            *self = Self::default();
            return;
        }
        let [first, second] = self.previous;
        self.previous = [second, Some(now)];
        if first.is_some_and(|first| now.duration_since(first) <= REPLAY_WINDOW) {
            self.last_use = Some(now);
        }
    }
}

#[derive(Default)]
pub(super) struct Ink {
    layer: Option<CommittedLayer>,
    plan: Option<LayerPlan>,
    unavailable_format: Option<SDL_PixelFormat>,
    painter: StrokePainter,
    live: LiveRibbon,
    activity: ReplayActivity,
    bounds: InkBounds,
    window_rgb8: Option<bool>,
}

impl Ink {
    pub fn invalidate_layer(&mut self) {
        self.layer = None;
        self.plan = None;
        self.unavailable_format = None;
        self.activity = ReplayActivity::default();
        self.bounds = InkBounds::default();
        self.window_rgb8 = None;
    }

    pub fn release_idle_layer(&mut self, now: Instant) -> Option<Instant> {
        let deadline = self.activity.last_use? + CACHE_IDLE_EXPIRY;
        if now < deadline {
            return Some(deadline);
        }
        self.invalidate_layer();
        self.painter.samples = Vec::new();
        self.painter.mesh = Mesh::default();
        self.painter.vertices = Vec::new();
        None
    }

    pub fn reset_textures(&mut self) {
        // A render-target reset loses contents, not ownership of SDL_Texture.
        // Destroy each live object before rebuilding its contents.
        *self = Self::default();
    }

    pub(super) fn cached_bytes(&self) -> usize {
        self.layer.as_ref().map_or(0, CommittedLayer::bytes)
    }

    pub(super) fn clear_color(app: &App) -> [f32; 4] {
        if app.hidden {
            return [0.; 4];
        }
        match (app.board, app.pass) {
            (Some(super::Board::White), false) => [0.97, 0.97, 0.96, 1.],
            (Some(super::Board::Black), false) => [0., 0., 0., 1.],
            (_, true) => [0.; 4],
            (_, false) => ORDINARY_BACKGROUND,
        }
    }

    pub(super) fn committed_coverage(
        &mut self,
        history: &History,
        pixels: [i32; 2],
        scale: [f32; 2],
    ) -> Option<SDL_Rect> {
        if let Some(layer) = &self.layer {
            return Some(layer.region);
        }
        pixel_bounds(self.bounds.get(history)?, pixels, scale, antialias(scale))
    }

    pub fn paint(
        &mut self,
        app: &mut App,
        renderer: &Renderer,
        window: &Window,
        color: &ColorManager,
        background: &mut Background,
        scope: PaintScope,
    ) -> Result<[f32; 2], String> {
        let bg = Self::clear_color(app);
        let (pixels, scale) = if let Some((rect, pixels)) = scope.damage {
            // Retained software composition only uses 1:1 canvases.
            renderer.set_render_scale([1.; 2])?;
            renderer.try_set_clip_rect(Some(&rect))?;
            renderer.replace_rect(&float_rect(rect), bg)?;
            (pixels, [1.; 2])
        } else {
            renderer.begin(window, bg)?
        };
        let frame = Frame {
            renderer,
            color,
            pixels,
            scale,
            aa: antialias(scale),
            texture_budget: scope.texture_budget,
            clip: scope.damage.map(|(rect, _)| rect),
            base: if background.frozen && !app.pass {
                InkBase::Other
            } else if bg == [0.; 4] {
                InkBase::Transparent
            } else if bg == ORDINARY_BACKGROUND {
                InkBase::Ordinary
            } else {
                InkBase::Other
            },
        };
        self.painter.queued = 0;
        if background.frozen
            && !app.pass
            && let Err(error) = background.draw(renderer, window, color)
        {
            background.live();
            app.status = text("Frozen desktop unavailable").detail(error);
        }

        self.committed(&frame, app)?;
        let mut live_used = false;
        let touches = app
            .input
            .touches
            .values()
            .flat_map(|finger| finger.fragments.iter().chain(finger.stroke.iter()));
        for stroke in app.history.active.iter().chain(touches) {
            let live = if !live_used && LiveRibbon::eligible(stroke) {
                live_used = true;
                Some(&mut self.live)
            } else {
                None
            };
            if matches!(stroke.tool, Tool::Pen | Tool::Pencil | Tool::Marker) {
                // App::append already merged neighboring points for pointer
                // and touch input. Pressure updates leave coordinates intact.
                self.painter
                    .distinct_path(&frame, stroke, None, 1., &[], live)?;
            } else {
                self.painter.stroke(&frame, stroke)?;
            }
        }
        if !live_used && self.live.style.is_some() {
            self.live = LiveRibbon::default();
        }
        Ok(scale)
    }

    fn paint_laser(&mut self, frame: &Frame<'_>, app: &App, now: Instant) -> Result<(), String> {
        let laser = Stroke {
            tool: Tool::Laser,
            color: InkColor::from_rgb8([246, 72, 99]),
            width: 4. * app.input.canvas_units,
            opacity: 1.,
            pressure_curve: 1.,
            pressure_enabled: false,
            points: Vec::new(),
        };
        let rgb = frame
            .color
            .map(laser.color.output_rgb(frame.renderer.extended));
        let fade_rate = LASER_LIFETIME.as_secs_f32().recip();
        self.painter.samples.clear();
        for trail in app.input.laser.values() {
            for sample in trail {
                if sample.starts_segment {
                    self.painter.paint_laser_segment(frame, &laser, rgb)?;
                }
                self.painter.samples.push(Point {
                    pressure: (1. - now.duration_since(sample.at).as_secs_f32() * fade_rate)
                        .max(0.),
                    ..sample.point
                });
            }
            self.painter.paint_laser_segment(frame, &laser, rgb)?;
        }
        Ok(())
    }

    pub fn present(
        &mut self,
        app: &App,
        renderer: &Renderer,
        window: &Window,
        color: &ColorManager,
        scale: [f32; 2],
        laser_now: Instant,
    ) -> Result<(), String> {
        self.paint_overlays(app, renderer, window, color, scale, laser_now)?;
        renderer.present()?;
        self.release_unused_layer(app);
        Ok(())
    }

    pub(super) fn paint_overlays(
        &mut self,
        app: &App,
        renderer: &Renderer,
        window: &Window,
        color: &ColorManager,
        scale: [f32; 2],
        laser_now: Instant,
    ) -> Result<(), String> {
        if !app.input.laser.is_empty() {
            let frame = Frame {
                renderer,
                color,
                pixels: window.pixel_size(),
                scale,
                aa: antialias(scale),
                texture_budget: 0,
                clip: None,
                base: InkBase::Other,
            };
            self.paint_laser(&frame, app, laser_now)?;
        }
        if let Some(hole) = app.input.protected {
            clear_hole(renderer, hole, scale)?;
        }
        Ok(())
    }

    // Keep the final eraser frame until SDL has submitted its composition.
    pub(super) fn release_unused_layer(&mut self, app: &App) {
        let idle = app.history.active.is_none() && !app.input.has_contacts();
        if idle {
            if app.history.strokes().is_empty()
                && app.input.pending_erasures.is_empty()
                && app.input.laser.is_empty()
            {
                self.reset_textures();
                return;
            }
            self.live = LiveRibbon::default();
            let capacity = self.painter.samples.capacity();
            if capacity > 128_000 || self.layer.is_some() && capacity > 16_384 {
                self.painter.samples = Vec::new();
            }
        }
        if self.activity.last_use.is_none()
            && self
                .layer
                .as_ref()
                .is_some_and(|layer| uses_adaptive_cache(layer.surface, layer.format))
            && !document_needs_layer(app)
            && !app.input.pending_erasures.values().any(Erasure::has_edits)
        {
            self.invalidate_layer();
        }
        // Once the committed layer owns the painted marker pixels, the
        // scratch mask is only needed again for a new stroke or repair.
        if idle
            && (self.layer.is_some() || app.history.strokes().is_empty())
            && app.input.pending_erasures.is_empty()
        {
            self.painter.marker_unavailable &= self.painter.marker_mask.take().is_none();
        }
    }

    fn committed(&mut self, frame: &Frame<'_>, app: &mut App) -> Result<(), String> {
        let damage = app.input.ink_damage.take();
        let count = app.history.strokes().len();
        if count == 0 {
            self.invalidate_layer();
            return Ok(());
        }
        let renderer = frame.renderer;
        let format = if renderer.extended {
            SDL_PIXELFORMAT_RGBA64_FLOAT
        } else {
            SDL_PIXELFORMAT_RGBA32
        };
        if frame.texture_budget == 0 || renderer.extended && renderer.name != "metal" {
            self.invalidate_layer();
            return self.painter.history(frame, app, 0, None, 1.);
        }
        if self
            .layer
            .as_ref()
            .is_some_and(|layer| layer.surface != frame.pixels || layer.format != format)
        {
            self.invalidate_layer();
        }
        if uses_adaptive_cache(frame.pixels, format) && !document_needs_layer(app) {
            if let Some(last_use) = &mut self.activity.last_use {
                // A paint during a long drawing gesture is activity too.
                *last_use = Instant::now();
            } else if self.layer.is_none() {
                let started = (!app.input.has_contacts() && app.input.pending_erasures.is_empty())
                    .then(Instant::now);
                self.painter.history(frame, app, 0, None, 1.)?;
                if let Some(started) = started {
                    let now = Instant::now();
                    self.activity.observe(now, now.duration_since(started));
                }
                return Ok(());
            }
        } else {
            // A busy document keeps its layer independent of hover activity.
            self.activity = ReplayActivity::default();
        }
        let Some(coverage) = self
            .bounds
            .get(&app.history)
            .and_then(|bounds| dirty_rect(frame, bounds))
        else {
            self.invalidate_layer();
            return Ok(());
        };
        let region = cache_region(frame.pixels, coverage);
        let key = LayerPlanKey {
            surface: frame.pixels,
            scale: frame.scale,
            region,
            strokes: [
                app.history.ink_revision(),
                app.history.append_revision(),
                app.history.erase_revision(),
            ],
        };
        let software = renderer.name == "software";
        let (plan, changed_plan) = match &mut self.plan {
            Some(plan) if plan.key == key => (plan, false),
            slot => {
                let mut tiles = occupied_tiles(frame, &app.history, region);
                if software {
                    let bands = ink_bands(frame, &app.history, region);
                    if !bands.is_empty()
                        && bands.iter().copied().map(rect_area).sum::<i64>()
                            < tiles.iter().copied().map(rect_area).sum()
                    {
                        tiles = bands;
                    }
                }
                self.unavailable_format = None;
                (slot.insert(LayerPlan { key, tiles }), true)
            }
        };
        if plan
            .tiles
            .iter()
            .try_fold(frame.texture_budget, |left, tile| {
                left.checked_sub(layer_bytes([tile.w, tile.h], format))
            })
            .is_none()
        {
            self.layer = None;
            self.activity = ReplayActivity::default();
            return self.painter.history(frame, app, 0, None, 1.);
        }
        if self.unavailable_format == Some(format) {
            return self.painter.history(frame, app, 0, None, 1.);
        }
        // On byte-precision software targets, blending over black alpha 1
        // changes only zero alpha to one. Paint the same background into the
        // existing tiles and rebuild them on transitions to other backgrounds.
        let copy = software
            && frame.base != InkBase::Other
            && (frame.clip.is_some()
                || *self
                    .window_rgb8
                    .get_or_insert_with(|| renderer.software_output_is_rgb8()));
        let ordinary = copy && frame.base == InkBase::Ordinary;
        let blend = if copy {
            SDL_BLENDMODE_NONE
        } else {
            SDL_BLENDMODE_BLEND_PREMULTIPLIED
        };
        drop(self.layer.take_if(|layer| layer.blend != blend));
        let layer = self.layer.get_or_insert_with(|| CommittedLayer {
            tiles: Vec::new(),
            region,
            surface: frame.pixels,
            format,
            blend,
            revision: None,
            count: 0,
            append: 0,
            erase: 0,
        });
        let layout_changed = layer.tiles.is_empty()
            || changed_plan && !layer.tiles.iter().map(|tile| &tile.region).eq(&plan.tiles);
        if layout_changed && layer.resize(renderer, &plan.tiles).is_err() {
            self.layer = None;
            self.activity = ReplayActivity::default();
            self.unavailable_format = Some(format);
            return self.painter.history(frame, app, 0, None, 1.);
        }
        layer.region = region;
        let revision = LayerRevision {
            scale: frame.scale,
            color: frame.color.revision,
            history: app.history.ink_revision(),
            white: if renderer.extended {
                renderer.sdr_white_point().max(f32::MIN_POSITIVE)
            } else {
                0.
            },
            ordinary,
        };
        let erase = app.history.erase_revision();
        let append = app.history.append_revision();
        let replaced = layer.erase != erase;
        let rebuild = layer.revision.as_ref() != Some(&revision)
            || replaced && layer.append != append
            || !replaced && layer.count > count;
        let first = if replaced { count } else { layer.count };
        layer.count = count;
        layer.append = append;
        layer.erase = erase;
        if rebuild || layout_changed || damage.is_some() || first < count {
            let tile_frame = Frame {
                base: if ordinary {
                    InkBase::Ordinary
                } else {
                    InkBase::Other
                },
                ..*frame
            };
            let mut changed = damage;
            if !rebuild && first < count {
                include_stroke_bounds(&app.history, first, &mut changed);
            }
            let changed = changed.and_then(|bounds| dirty_rect(frame, bounds));
            let result = layer
                .tiles
                .iter_mut()
                .try_for_each(|tile| -> Result<(), String> {
                    let tile_rebuild = rebuild || tile.fresh;
                    if !tile_rebuild
                        && changed
                            .is_none_or(|area| pixel_intersection(area, tile.region).is_none())
                    {
                        return Ok(());
                    }
                    renderer.with_target(&tile.texture, || {
                        self.painter.queued = 0;
                        // Match the window's SDR white point, including for
                        // clipped FP16 tiles on an HDR display.
                        let white = if renderer.extended {
                            revision.white
                        } else {
                            1.
                        };
                        self.painter.repaint_layer(
                            &tile_frame,
                            app,
                            tile.region,
                            (!tile_rebuild).then_some(first),
                            damage,
                            white,
                        )
                    })?;
                    tile.fresh = false;
                    Ok(())
                });
            self.painter.queued = 0;
            if result.is_err() {
                self.layer = None;
                self.activity = ReplayActivity::default();
                self.unavailable_format = Some(format);
                return self.painter.history(frame, app, 0, None, 1.);
            }
            layer.revision = Some(revision);
        }

        // The tile stores premultiplied ink, including the ordinary
        // background's alpha floor when the destination permits copying.
        // Keep aligned allocations for reuse, but blend only the visible ink
        // area on software. SDL otherwise scans the transparent padding too.
        let full = if software { coverage } else { region };
        let visible = if let Some(clip) = frame.clip {
            let Some(visible) = pixel_intersection(full, pixel_clip_rect(clip, frame.scale)) else {
                return Ok(());
            };
            visible
        } else {
            full
        };
        let white_scale = revision_white_scale(layer);
        renderer.with_pixel_scale_and_clip(frame.scale, frame.clip.as_ref(), || {
            renderer.with_color_scale(white_scale, || {
                layer
                    .tiles
                    .iter()
                    .filter_map(|tile| {
                        pixel_intersection(tile.region, visible)
                            .map(|area| (tile, if software { area } else { tile.region }))
                    })
                    .try_for_each(|(tile, area)| tile.draw(renderer, area))
            })
        })
    }
}

impl InkTile {
    fn draw(&self, renderer: &Renderer, draw: SDL_Rect) -> Result<(), String> {
        let SDL_Rect { x, y, .. } = draw;
        let destination = float_rect(draw);
        let source = (draw != self.region).then(|| SDL_FRect {
            x: (x - self.region.x) as f32,
            y: (y - self.region.y) as f32,
            ..destination
        });
        self.texture
            .draw(renderer, source.as_ref(), Some(&destination))
    }
}

impl CommittedLayer {
    fn resize(&mut self, renderer: &Renderer, regions: &[SDL_Rect]) -> Result<(), String> {
        // Release obsolete targets before allocating replacements. Reorder
        // the surviving tiles in place instead of building a second Vec.
        self.tiles.retain(|tile| regions.contains(&tile.region));
        for (index, &region) in regions.iter().enumerate() {
            let existing = self.tiles[index..]
                .iter()
                .position(|tile| tile.region == region);
            let source = if let Some(offset) = existing {
                index + offset
            } else {
                let texture = Texture::with_format(
                    renderer,
                    [region.w, region.h],
                    SDL_TEXTUREACCESS_TARGET,
                    self.blend,
                    self.format,
                )?;
                self.tiles.push(InkTile {
                    texture,
                    region,
                    fresh: true,
                });
                self.tiles.len() - 1
            };
            self.tiles.swap(index, source);
        }
        self.tiles.truncate(regions.len());
        Ok(())
    }

    fn bytes(&self) -> usize {
        self.tiles
            .iter()
            .map(|tile| layer_bytes([tile.region.w, tile.region.h], self.format))
            .sum()
    }
}

pub(super) fn layer_bytes([width, height]: [i32; 2], format: SDL_PixelFormat) -> usize {
    let bytes_per_pixel = if format == SDL_PIXELFORMAT_RGBA64_FLOAT {
        8
    } else {
        4
    };
    (width.max(0) as usize)
        .saturating_mul(height.max(0) as usize)
        .saturating_mul(bytes_per_pixel)
}

fn uses_adaptive_cache(pixels: [i32; 2], format: SDL_PixelFormat) -> bool {
    format == SDL_PIXELFORMAT_RGBA64_FLOAT || layer_bytes(pixels, format) > MAX_EAGER_SDR_BYTES
}

fn pixel_intersection(a: SDL_Rect, b: SDL_Rect) -> Option<SDL_Rect> {
    let x = a.x.max(b.x);
    let y = a.y.max(b.y);
    let w =
        a.x.saturating_add(a.w)
            .min(b.x.saturating_add(b.w))
            .saturating_sub(x);
    let h =
        a.y.saturating_add(a.h)
            .min(b.y.saturating_add(b.h))
            .saturating_sub(y);
    (w > 0 && h > 0).then_some(SDL_Rect { x, y, w, h })
}

// Store only bands that can contain ink. Bands are disjoint in device
// pixels, so no pixel is blended twice.
fn ink_bands(frame: &Frame<'_>, history: &History, region: SDL_Rect) -> Vec<SDL_Rect> {
    let count = (region.h - 1) / INK_BAND_HEIGHT + 1;
    if count as usize > MAX_INK_BANDS || rect_area(region) <= i64::from(INK_TILE_EDGE).pow(2) {
        return Vec::new();
    }
    let mut spans = [(i32::MAX, i32::MIN, 0_u32); MAX_INK_BANDS];
    visit_ink_regions(frame, history, |area| {
        let Some(area) = pixel_intersection(region, area) else {
            return true;
        };
        let first = ((area.y - region.y) / INK_BAND_HEIGHT) as usize;
        let last = ((area.y + area.h - 1 - region.y) / INK_BAND_HEIGHT) as usize;
        for (row, (left, right, covered_rows)) in
            spans.iter_mut().enumerate().take(last + 1).skip(first)
        {
            let band_top = region.y + row as i32 * INK_BAND_HEIGHT;
            let top = band_top.max(area.y);
            let bottom = band_top
                .saturating_add(INK_BAND_HEIGHT)
                .min(area.y + area.h);
            *left = (*left).min(area.x);
            *right = (*right).max(area.x + area.w);
            let bits = u32::MAX >> (INK_BAND_HEIGHT - (bottom - top));
            *covered_rows |= bits << (top - band_top);
        }
        true
    });
    let spans = &spans[..count as usize];
    // Keep the coarser layout available when splitting every transparent gap
    // would exceed the texture budget and force a much larger grid.
    let bands = collect_ink_bands(spans, region.y, true)
        .or_else(|| collect_ink_bands(spans, region.y, false))
        .unwrap_or_default();
    // Leave dense pages on the single blit path.
    let painted = bands.iter().copied().map(rect_area).sum::<i64>();
    if painted * 4 >= rect_area(region) * 3 {
        return Vec::new();
    }
    bands
}

fn collect_ink_bands(
    spans: &[(i32, i32, u32)],
    top: i32,
    split_gaps: bool,
) -> Option<Vec<SDL_Rect>> {
    let mut bands = Vec::new();
    for (row, &(left, right, mut covered_rows)) in spans.iter().enumerate() {
        // Disjoint ink can fall inside the same 32-row bucket.
        while covered_rows != 0 {
            let first = covered_rows.trailing_zeros();
            let height = if split_gaps {
                (covered_rows >> first).trailing_ones()
            } else {
                u32::BITS - covered_rows.leading_zeros() - first
            };
            covered_rows &= !((u32::MAX >> (u32::BITS - height)) << first);
            append_ink_band(
                &mut bands,
                SDL_Rect {
                    x: left,
                    y: top + row as i32 * INK_BAND_HEIGHT + first as i32,
                    w: right - left,
                    h: height as i32,
                },
            );
            if bands.len() > MAX_INK_TILES {
                return None;
            }
        }
    }
    Some(bands)
}

fn append_ink_band(bands: &mut Vec<SDL_Rect>, band: SDL_Rect) {
    if let Some(last) = bands.last_mut()
        && last.y + last.h == band.y
    {
        // A slight widening is cheaper than another SDL target and blit.
        let x = last.x.min(band.x);
        let merged = SDL_Rect {
            x,
            w: (last.x + last.w).max(band.x + band.w) - x,
            h: last.h + band.h,
            ..*last
        };
        let separate = rect_area(*last) + rect_area(band);
        if rect_area(merged) - separate <= separate / 8 {
            *last = merged;
            return;
        }
    }
    bands.push(band);
}

fn rect_area(rect: SDL_Rect) -> i64 {
    i64::from(rect.w) * i64::from(rect.h)
}

fn visit_ink_regions(
    frame: &Frame<'_>,
    history: &History,
    mut visit: impl FnMut(SDL_Rect) -> bool,
) -> bool {
    let index = history.stroke_index();
    for (i, stroke) in history.strokes().iter().enumerate() {
        let margin = stroke.max_radius() * 2.;
        // Neighboring blocks overlap at their shared endpoint. Bounding each
        // block separately keeps diagonal strokes from filling their entire
        // bounding rectangle, while retaining the joins and antialias fringe.
        for block in index.coverage(i) {
            if let Some(pixels) = dirty_rect(frame, block.path.padded(margin))
                && !visit(pixels)
            {
                return false;
            }
        }
    }
    true
}

fn occupied_tiles(frame: &Frame<'_>, history: &History, region: SDL_Rect) -> Vec<SDL_Rect> {
    let area = rect_area(region);
    if area <= i64::from(INK_TILE_EDGE).pow(2) {
        return vec![region];
    }
    let tile = |(row, column): (i32, i32)| {
        pixel_intersection(
            region,
            SDL_Rect {
                x: column * INK_TILE_EDGE,
                y: row * INK_TILE_EDGE,
                w: INK_TILE_EDGE,
                h: INK_TILE_EDGE,
            },
        )
    };
    let mut occupied = [(0, 0); MAX_INK_TILES];
    let mut count = 0;
    let mut tiled_pixels = 0;
    let fits = visit_ink_regions(frame, history, |rect| {
        for row in rect.y / INK_TILE_EDGE..=(rect.y + rect.h - 1) / INK_TILE_EDGE {
            for column in rect.x / INK_TILE_EDGE..=(rect.x + rect.w - 1) / INK_TILE_EDGE {
                let key = (row, column);
                if let Err(index) = occupied[..count].binary_search(&key) {
                    if count == occupied.len() {
                        return false;
                    }
                    if let Some(rect) = tile(key) {
                        tiled_pixels += rect_area(rect);
                        if tiled_pixels * 4 >= area * 3 {
                            return false;
                        }
                    }
                    occupied.copy_within(index..count, index + 1);
                    occupied[index] = key;
                    count += 1;
                }
            }
        }
        true
    });
    if !fits || tiled_pixels == 0 {
        vec![region]
    } else {
        occupied[..count].iter().copied().filter_map(tile).collect()
    }
}

fn include_stroke_bounds(history: &History, first: usize, changed: &mut Option<Bounds>) {
    for (stroke, bounds) in history.strokes()[first..]
        .iter()
        .zip(&history.stroke_bounds()[first..])
    {
        if let Some(bounds) = bounds {
            Bounds::include(changed, bounds.path.padded(stroke.max_radius() * 2.));
        }
    }
}

fn document_needs_layer(app: &App) -> bool {
    app.history.strokes().len() >= CACHE_STROKES || app.history.point_count() >= CACHE_POINTS
}

fn cache_region(surface: [i32; 2], pixels: SDL_Rect) -> SDL_Rect {
    let left = pixels.x / CACHE_ALIGNMENT * CACHE_ALIGNMENT;
    let top = pixels.y / CACHE_ALIGNMENT * CACHE_ALIGNMENT;
    let align_end = |end: i32, limit: i32| {
        ((i64::from(end) + i64::from(CACHE_ALIGNMENT) - 1) / i64::from(CACHE_ALIGNMENT)
            * i64::from(CACHE_ALIGNMENT))
        .min(i64::from(limit)) as i32
    };
    SDL_Rect {
        x: left,
        y: top,
        w: align_end(pixels.x + pixels.w, surface[0]) - left,
        h: align_end(pixels.y + pixels.h, surface[1]) - top,
    }
}

fn revision_white_scale(layer: &CommittedLayer) -> f32 {
    let white = layer
        .revision
        .as_ref()
        .map_or(0., |revision| revision.white);
    if white > 0. { white.recip() } else { 1. }
}

fn dirty_rect(frame: &Frame<'_>, bounds: Bounds) -> Option<SDL_Rect> {
    pixel_bounds(bounds, frame.pixels, frame.scale, frame.aa)
}

fn antialias(scale: [f32; 2]) -> f32 {
    0.8 / scale[0].max(scale[1])
}

fn simplify_laser(samples: &mut Vec<Point>, [sx, sy]: [f32; 2]) {
    if samples.len() <= 4 {
        return;
    }
    // Keep cap tangents. On each short span, collapse only forward motion
    // within a quarter of a device pixel and two levels of 8-bit alpha.
    let end = samples.len() - 2;
    let tip = samples[end + 1];
    let mut write = 2;
    for first in (1..end).step_by(4) {
        let last = (first + 4).min(end);
        let (a, b) = (samples[first], samples[last]);
        let (dx, dy) = ((b.x - a.x) * sx, (b.y - a.y) * sy);
        let length = dx * dx + dy * dy;
        let mut previous = 0.;
        let straight = length.is_finite()
            && length > 0.
            && samples[first + 1..last].iter().all(|p| {
                let (x, y) = ((p.x - a.x) * sx, (p.y - a.y) * sy);
                let along = x * dx + y * dy;
                let across = x * dy - y * dx;
                let fade = (p.pressure - a.pressure) * length - (b.pressure - a.pressure) * along;
                let close = along > previous
                    && along < length
                    && across * across <= length * 0.0625
                    && fade.abs() <= length * (2. / 255.);
                previous = along;
                close
            });
        let start = if straight { last } else { first + 1 };
        samples.copy_within(start..=last, write);
        write += last - start + 1;
    }
    samples[write] = tip;
    samples.truncate(write + 1);
}

fn pixel_bounds(bounds: Bounds, pixels: [i32; 2], scale: [f32; 2], aa: f32) -> Option<SDL_Rect> {
    pixel_rect(
        bounds.padded(aa + 2. / scale[0].min(scale[1])),
        pixels,
        scale,
    )
}

fn pixel_rect(bounds: Bounds, pixels: [i32; 2], scale: [f32; 2]) -> Option<SDL_Rect> {
    let min: [i32; 2] =
        std::array::from_fn(|i| ((bounds.min[i] * scale[i]).floor() as i32).clamp(0, pixels[i]));
    let max: [i32; 2] =
        std::array::from_fn(|i| ((bounds.max[i] * scale[i]).ceil() as i32).clamp(0, pixels[i]));
    (min[0] < max[0] && min[1] < max[1]).then_some(SDL_Rect {
        x: min[0],
        y: min[1],
        w: max[0] - min[0],
        h: max[1] - min[1],
    })
}

fn float_rect(rect: SDL_Rect) -> SDL_FRect {
    SDL_FRect {
        x: rect.x as f32,
        y: rect.y as f32,
        w: rect.w as f32,
        h: rect.h as f32,
    }
}

fn clear_hole(renderer: &Renderer, rect: Rect, scale: [f32; 2]) -> Result<(), String> {
    // Match the native input hole's outward-rounded pixel edges. SDL's
    // software renderer truncates a scaled fill's origin and size separately.
    renderer.with_pixel_scale(scale, || {
        renderer.clear_rect_transparent(&float_rect(rect.scaled(scale).sdl()))
    })
}

#[derive(Default)]
struct StrokePainter {
    mesh: Mesh,
    samples: Vec<Point>,
    vertices: Vec<SDL_Vertex>,
    queued: usize,
    paper: Option<Texture>,
    paper_unavailable: bool,
    marker_mask: Option<Texture>,
    marker_unavailable: bool,
    #[cfg(test)]
    submitted_indices: usize,
}

impl StrokePainter {
    fn repaint_layer(
        &mut self,
        frame: &Frame<'_>,
        app: &App,
        target: SDL_Rect,
        first: Option<usize>,
        damage: Option<Bounds>,
        white: f32,
    ) -> Result<(), String> {
        let renderer = frame.renderer;
        let clear = if frame.base == InkBase::Ordinary {
            ORDINARY_BACKGROUND
        } else {
            [0.; 4]
        };
        // Ink targets retain their own unit-scale view across replays.
        let software = renderer.name == "software";
        let origin = if software {
            // SDL truncates software vertices before applying the viewport.
            // Keep pixel coordinates in the full frame until that point so
            // vertices left of a tile retain the same edge coverage.
            renderer.set_viewport(&SDL_Rect {
                x: -target.x,
                y: -target.y,
                w: frame.pixels[0],
                h: frame.pixels[1],
            })?;
            renderer.try_set_clip_rect(Some(&target))?;
            [0; 2]
        } else {
            [target.x, target.y]
        };
        let clip = Some(InkClip::new(target, origin, frame.scale));
        let Some(first) = first else {
            renderer.clear(clear)?;
            return self.history(frame, app, 0, clip, white);
        };
        if first < app.history.strokes().len() {
            self.history(frame, app, first, clip, white)?;
        }
        if let Some(region) = damage
            .and_then(|bounds| dirty_rect(frame, bounds))
            .and_then(|region| pixel_intersection(region, target))
        {
            let local = SDL_Rect {
                x: region.x - origin[0],
                y: region.y - origin[1],
                ..region
            };
            renderer.try_set_clip_rect(Some(&local))?;
            let rect = float_rect(local);
            let clip = InkClip::new(region, origin, frame.scale);
            let result = renderer
                .replace_rect(&rect, clear)
                .and_then(|()| self.history(frame, app, 0, Some(clip), white));
            result.and(renderer.try_set_clip_rect(software.then_some(&target)))?;
        }
        Ok(())
    }

    fn history(
        &mut self,
        frame: &Frame<'_>,
        app: &App,
        first: usize,
        region: Option<InkClip>,
        white: f32,
    ) -> Result<(), String> {
        let strokes = app.history.strokes();
        let pending_erasures = &app.input.pending_erasures;
        let has_erasures = !pending_erasures.is_empty();
        let visibility = region.or_else(|| frame.software_clip());
        // Use the stroke index to borrow distinct samples directly. SDL
        // must rasterize these meshes anyway; keep only the reusable scratch
        // vectors, not a second retained mesh for every committed stroke.
        let paths = app.history.stroke_index();
        for (index, stroke) in strokes.iter().enumerate().skip(first) {
            let stroke_bounds = paths.bounds()[index];
            if let Some(region) = visibility
                && stroke_bounds.is_none_or(|bounds| {
                    !region.intersects(bounds.path.padded(stroke.max_radius() * 2. + frame.aa))
                })
            {
                continue;
            }
            let mut result = Ok(());
            if !has_erasures
                || !Erasure::preview(
                    stroke,
                    index,
                    pending_erasures.values(),
                    &app.history,
                    |style, points, bounds| {
                        if result.is_ok()
                            && visibility.is_none_or(|region| {
                                region.intersects(
                                    bounds.path.padded(style.max_radius() * 2. + frame.aa),
                                )
                            })
                        {
                            result = self.path(frame, style, points, region, white);
                        }
                    },
                )
            {
                if matches!(stroke.tool, Tool::Pen | Tool::Pencil | Tool::Marker)
                    && stroke.opacity > 0.
                    && stroke_bounds.is_some_and(StrokeBounds::samples_are_distinct)
                {
                    self.distinct_path(frame, stroke, region, white, paths.blocks(index), None)?;
                } else {
                    self.stroke_in(frame, stroke, region, white)?;
                }
            }
            result?;
        }
        Ok(())
    }

    fn stroke(&mut self, frame: &Frame<'_>, stroke: &Stroke) -> Result<(), String> {
        self.stroke_in(frame, stroke, None, 1.)
    }

    fn distinct_path(
        &mut self,
        frame: &Frame<'_>,
        stroke: &Stroke,
        region: Option<InkClip>,
        white: f32,
        blocks: &[StrokeBounds],
        live: Option<&mut LiveRibbon>,
    ) -> Result<(), String> {
        if stroke.points.is_empty() || stroke.opacity <= 0. {
            return Ok(());
        }
        let paper = stroke.tool == Tool::Pencil && self.ensure_paper_texture(frame.renderer);
        let input = if stroke.tool == Tool::Pencil && !paper {
            // Software pencil grain needs subdivided samples. The texture
            // availability check above has already selected this fallback.
            geometry::prepare_samples(
                stroke,
                PointSpan::new(&stroke.points),
                true,
                &mut self.samples,
            );
            RibbonInput::default()
        } else {
            RibbonInput {
                paper,
                borrowed_samples: Some(&stroke.points),
                blocks,
            }
        };
        self.paint_prepared(frame, stroke, region, white, input, live)
    }

    fn paint_laser_segment(
        &mut self,
        frame: &Frame<'_>,
        laser: &Stroke,
        rgb: [f32; 3],
    ) -> Result<(), String> {
        if !self.samples.is_empty() {
            if frame.renderer.name == "software" {
                simplify_laser(&mut self.samples, frame.scale);
            }
            self.draw_ribbon(frame, laser, rgb, None, RibbonInput::default(), None)?;
            self.samples.clear();
        }
        Ok(())
    }

    fn stroke_in(
        &mut self,
        frame: &Frame<'_>,
        stroke: &Stroke,
        region: Option<InkClip>,
        white: f32,
    ) -> Result<(), String> {
        if !stroke.tool.is_shape() {
            return self.path(frame, stroke, PointSpan::new(&stroke.points), region, white);
        }
        let mut outline = [Point::EMPTY; Stroke::OUTLINE_POINTS];
        self.path(
            frame,
            stroke,
            PointSpan::new(stroke.polyline(&mut outline)),
            region,
            white,
        )
    }

    fn path(
        &mut self,
        frame: &Frame<'_>,
        stroke: &Stroke,
        points: PointSpan<'_>,
        region: Option<InkClip>,
        white: f32,
    ) -> Result<(), String> {
        if points.is_empty() || stroke.opacity <= 0. {
            return Ok(());
        }
        let renderer = frame.renderer;
        let use_paper = stroke.tool == Tool::Pencil && self.ensure_paper_texture(renderer);
        geometry::prepare_samples(stroke, points, !use_paper, &mut self.samples);
        self.paint_prepared(
            frame,
            stroke,
            region,
            white,
            RibbonInput {
                paper: use_paper,
                ..RibbonInput::default()
            },
            None,
        )
    }

    fn paint_prepared(
        &mut self,
        frame: &Frame<'_>,
        stroke: &Stroke,
        region: Option<InkClip>,
        white: f32,
        input: RibbonInput<'_>,
        live: Option<&mut LiveRibbon>,
    ) -> Result<(), String> {
        let renderer = frame.renderer;
        if stroke.tool == Tool::Marker && (!self.marker_unavailable || self.marker_mask.is_some()) {
            let samples = input.borrowed_samples.unwrap_or(&self.samples);
            let Some(rect) = marker_rect(frame, samples, input.blocks, stroke.width + frame.aa)
            else {
                return Ok(());
            };
            let visible = if let Some(region) = region {
                pixel_intersection(rect, region.pixels)
            } else if renderer.name == "software" {
                frame.clip.map_or(Some(rect), |clip| {
                    pixel_intersection(rect, pixel_clip_rect(clip, frame.scale))
                })
            } else {
                Some(rect)
            };
            let Some(visible) = visible else {
                return Ok(());
            };
            if self.ensure_marker_texture(renderer, [rect.w, rect.h]) {
                return self.marker(frame, stroke, region, white, [rect, visible], input);
            }
        }
        let rgb = frame.color.map(stroke.color.output_rgb(renderer.extended));
        renderer.with_color_scale(white, || {
            self.draw_ribbon(frame, stroke, rgb, region, input, live)
        })
    }

    fn draw_ribbon(
        &mut self,
        frame: &Frame<'_>,
        stroke: &Stroke,
        rgb: [f32; 3],
        region: Option<InkClip>,
        input: RibbonInput<'_>,
        mut live: Option<&mut LiveRibbon>,
    ) -> Result<(), String> {
        let use_paper = input.paper;
        let samples = input.borrowed_samples.unwrap_or(&self.samples);
        let margin = stroke.max_radius() * 2. + frame.aa;
        // Direct software redraws can also cull geometry before tessellation.
        // Keep live prefix batches independent of the current damage clip.
        let visibility = if live.is_none() {
            region.or_else(|| frame.software_clip())
        } else {
            region
        };
        let skip = visibility
            .filter(|_| stroke.tool != Tool::Arrow)
            .map(|region| segment_skip(region.bounds, samples, input.blocks, margin));
        let (origin, scale) =
            region.map_or(([0; 2], [1.; 2]), |region| (region.origin, frame.scale));
        if let Some(cache) = &mut live {
            let [r, g, b] = rgb;
            cache.retain_stable(
                RibbonStyle {
                    tool: stroke.tool,
                    paint: [
                        r,
                        g,
                        b,
                        stroke.opacity,
                        stroke.width,
                        stroke.pressure_curve,
                        frame.aa,
                    ],
                    pressure: stroke.pressure_enabled,
                    paper: use_paper,
                },
                samples,
            );
        }
        let paper = if use_paper { self.paper.as_ref() } else { None };
        for (index, range) in geometry::mesh_ranges(samples.len(), MESH_SEGMENTS, skip).enumerate()
        {
            let through_neighbor = *range.end() + 2;
            let cached = live.as_ref().and_then(|cache| cache.batches.get(index));
            let (vertices, indices) = if let Some(batch) = cached {
                (&batch.vertices, &batch.indices)
            } else {
                self.mesh
                    .update(stroke, samples, range, frame.aa, !use_paper);
                set_vertices(
                    &self.mesh,
                    &mut self.vertices,
                    rgb,
                    stroke.opacity,
                    scale,
                    origin,
                    use_paper,
                );
                (&self.vertices, &self.mesh.indices)
            };
            #[cfg(test)]
            {
                self.submitted_indices += indices.len();
            }
            submit_ribbon(frame, region, paper, vertices, indices, &mut self.queued)?;
            if cached.is_none()
                && let Some(cache) = &mut live
                && index < LIVE_PREFIX_BATCHES
                && through_neighbor <= samples.len()
            {
                cache
                    .samples
                    .extend_from_slice(&samples[cache.samples.len()..through_neighbor]);
                cache.batches.push(RibbonBatch {
                    vertices: std::mem::take(&mut self.vertices),
                    indices: std::mem::take(&mut self.mesh.indices),
                });
            }
        }
        Ok(())
    }

    fn ensure_paper_texture(&mut self, renderer: &Renderer) -> bool {
        if self.paper.is_none() && !self.paper_unavailable && renderer.name != "software" {
            let create = || -> Result<Texture, String> {
                let texture = Texture::new(
                    renderer,
                    [PAPER_SIZE; 2],
                    SDL_TEXTUREACCESS_STATIC,
                    SDL_BLENDMODE_BLEND,
                )?;
                let mut pixels = Vec::with_capacity((PAPER_SIZE * PAPER_SIZE * 4) as usize);
                for y in 0..PAPER_SIZE {
                    for x in 0..PAPER_SIZE {
                        pixels.extend([
                            255,
                            255,
                            255,
                            (255. * geometry::paper_density(x, y)).round() as u8,
                        ]);
                    }
                }
                texture.update_rgba8(&pixels)?;
                Ok(texture)
            };
            self.paper = create().ok();
            self.paper_unavailable = self.paper.is_none();
        }
        self.paper.is_some()
    }

    fn ensure_marker_texture(&mut self, renderer: &Renderer, required: [i32; 2]) -> bool {
        let required =
            required.map(|size| (size.min(MARKER_TILE) as u32).next_power_of_two() as i32);
        let current = self
            .marker_mask
            .as_ref()
            .map_or([0; 2], Texture::dimensions);
        if !self.marker_unavailable && (current[0] < required[0] || current[1] < required[1]) {
            let size = std::array::from_fn(|axis| current[axis].max(required[axis]));
            match Texture::new(
                renderer,
                size,
                SDL_TEXTUREACCESS_TARGET,
                SDL_BLENDMODE_BLEND,
            ) {
                Ok(mask) => self.marker_mask = Some(mask),
                Err(_) => self.marker_unavailable = true,
            }
        }
        self.marker_mask.is_some()
    }

    fn marker(
        &mut self,
        frame: &Frame<'_>,
        stroke: &Stroke,
        region: Option<InkClip>,
        white: f32,
        [rect, visible]: [SDL_Rect; 2],
        input: RibbonInput<'_>,
    ) -> Result<(), String> {
        let renderer = frame.renderer;
        let samples = input.borrowed_samples.unwrap_or(&self.samples);
        let rgb = frame.color.map(stroke.color.output_rgb(renderer.extended));
        let mask = self.marker_mask.as_ref().ok_or("Missing marker mask")?;
        let size @ [tile_width, tile_height] = mask.dimensions();
        let [left, top, right, bottom] = [rect.x, rect.y, rect.x + rect.w, rect.y + rect.h];
        let margin = stroke.width + frame.aa;
        mask.set_modulation(rgb, stroke.opacity)?;
        let (origin, scale, clip) = region
            .map_or(([0; 2], frame.scale, frame.clip.as_ref()), |region| {
                (region.origin, [1.; 2], None)
            });
        // Restrict iteration without moving the original mask grid.
        let software = renderer.name == "software";
        let visible = if software && let [point] = samples {
            let bounds = Bounds::between(*point, *point).padded(stroke.radius(*point) + frame.aa);
            pixel_rect(bounds, frame.pixels, frame.scale)
                .and_then(|pixels| pixel_intersection(visible, pixels))
                .unwrap_or(visible)
        } else {
            visible
        };
        let first_x = left + (visible.x - left) / tile_width * tile_width;
        let first_y = top + (visible.y - top) / tile_height * tile_height;
        renderer.with_pixel_scale_and_clip(scale, clip, || {
            for y in (first_y..visible.y + visible.h).step_by(tile_height as usize) {
                for x in (first_x..visible.x + visible.w).step_by(tile_width as usize) {
                    let cell = SDL_Rect {
                        x,
                        y,
                        w: (right - x).min(tile_width),
                        h: (bottom - y).min(tile_height),
                    };
                    let Some(covered) = pixel_intersection(cell, visible) else {
                        continue;
                    };
                    let draw = if software { covered } else { cell };
                    // Preserve the original mask grid and vertex origin.
                    // On software, rasterize and composite only the visible
                    // portion of the cell rather than clearing/blitting it all.
                    let local = SDL_Rect {
                        x: draw.x - x,
                        y: draw.y - y,
                        ..draw
                    };
                    let mut painted = software.then(|| MarkerCoverage::new(local));
                    let skip = segment_skip(
                        InkClip::new(covered, [x, y], frame.scale).bounds,
                        samples,
                        input.blocks,
                        margin,
                    );
                    let mut ranges =
                        geometry::mesh_ranges(samples.len(), MESH_SEGMENTS, Some(skip)).peekable();
                    if ranges.peek().is_none() {
                        continue;
                    }
                    // Accumulate full coverage in the unit-scale mask; tint and apply opacity once.
                    self.queued = 0;
                    renderer.with_target(mask, || {
                        let clear = [1., 1., 1., 0.];
                        let crop = (software
                            && (local.x != 0 || local.y != 0 || [local.w, local.h] != size))
                            .then_some(local);
                        // SDL stores each target's clip independently. Set it
                        // on entry; switching targets restores the parent view.
                        if software {
                            renderer.try_set_clip_rect(crop.as_ref())?;
                        }
                        if crop.is_some() {
                            renderer.replace_rect(&float_rect(local), clear)?;
                        } else {
                            renderer.clear(clear)?;
                        }
                        for range in ranges {
                            self.mesh.update(stroke, samples, range, frame.aa, false);
                            set_vertices(
                                &self.mesh,
                                &mut self.vertices,
                                [1.; 3],
                                1.,
                                frame.scale,
                                [x, y],
                                false,
                            );
                            if let Some(painted) = &mut painted {
                                painted.include(&self.vertices, &self.mesh.indices);
                            }
                            #[cfg(test)]
                            {
                                self.submitted_indices += self.mesh.indices.len();
                            }
                            submit_marker(
                                renderer,
                                (size, crop),
                                &self.vertices,
                                &mut self.mesh.indices,
                                &mut self.queued,
                            )?;
                        }
                        Ok(())
                    })?;
                    self.queued = 0;
                    renderer.with_color_scale(white, || {
                        let blend = |source: SDL_Rect| {
                            let src = float_rect(source);
                            let dst = SDL_FRect {
                                x: (x - origin[0] + source.x) as f32,
                                y: (y - origin[1] + source.y) as f32,
                                ..src
                            };
                            mask.draw(renderer, Some(&src), Some(&dst))
                        };
                        painted.map_or_else(|| blend(local), |painted| painted.blend(blend))
                    })?;
                }
            }
            Ok(())
        })
    }
}

// Bound the tinted blit in each band of the existing software mask.
const MARKER_BAND_ROWS: i32 = 32;

struct MarkerCoverage {
    clip: SDL_Rect,
    bands: [Option<SDL_Rect>; (MARKER_TILE / MARKER_BAND_ROWS) as usize],
}

impl MarkerCoverage {
    fn new(clip: SDL_Rect) -> Self {
        Self {
            clip,
            bands: [None; (MARKER_TILE / MARKER_BAND_ROWS) as usize],
        }
    }

    fn include(&mut self, vertices: &[SDL_Vertex], indices: &[u32]) {
        let SDL_Rect { x, y, w, h } = self.clip;
        for triangle in indices.as_chunks::<3>().0 {
            // The software renderer truncates vertices before rasterization.
            let points = triangle.map(|index| {
                let point = vertices[index as usize].position;
                [point.x as i32, point.y as i32]
            });
            let [[ax, ay], [bx, by], [cx, cy]] = points;
            let top = ay.min(by).min(cy).clamp(y, y + h);
            let bottom = ay.max(by).max(cy).clamp(y, y + h);
            let left = ax.min(bx).min(cx).saturating_sub(1).clamp(x, x + w);
            let right = ax.max(bx).max(cx).saturating_add(1).clamp(x, x + w);
            if top >= bottom || left >= right {
                continue;
            }
            let first = top / MARKER_BAND_ROWS;
            let last = (bottom - 1) / MARKER_BAND_ROWS;
            // Short triangles already have a tight horizontal extent.
            let edges = (last - first >= 2 && right - left > 2 * MARKER_BAND_ROWS)
                .then(|| points.map(|point| point.map(f64::from)));
            for band in first..=last {
                let top = top.max(band * MARKER_BAND_ROWS);
                let bottom = bottom.min((band + 1) * MARKER_BAND_ROWS);
                let Some((left, width)) = edges.map_or(Some((left, right - left)), |points| {
                    triangle_strip(points, top, bottom, left, right)
                }) else {
                    continue;
                };
                let span = &mut self.bands[band as usize];
                let (left, right, top, bottom) =
                    span.map_or((left, left + width, top, bottom), |rect| {
                        (
                            left.min(rect.x),
                            (left + width).max(rect.x + rect.w),
                            top.min(rect.y),
                            bottom.max(rect.y + rect.h),
                        )
                    });
                *span = Some(SDL_Rect {
                    x: left,
                    y: top,
                    w: right - left,
                    h: bottom - top,
                });
            }
        }
    }

    fn blend(&self, mut blit: impl FnMut(SDL_Rect) -> Result<(), String>) -> Result<(), String> {
        let mut pending: Option<SDL_Rect> = None;
        for rect in self.bands.iter().copied().flatten() {
            if let Some(previous) = &mut pending
                && previous.x == rect.x
                && previous.w == rect.w
                && previous.y + previous.h == rect.y
            {
                previous.h += rect.h;
            } else if let Some(previous) = pending.replace(rect) {
                blit(previous)?;
            }
        }
        pending.map_or(Ok(()), blit)
    }
}

fn segment_skip<'a>(
    bounds: Bounds,
    samples: &'a [Point],
    blocks: &'a [StrokeBounds],
    margin: f32,
) -> impl Fn(usize) -> usize + 'a {
    move |segment| {
        if segment.is_multiple_of(STROKE_BLOCK_SEGMENTS)
            && blocks
                .get(segment / STROKE_BLOCK_SEGMENTS)
                .is_some_and(|block| !bounds.intersects(block.path.padded(margin)))
        {
            return STROKE_BLOCK_SEGMENTS;
        }
        let [a, b] = [samples[segment], samples[segment + 1]];
        let segment = Bounds::between(a, b).padded(margin);
        usize::from(!bounds.intersects(segment))
    }
}

fn marker_rect(
    frame: &Frame<'_>,
    samples: &[Point],
    blocks: &[StrokeBounds],
    margin: f32,
) -> Option<SDL_Rect> {
    let bounds = blocks
        .iter()
        .map(|block| block.path)
        .reduce(Bounds::union)
        .or_else(|| Bounds::points(samples.iter().copied()))?;
    pixel_rect(bounds.padded(margin), frame.pixels, frame.scale)
}

fn set_vertices(
    mesh: &Mesh,
    vertices: &mut Vec<SDL_Vertex>,
    rgb: [f32; 3],
    opacity: f32,
    scale: [f32; 2],
    origin: [i32; 2],
    paper: bool,
) {
    vertices.clear();
    vertices.extend(mesh.vertices.iter().map(|v| {
        let [x, y] = v.xy;
        let uv = if paper {
            [x / PAPER_SIZE as f32, y / PAPER_SIZE as f32]
        } else {
            [0.; 2]
        };
        SDL_Vertex {
            position: SDL_FPoint {
                x: x * scale[0] - origin[0] as f32,
                y: y * scale[1] - origin[1] as f32,
            },
            color: SDL_FColor {
                r: rgb[0],
                g: rgb[1],
                b: rgb[2],
                a: opacity * v.coverage,
            },
            tex_coord: SDL_FPoint { x: uv[0], y: uv[1] },
        }
    }));
}

/// Long, oblique software triangles are expensive: SDL allocates and
/// scans their entire bounding rectangle. Clip only those triangles into
/// narrow strips, keeping the original vertices, interpolation and order.
/// SDL's rectangle-pair optimization remains intact for axis-aligned
/// triangles. The ordinary fast path needs no extra mesh or texture.
fn submit_ribbon(
    frame: &Frame<'_>,
    region: Option<InkClip>,
    texture: Option<&Texture>,
    vertices: &[SDL_Vertex],
    indices: &[u32],
    queued: &mut usize,
) -> Result<(), String> {
    // A full 1080p frame can contain a triangle above the banding limit.
    // Keep the same submission rules for tile and damage-clip boundaries.
    let surface_limit = if region.is_some() || frame.clip.is_some() {
        SOFTWARE_CLIPPED_SURFACE_PIXELS
    } else {
        SOFTWARE_TRIANGLE_PIXELS
    };
    if texture.is_none()
        && frame.renderer.name == "software"
        && (region.is_some() || frame.scale == [1.; 2])
        && i64::from(frame.pixels[0]) * i64::from(frame.pixels[1]) > surface_limit
    {
        let renderer = frame.renderer;
        let opaque = vertices.iter().all(|vertex| vertex.color.a == 1.);
        return renderer.with_opaque_geometry(opaque, || {
            submit_banded(
                renderer,
                (
                    frame.pixels,
                    region.map(|region| region.pixels).or(frame.clip),
                ),
                vertices,
                indices,
                queued,
                SOFTWARE_TRIANGLE_PIXELS,
            )
        });
    }
    submit(frame.renderer, texture, vertices, indices, queued)
}

fn submit_banded(
    renderer: &Renderer,
    ([width, height], clip): ([i32; 2], Option<SDL_Rect>),
    vertices: &[SDL_Vertex],
    indices: &[u32],
    queued: &mut usize,
    limit: i64,
) -> Result<(), String> {
    let surface = SDL_Rect {
        x: 0,
        y: 0,
        w: width,
        h: height,
    };
    let Some(visible) = clip.map_or(Some(surface), |clip| pixel_intersection(surface, clip)) else {
        return Ok(());
    };
    if rect_area(visible) <= limit {
        return submit_geometry(renderer, GeometryTexture::Solid, vertices, indices, queued);
    }
    let mut current_clip = clip;
    let mut submit = |next_clip, indices: &[u32]| {
        if indices.is_empty() {
            return Ok(());
        }
        if current_clip != next_clip {
            current_clip = next_clip;
            renderer.try_set_clip_rect(current_clip.as_ref())?;
        }
        submit_geometry(renderer, GeometryTexture::Solid, vertices, indices, queued)
    };
    let result = (|| {
        let mut first = 0;
        for (index, triangle) in indices.as_chunks::<3>().0.iter().enumerate() {
            let [a, b, c] = triangle.map(|index| &vertices[index as usize]);
            // SDL only merges uniformly colored rectangle pairs.
            let uniform = a.color.a == b.color.a && b.color.a == c.color.a;
            let [a, b, c] = [a.position, b.position, c.position];
            if uniform
                && (a.x == b.x || b.x == c.x || c.x == a.x)
                && (a.y == b.y || b.y == c.y || c.y == a.y)
            {
                continue;
            }
            let left = (a.x.min(b.x).min(c.x) as i32).clamp(visible.x, visible.x + visible.w);
            let right = (a.x.max(b.x).max(c.x) as i32).clamp(visible.x, visible.x + visible.w);
            let top = (a.y.min(b.y).min(c.y) as i32).clamp(visible.y, visible.y + visible.h);
            let bottom = (a.y.max(b.y).max(c.y) as i32).clamp(visible.y, visible.y + visible.h);
            // These triangles have no software pixels inside the clip.
            if left == right || top == bottom {
                let offset = index * 3;
                submit(clip, &indices[first..offset])?;
                first = offset + 3;
                continue;
            }
            if i64::from(right - left) * i64::from(bottom - top) <= limit {
                continue;
            }
            let offset = index * 3;
            submit(clip, &indices[first..offset])?;
            // SDL truncates vertices; intersect integer edges and pad for rounding.
            let points = [a, b, c].map(|p| [f64::from(p.x as i32), f64::from(p.y as i32)]);
            let [[ax, ay], [bx, by], [cx, cy]] = points;
            let twice_area = ((bx - ax) * (cy - ay) - (by - ay) * (cx - ax)).abs();
            let width = ax.max(bx).max(cx) - ax.min(bx).min(cx);
            let height = ay.max(by).max(cy) - ay.min(by).min(cy);
            // Extra SDL submissions pay off for shallow triangles spanning
            // thousands of pixels, where each wide strip still contains mostly air.
            let band_rows = if right - left > 1024
                && width >= height * 4.
                && twice_area * 4. < width * height
            {
                SOFTWARE_THIN_TRIANGLE_BAND_ROWS
            } else {
                SOFTWARE_TRIANGLE_BAND_ROWS
            };
            let max_rows = (limit / i64::from(right - left)).clamp(1, i64::from(band_rows)) as i32;
            let rows = ((bottom - top) / 4).clamp(1, max_rows);
            for y in (top..bottom).step_by(rows as usize) {
                let end = (y + rows).min(bottom);
                let Some((x, w)) = triangle_strip(points, y, end, left, right) else {
                    continue;
                };
                submit(
                    Some(SDL_Rect {
                        x,
                        y,
                        w,
                        h: end - y,
                    }),
                    triangle,
                )?;
            }
            first = offset + 3;
        }
        submit(clip, &indices[first..])
    })();
    // Consecutive banded triangles can go directly to the next strip.
    // Restore the original clip before any ordinary draw or on exit.
    if result.is_err() || current_clip != clip {
        result.and(renderer.try_set_clip_rect(clip.as_ref()))
    } else {
        result
    }
}

fn triangle_strip(
    [a, b, c]: [[f64; 2]; 3],
    top: i32,
    bottom: i32,
    left: i32,
    right: i32,
) -> Option<(i32, i32)> {
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    for ([ax, ay], [bx, by]) in [(a, b), (b, c), (c, a)] {
        let y0 = ay.min(by).max(f64::from(top));
        let y1 = ay.max(by).min(f64::from(bottom));
        if y0 > y1 {
            continue;
        }
        let xs = if ay == by {
            [ax, bx]
        } else {
            [y0, y1].map(|y| ax + (bx - ax) * (y - ay) / (by - ay))
        };
        min = min.min(xs[0]).min(xs[1]);
        max = max.max(xs[0]).max(xs[1]);
    }
    let x0 = (min.floor() as i32).saturating_sub(1).clamp(left, right);
    let x1 = (max.ceil() as i32).saturating_add(1).clamp(left, right);
    (x1 > x0).then_some((x0, x1 - x0))
}

fn submit(
    renderer: &Renderer,
    texture: Option<&Texture>,
    vertices: &[SDL_Vertex],
    indices: &[u32],
    queued: &mut usize,
) -> Result<(), String> {
    if indices.is_empty() {
        return Ok(());
    }
    // Only a wholly opaque, untextured mesh can skip source-over.
    let opaque = texture.is_none()
        && renderer.name == "software"
        && vertices.iter().all(|vertex| vertex.color.a == 1.);
    let texture = texture.map_or(GeometryTexture::Solid, GeometryTexture::Ink);
    renderer.with_opaque_geometry(opaque, || {
        submit_geometry(renderer, texture, vertices, indices, queued)
    })
}

/// The software marker mask is white throughout. Opaque white triangles
/// can overwrite it without allocating SDL's per-triangle blend surface.
/// Keep the relative order of all partially transparent triangles (their
/// integer alpha rounding is order-sensitive); opaque coverage saturates
/// the mask, so opaque triangles may be painted last.
fn submit_marker(
    renderer: &Renderer,
    target: ([i32; 2], Option<SDL_Rect>),
    vertices: &[SDL_Vertex],
    indices: &mut [u32],
    queued: &mut usize,
) -> Result<(), String> {
    if renderer.name != "software" {
        return submit(renderer, None, vertices, indices, queued);
    }
    let (triangles, _) = indices.as_chunks_mut::<3>();
    let mut edge_count = 0;
    for i in 0..triangles.len() {
        if triangles[i]
            .iter()
            .any(|&index| vertices[index as usize].color.a != 1.)
        {
            if edge_count != i {
                triangles.swap(edge_count, i);
            }
            edge_count += 1;
        }
    }
    let (edges, core) = indices.split_at(edge_count * 3);
    for (indices, opaque) in [(edges, false), (core, true)] {
        if indices.is_empty() {
            continue;
        }
        renderer.with_opaque_geometry(opaque, || {
            submit_banded(
                renderer,
                target,
                vertices,
                indices,
                queued,
                SOFTWARE_TRIANGLE_PIXELS / 4,
            )
        })?;
    }
    Ok(())
}

fn submit_geometry(
    renderer: &Renderer,
    texture: GeometryTexture<'_>,
    vertices: &[SDL_Vertex],
    indices: &[u32],
    queued: &mut usize,
) -> Result<(), String> {
    for batch in indices.chunks(GEOMETRY_BATCH) {
        if *queued + batch.len() > GEOMETRY_BATCH {
            renderer.flush()?;
            *queued = 0;
        }
        renderer.geometry(texture, vertices, batch)?;
        *queued += batch.len();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::touch_tests::app;

    type TestResult = Result<(), String>;

    struct TestCanvas {
        renderer: TestRenderer,
        pixels: [i32; 2],
        color: ColorManager,
    }
    impl TestCanvas {
        fn new(size: [i32; 2]) -> Result<Self, String> {
            Self::from_surface(TestSurface::new(size)?)
        }
        fn from_surface(surface: TestSurface) -> Result<Self, String> {
            let pixels = surface.size();
            let renderer = surface.software_renderer()?;
            Ok(Self {
                renderer,
                pixels,
                color: ColorManager::default(),
            })
        }
        fn frame(&self) -> Frame<'_> {
            Frame {
                renderer: &self.renderer,
                color: &self.color,
                pixels: self.pixels,
                scale: [1.; 2],
                aa: 0.8,
                texture_budget: MAX_INK_TEXTURE_BYTES,
                clip: None,
                base: InkBase::Other,
            }
        }
        fn pixel(&self, x: i32, y: i32) -> Result<[u8; 4], String> {
            self.renderer.pixel(x, y)
        }
        fn pixels(&self) -> Result<Vec<[u8; 4]>, String> {
            self.renderer.pixels()
        }
        fn history(&self, ink: &mut Ink, app: &mut App) -> TestResult {
            self.renderer.clear([0.; 4])?;
            ink.committed(&self.frame(), app)
        }
        fn replay(&self, painter: &mut StrokePainter, app: &App) -> TestResult {
            self.renderer.clear([0.; 4])?;
            painter.queued = 0;
            painter.history(&self.frame(), app, 0, None, 1.)
        }
    }

    #[test]
    fn empty_page_releases_stroke_scratch_buffers() {
        let app = app();
        let mut ink = Ink::default();
        ink.painter.samples.reserve(1024);
        ink.painter.mesh.vertices.reserve(1024);
        ink.painter.mesh.indices.reserve(4096);
        ink.painter.vertices.reserve(1024);
        ink.live.samples.reserve(1024);

        ink.release_unused_layer(&app);

        assert_eq!(ink.painter.samples.capacity(), 0);
        assert_eq!(ink.painter.mesh.vertices.capacity(), 0);
        assert_eq!(ink.painter.mesh.indices.capacity(), 0);
        assert_eq!(ink.painter.vertices.capacity(), 0);
        assert_eq!(ink.live.samples.capacity(), 0);
    }

    fn commit(app: &mut App, tool: Tool, rgb: [u8; 3], points: &[[f32; 2]]) {
        app.history.active = Some(Stroke {
            tool,
            color: InkColor::from_rgb8(rgb),
            points: points
                .iter()
                .map(|&[x, y]| Point::new(x, y, 1., [0.; 2]))
                .collect(),
            ..Stroke::default()
        });
        app.history.commit();
    }

    fn profiled_pen_strokes(scale: f32) -> impl Iterator<Item = Stroke> {
        (0..24).map(move |row| Stroke {
            color: InkColor::from_rgb8([80, 160, 240]),
            width: 4. * scale,
            opacity: 0.8,
            pressure_enabled: true,
            points: (0..512)
                .map(|i| {
                    Point::new(
                        (40. + 2. * i as f32) * scale,
                        (40. + 30. * row as f32 + 8. * (i as f32 / 8.).sin()) * scale,
                        (i % 100) as f32 / 100.,
                        [0.; 2],
                    )
                })
                .collect(),
            ..Stroke::default()
        })
    }

    fn profile_sizes() -> &'static [[i32; 2]] {
        match std::env::var("OVERINK_PROFILE_SIZE").as_deref() {
            Ok("1080p") => &[[1920, 1080]],
            Ok("4k") => &[[3840, 2160]],
            Ok("8k") => &[[7680, 4320]],
            Ok("16k") => &[[15360, 8640]],
            _ => &[[1920, 1080], [3840, 2160]],
        }
    }

    fn profile_frames(
        [width, height]: [i32; 2],
        scenario: &str,
        frames: u32,
        mut draw: impl FnMut(u32) -> TestResult,
    ) -> TestResult {
        let mut total = Duration::ZERO;
        let mut max = Duration::ZERO;
        let mut first = Duration::ZERO;
        for i in 0..frames + 2 {
            let start = Instant::now();
            draw(i)?;
            let elapsed = start.elapsed();
            if i == 0 {
                first = elapsed;
            } else if i >= 2 {
                total += elapsed;
                max = max.max(elapsed);
            }
        }
        println!(
            "PROFILE,{width},{height},{scenario},{frames},{:.3},{:.3},{:.3}",
            total.as_secs_f64() * 1000. / f64::from(frames),
            max.as_secs_f64() * 1000.,
            first.as_secs_f64() * 1000.,
        );
        Ok(())
    }

    // Opt-in CPU profiling fixture. Compare direct and indexed replay with
    // the production committed-ink cache on the same software surface.
    // Timed frames include SDL submission/present, but not fixture creation.
    #[test]
    #[ignore = "software renderer profiling workload"]
    fn profile_software_ink() -> TestResult {
        for &[width, height] in profile_sizes() {
            let frames: u32 = if width >= 7680 { 12 } else { 90 };
            let canvas = TestCanvas::new([width, height])?;
            let mut app = app();
            let scale = width as f32 / 1920.;
            for stroke in profiled_pen_strokes(scale) {
                app.history.append(std::iter::once(stroke));
            }
            for i in 0..512 {
                app.laser_sample(
                    1,
                    Point::new(
                        (40. + 2. * i as f32) * scale,
                        (900. + 20. * (i as f32 / 16.).sin()) * scale,
                        1.,
                        [0.; 2],
                    ),
                    i == 0,
                );
            }
            let now = Instant::now();
            app.input.prune_laser(now);
            for scenario in [
                "prepared",
                "indexed",
                "cached",
                "ordinary_blend",
                "ordinary",
                "laser",
            ] {
                let background = if matches!(scenario, "ordinary_blend" | "ordinary") {
                    ORDINARY_BACKGROUND
                } else {
                    [0.; 4]
                };
                let frame = Frame {
                    base: match scenario {
                        "ordinary" => InkBase::Ordinary,
                        "ordinary_blend" => InkBase::Other,
                        _ => InkBase::Transparent,
                    },
                    ..canvas.frame()
                };
                let mut ink = Ink::default();
                profile_frames([width, height], scenario, frames, |i| {
                    canvas.renderer.clear(background)?;
                    ink.painter.queued = 0;
                    match scenario {
                        "prepared" => {
                            for stroke in app.history.strokes() {
                                ink.painter.stroke(&frame, stroke)?;
                            }
                        }
                        "indexed" => ink.painter.history(&frame, &app, 0, None, 1.)?,
                        "cached" | "ordinary_blend" | "ordinary" => {
                            ink.committed(&frame, &mut app)?;
                        }
                        _ => ink.paint_laser(
                            &frame,
                            &app,
                            now + Duration::from_millis(u64::from(i.saturating_sub(1)) * 8),
                        )?,
                    }
                    canvas.renderer.present()?;

                    if i < 2
                        && width < 7680
                        && matches!(scenario, "cached" | "ordinary_blend" | "ordinary")
                        && ink.layer.is_none()
                    {
                        return Err("The software renderer did not create the ink cache".into());
                    }
                    Ok(())
                })?;
                assert!(ink.cached_bytes() <= frame.texture_budget);
                println!(
                    "INK_BYTES,{width},{height},{scenario},{}",
                    ink.cached_bytes()
                );
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "software surface baseline"]
    fn profile_software_surface() -> TestResult {
        let canvas = TestCanvas::new(profile_sizes()[0])?;
        canvas.renderer.clear([0.; 4])?;
        canvas.renderer.present()?;
        std::hint::black_box(canvas);
        Ok(())
    }

    fn diagonal_geometry(frame: &Frame<'_>) -> (Vec<SDL_Vertex>, Vec<u32>) {
        let [width, height] = frame.pixels;
        let stroke = Stroke {
            width: 18.,
            points: [
                Point::new(12.5, 12.5, 1., [0.; 2]),
                Point::new(width as f32 - 12.5, height as f32 - 12.5, 1., [0.; 2]),
            ]
            .to_vec(),
            ..Stroke::default()
        };
        let mesh = geometry::mesh(&stroke, frame.aa);
        let mut vertices = Vec::new();
        set_vertices(
            &mesh,
            &mut vertices,
            [0.2, 0.6, 0.8],
            stroke.opacity,
            [1.; 2],
            [0; 2],
            false,
        );
        (vertices, mesh.indices)
    }

    #[test]
    fn full_hd_software_diagonal_matches_unbanded_pixels() -> TestResult {
        let canvas = TestCanvas::new([1920, 1080])?;
        let frame = canvas.frame();
        let (vertices, indices) = diagonal_geometry(&frame);
        canvas.renderer.clear([0.; 4])?;
        let mut queued = 0;
        submit_ribbon(&frame, None, None, &vertices, &indices, &mut queued)?;
        assert!(queued > indices.len());
        let banded = canvas.pixels()?;
        canvas.renderer.clear([0.; 4])?;
        submit(frame.renderer, None, &vertices, &indices, &mut 0)?;
        assert!(canvas.pixels()? == banded);
        Ok(())
    }

    // A thin screen-spanning diagonal used to reserve almost an entire
    // second surface inside SDL for every blended triangle.
    #[test]
    #[ignore = "large software diagonal profiling workload"]
    fn profile_software_diagonal() -> TestResult {
        for &[width, height] in profile_sizes() {
            let canvas = TestCanvas::new([width, height])?;
            let frame = canvas.frame();
            let (vertices, indices) = diagonal_geometry(&frame);
            let reference = std::env::var_os("OVERINK_PROFILE_DIAGONAL_REFERENCE").is_some();
            profile_frames([width, height], "diagonal", 4, |_| {
                canvas.renderer.clear([0.; 4])?;
                if reference {
                    submit(frame.renderer, None, &vertices, &indices, &mut 0)?;
                } else {
                    submit_ribbon(&frame, None, None, &vertices, &indices, &mut 0)?;
                }
                canvas.renderer.present()?;
                Ok(())
            })?;
            assert!(canvas.pixel(width / 2, height / 2)?[3] > 0);
        }
        Ok(())
    }

    #[test]
    #[ignore = "large software renderer profiling workload"]
    fn profile_software_stress() -> TestResult {
        let [width, height] = profile_sizes()[0];
        let scale = width as f32 / 7680.;
        let canvas = TestCanvas::new([width, height])?;
        let frame = canvas.frame();
        let mut app = app();
        // Spread thin strokes over the entire surface, including the bottom
        // rows that previously exceeded the band planner's limit.
        for (row, mut stroke) in profiled_pen_strokes(1.).enumerate() {
            for point in &mut stroke.points {
                point.x *= 6. * scale;
                point.y = (row as f32 + 0.5) * height as f32 / 24. + (point.y % 8.);
            }
            app.history.append(std::iter::once(stroke));
        }
        let mut ink = Ink::default();
        for scenario in [
            "sparse",
            "dense_mixed",
            "long_active",
            "erase_repair",
            "undo_redo",
            "clear",
        ] {
            let frames: u32 = match scenario {
                "sparse" => 30,
                "dense_mixed" | "long_active" => 12,
                _ => 4,
            };
            if scenario == "dense_mixed" {
                for tool in [Tool::Pen, Tool::Pencil, Tool::Marker] {
                    app.history.append(std::iter::once(Stroke {
                        tool,
                        color: InkColor::from_rgb8([80, 160, 240]),
                        width: 24.,
                        opacity: 0.4,
                        points: (0..2048)
                            .map(|i| {
                                let x = 64. + (i % 128) as f32 * 59.;
                                let y = 64. + (i / 128) as f32 * 270.;
                                Point::new(x * scale, y * scale, 1., [0.; 2])
                            })
                            .collect(),
                        ..Stroke::default()
                    }));
                }
            }
            if scenario == "long_active" {
                app.history.active = Some(Stroke {
                    tool: Tool::Pencil,
                    color: InkColor::from_rgb8([180, 80, 140]),
                    width: 16.,
                    points: (0..4096)
                        .map(|i| {
                            let x = 64. + (i % 256) as f32 * 29.;
                            let y = 100. + (i / 256) as f32 * 250.;
                            Point::new(x * scale, y * scale, 1., [0.; 2])
                        })
                        .collect(),
                    ..Stroke::default()
                });
            }
            if scenario == "erase_repair" {
                app.history.commit();
            } else if scenario == "clear" {
                app.history.clear();
            }
            profile_frames([width, height], scenario, frames, |i| {
                if scenario == "erase_repair" {
                    app.erase_sample(
                        1,
                        Point::new((64. + i as f32 * 59.) * scale, 64. * scale, 1., [0.; 2]),
                    );
                    app.commit_erase(1);
                } else if scenario == "undo_redo" {
                    if i.is_multiple_of(2) {
                        app.history.undo();
                    } else {
                        app.history.redo();
                    }
                }
                canvas.renderer.clear([0.; 4])?;
                ink.painter.queued = 0;
                ink.committed(&frame, &mut app)?;
                if let Some(stroke) = &app.history.active {
                    ink.painter.distinct_path(
                        &frame,
                        stroke,
                        None,
                        1.,
                        &[],
                        Some(&mut ink.live),
                    )?;
                }
                canvas.renderer.present()?;
                assert!(ink.cached_bytes() <= frame.texture_budget);
                if scenario == "sparse" {
                    assert!(ink.cached_bytes() > 0, "Sparse ink must fit the budget");
                }
                ink.release_unused_layer(&app);
                if scenario == "clear" {
                    assert_eq!(ink.cached_bytes(), 0);
                    assert!(ink.painter.marker_mask.is_none());
                    assert_eq!(ink.painter.samples.capacity(), 0);
                    assert_eq!(ink.painter.vertices.capacity(), 0);
                    assert!(ink.live.batches.is_empty());
                }
                Ok(())
            })?;
            println!(
                "INK_BYTES,{width},{height},{scenario},{}",
                ink.cached_bytes()
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "software marker profiling workload"]
    fn profile_software_marker() -> TestResult {
        for &[width, height] in profile_sizes() {
            let frames: u32 = if width >= 7680 { 12 } else { 90 };
            let canvas = TestCanvas::new([width, height])?;
            let scale = width as f32 / 1920.;
            let mut stroke = profiled_pen_strokes(scale)
                .next()
                .ok_or("Missing profiling stroke")?;
            stroke.tool = Tool::Marker;
            stroke.width = 18. * scale;
            stroke.opacity = 0.4;
            for scenario in ["marker_prepared", "marker_borrowed"] {
                let mut painter = StrokePainter::default();
                profile_frames([width, height], scenario, frames, |_| {
                    canvas.renderer.clear([0.; 4])?;
                    painter.queued = 0;
                    if scenario == "marker_prepared" {
                        painter.stroke(&canvas.frame(), &stroke)?;
                    } else {
                        painter.distinct_path(&canvas.frame(), &stroke, None, 1., &[], None)?;
                    }
                    canvas.renderer.present()?;
                    Ok(())
                })?;
            }
        }
        Ok(())
    }

    #[test]
    fn opaque_mesh_matches_blended_software_geometry() -> TestResult {
        let canvas = TestCanvas::new([180, 144])?;
        let mut stroke = Stroke {
            width: 11.,
            opacity: 1.,
            points: [
                [20.25, 30.75],
                [90.75, 80.5],
                [40.5, 70.25],
                [140.25, 120.5],
            ]
            .map(|[x, y]| Point::new(x, y, 1., [0.; 2]))
            .to_vec(),
            ..Stroke::default()
        };
        let mut vertices = Vec::new();
        for (opacity, aa) in [(1., 0.), (1., 0.8), (0.5, 0.8)] {
            stroke.opacity = opacity;
            let mesh = geometry::mesh(&stroke, aa);
            set_vertices(
                &mesh,
                &mut vertices,
                [0.2, 0.6, 0.8],
                opacity,
                [1.; 2],
                [0; 2],
                false,
            );
            for background in [ORDINARY_BACKGROUND, [0.3, 0.1, 0.4, 0.7]] {
                canvas.renderer.clear(background)?;
                canvas
                    .renderer
                    .geometry(GeometryTexture::Solid, &vertices, &mesh.indices)?;
                let expected = canvas.pixels()?;
                canvas.renderer.clear(background)?;
                submit(&canvas.renderer, None, &vertices, &mesh.indices, &mut 0)?;
                assert_eq!(canvas.pixels()?, expected);
            }
        }
        Ok(())
    }

    #[test]
    fn large_software_triangles_match_unbanded_pixels_and_restore_clip() -> TestResult {
        let pixels = [1600, 200];
        let canvas = TestCanvas::new(pixels)?;
        let stroke = Stroke {
            width: 18.,
            points: [
                [-5.5, 10.25],
                [310.75, 193.5],
                [15.25, 185.75],
                [303.5, 10.25],
                [15.25, 10.25],
                [15.25, 185.75],
                [319.75, 131.25],
                [-4.5, 98.5],
            ]
            .map(|[x, y]| Point::new(x * 5., y, 1., [0.; 2]))
            .to_vec(),
            ..Stroke::default()
        };
        let mesh = geometry::mesh(&stroke, 0.8);
        let mut vertices = Vec::new();
        set_vertices(
            &mesh,
            &mut vertices,
            [0.2, 0.6, 0.8],
            stroke.opacity,
            [1.; 2],
            [0; 2],
            false,
        );
        let clip = SDL_Rect {
            x: 17,
            y: 13,
            w: 1565,
            h: 164,
        };
        for clip in [None, Some(clip)] {
            canvas.renderer.clear(ORDINARY_BACKGROUND)?;
            canvas.renderer.try_set_clip_rect(clip.as_ref())?;
            canvas
                .renderer
                .geometry(GeometryTexture::Solid, &vertices, &mesh.indices)?;
            let expected = canvas.pixels()?;
            canvas.renderer.clear(ORDINARY_BACKGROUND)?;
            submit_banded(
                &canvas.renderer,
                (pixels, clip),
                &vertices,
                &mesh.indices,
                &mut 0,
                4096,
            )?;
            assert_eq!(canvas.pixels()?, expected);
            // Drawing after banded submission must still use the original clip.
            canvas.renderer.replace_rect(
                &SDL_FRect {
                    x: 0.,
                    y: 0.,
                    w: pixels[0] as f32,
                    h: 200.,
                },
                [1.; 4],
            )?;
            assert_eq!(canvas.pixel(0, 0)? == [255; 4], clip.is_none());
            assert_eq!(canvas.pixel(100, 100)?, [255; 4]);
        }
        Ok(())
    }

    #[test]
    fn software_bands_skip_triangles_outside_the_clip() -> TestResult {
        let pixels = [256, 128];
        let canvas = TestCanvas::new(pixels)?;
        let vertices = [
            [30., 15.],
            [90., 30.],
            [60., 95.],
            [101., 15.],
            [150., 30.],
            [120., 95.],
            [50., 50.],
            [80., 60.],
            [45., 80.],
        ]
        .map(|[x, y]| SDL_Vertex {
            position: SDL_FPoint { x, y },
            color: SDL_FColor {
                r: 0.25,
                g: 0.5,
                b: 0.75,
                a: 0.5,
            },
            tex_coord: SDL_FPoint { x: 0., y: 0. },
        });
        let clip = SDL_Rect {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        };
        let indices = [0, 1, 2, 3, 4, 5, 6, 7, 8];
        canvas.renderer.clear(ORDINARY_BACKGROUND)?;
        canvas.renderer.try_set_clip_rect(Some(&clip))?;
        canvas
            .renderer
            .geometry(GeometryTexture::Solid, &vertices, &indices)?;
        let expected = canvas.pixels()?;
        canvas.renderer.clear(ORDINARY_BACKGROUND)?;
        let mut queued = 0;
        submit_banded(
            &canvas.renderer,
            (pixels, Some(clip)),
            &vertices,
            &indices,
            &mut queued,
            6000,
        )?;
        assert_eq!(queued, 6);
        assert!(canvas.pixels()? == expected);
        Ok(())
    }

    #[test]
    fn software_marker_core_matches_ordered_blending_at_crossings() -> TestResult {
        let canvas = TestCanvas::new([1024, 768])?;
        let stroke = Stroke {
            tool: Tool::Marker,
            width: 112.,
            opacity: 0.4,
            points: [
                [-10.25, 30.75],
                [210.75, 170.5],
                [20.5, 150.25],
                [220.25, 12.5],
                [30.25, 40.5],
                [200.75, 180.25],
            ]
            .map(|[x, y]| Point::new(x * 4., y * 4., 1., [0.; 2]))
            .to_vec(),
            ..Stroke::default()
        };
        let mut vertices = Vec::new();
        let mut mesh = geometry::mesh(&stroke, 0.8);
        set_vertices(&mesh, &mut vertices, [1.; 3], 1., [1.; 2], [0; 2], false);
        canvas.renderer.clear([1., 1., 1., 0.])?;
        canvas
            .renderer
            .geometry(GeometryTexture::Solid, &vertices, &mesh.indices)?;
        let expected = canvas.pixels()?;
        canvas.renderer.clear([1., 1., 1., 0.])?;
        submit_marker(
            &canvas.renderer,
            (canvas.pixels, None),
            &vertices,
            &mut mesh.indices,
            &mut 0,
        )?;
        assert_eq!(canvas.pixels()?, expected);

        // Modulated strips must produce the same output as blitting the full
        // mask, including antialiasing at strip boundaries and clipped joins.
        let renderer = &canvas.renderer;
        let mask = Texture::new(
            renderer,
            canvas.pixels,
            SDL_TEXTUREACCESS_TARGET,
            SDL_BLENDMODE_BLEND,
        )?;
        renderer.with_target(&mask, || {
            renderer.clear([1., 1., 1., 0.])?;
            renderer.geometry(GeometryTexture::Solid, &vertices, &mesh.indices)
        })?;
        mask.set_modulation([0.3, 0.6, 0.9], stroke.opacity)?;
        let clip = SDL_Rect {
            x: 0,
            y: 0,
            w: canvas.pixels[0],
            h: canvas.pixels[1],
        };
        let mut coverage = MarkerCoverage::new(clip);
        coverage.include(&vertices, &mesh.indices);
        let background = [0.7, 0.8, 0.2, 1.];
        renderer.clear(background)?;
        mask.draw(renderer, None, None)?;
        let full = canvas.pixels()?;
        renderer.clear(background)?;
        coverage.blend(|rect| {
            let rect = float_rect(rect);
            mask.draw(renderer, Some(&rect), Some(&rect))
        })?;
        assert_eq!(canvas.pixels()?, full);
        Ok(())
    }

    #[test]
    fn stable_ribbon_matches_full_raster_after_append_and_pressure_correction() -> TestResult {
        let direct = TestCanvas::new([180, 144])?;
        let incremental = TestCanvas::new([180, 144])?;
        let mut stroke = Stroke {
            width: 2.,
            opacity: 0.6,
            pressure_enabled: true,
            ..Stroke::default()
        };
        for index in 0..2300 {
            let x = (index % 150) as f32 + 12.;
            let y = (index / 150) as f32 * 4. + 12.;
            App::append(
                &mut stroke,
                Point::new(x, y, (index % 17) as f32 / 16., [0.; 2]),
                true,
            );
            App::append(&mut stroke, Point::new(x + 0.02, y, 0.16, [0.; 2]), true);
        }
        assert_eq!(stroke.points.len(), 2300);
        let mut live = LiveRibbon::default();
        let mut painter = StrokePainter::default();
        for step in 0..3 {
            if step == 1 {
                App::append(&mut stroke, Point::new(112., 77., 0.4, [0.; 2]), true);
            }
            if step == 2 {
                stroke.points[1025].pressure = 0.;
            }
            direct.renderer.clear([0.; 4])?;
            StrokePainter::default().stroke(&direct.frame(), &stroke)?;
            incremental.renderer.clear([0.; 4])?;
            painter.queued = 0;
            painter.distinct_path(
                &incremental.frame(),
                &stroke,
                None,
                1.,
                &[],
                Some(&mut live),
            )?;
            assert_eq!(live.batches.len(), 2);
            assert!(painter.samples.is_empty());
            assert_eq!(incremental.pixels()?, direct.pixels()?);
        }
        Ok(())
    }

    #[test]
    fn indexed_history_tracks_replaced_appended_and_erased_pen_strokes() -> TestResult {
        let canvas = TestCanvas::new([112, 72])?;
        let frame = canvas.frame();
        let mut app = app();
        let mut replay = StrokePainter::default();
        for (index, y) in [16., 16., 52., 52.].into_iter().enumerate() {
            if index == 0 || index == 2 {
                app.history.undo();
                commit(&mut app, Tool::Pen, [20, 150, 240], &[[12., y], [95., y]]);
            }
            canvas.replay(&mut replay, &app)?;
            let actual = canvas.pixels()?;
            canvas.renderer.clear([0.; 4])?;
            for stroke in app.history.strokes() {
                StrokePainter::default().stroke(&frame, stroke)?;
            }
            assert_eq!(actual, canvas.pixels()?);
        }
        commit(
            &mut app,
            Tool::Pen,
            [220, 50, 100],
            &[[12., 16.], [95., 16.]],
        );
        canvas.replay(&mut replay, &app)?;
        assert!(canvas.pixel(56, 16)?[3] > 0);
        assert!(canvas.pixel(56, 52)?[3] > 0);
        app.history.undo();
        canvas.replay(&mut replay, &app)?;
        assert_eq!(canvas.pixel(56, 16)?[3], 0);
        assert!(canvas.pixel(56, 52)?[3] > 0);
        app.erase_sample(1, Point::new(56., 52., 1., [0.; 2]));
        canvas.replay(&mut replay, &app)?;
        assert_eq!(canvas.pixel(56, 52)?[3], 0);
        Ok(())
    }

    #[test]
    fn active_marker_borrows_merged_input_samples() -> TestResult {
        let direct = TestCanvas::new([128, 96])?;
        let borrowed = TestCanvas::new([128, 96])?;
        let mut stroke = Stroke {
            tool: Tool::Marker,
            color: InkColor::from_rgb8([80, 160, 240]),
            width: 9.,
            opacity: 0.4,
            pressure_enabled: true,
            ..Stroke::default()
        };
        for i in 0..100 {
            let x = 8. + i as f32 * 0.8;
            for pressure in [0.3, 0.7] {
                App::append(&mut stroke, Point::new(x, 32., pressure, [0.; 2]), true);
            }
        }
        assert_eq!(stroke.points.len(), 100);
        assert!(stroke.points.iter().all(|point| point.pressure == 0.7));
        direct.renderer.clear([0.; 4])?;
        borrowed.renderer.clear([0.; 4])?;
        StrokePainter::default().stroke(&direct.frame(), &stroke)?;
        let mut painter = StrokePainter::default();
        painter.distinct_path(&borrowed.frame(), &stroke, None, 1., &[], None)?;
        assert!(painter.samples.is_empty());
        assert_eq!(borrowed.pixels()?, direct.pixels()?);
        Ok(())
    }

    #[test]
    fn history_matches_prepared_samples_with_and_without_merges() -> TestResult {
        let direct = TestCanvas::new([128, 96])?;
        let replay = TestCanvas::new([128, 96])?;
        let region = Some(InkClip::new(
            SDL_Rect {
                x: 24,
                y: 8,
                w: 80,
                h: 80,
            },
            [0; 2],
            [1.; 2],
        ));
        for (tool, close_samples) in [
            (Tool::Pen, false),
            (Tool::Pen, true),
            (Tool::Marker, false),
            (Tool::Marker, true),
        ] {
            let mut app = app();
            let mut points: Vec<_> = (0..1024)
                .map(|i| {
                    // The first and last blocks stay outside the tile. The
                    // middle blocks cross its left and right edges.
                    let x = if (384..640).contains(&i) { 6. } else { 180. };
                    Point::new(
                        x + (i % 128) as f32,
                        (i / 128) as f32 * 8. + 8.,
                        (i % 11) as f32 / 10.,
                        [0.; 2],
                    )
                })
                .collect();
            if close_samples {
                let point = points[512];
                points.insert(512, Point::new(point.x - 0.02, point.y, 0.9, [0.; 2]));
            }
            app.history.active = Some(Stroke {
                tool,
                color: InkColor::from_rgb8([80, 160, 240]),
                width: 4.,
                opacity: 0.6,
                pressure_enabled: true,
                points,
                ..Stroke::default()
            });
            app.history.commit();
            let stroke = app
                .history
                .strokes()
                .first()
                .ok_or("Missing committed stroke")?;
            for region in [None, region] {
                direct.renderer.clear([0.; 4])?;
                replay.renderer.clear([0.; 4])?;
                StrokePainter::default().stroke_in(&direct.frame(), stroke, region, 1.)?;
                let mut painter = StrokePainter::default();
                painter.history(&replay.frame(), &app, 0, region, 1.)?;
                assert_eq!(painter.samples.is_empty(), !close_samples);
                assert_eq!(replay.pixels()?, direct.pixels()?);
            }
        }
        Ok(())
    }

    #[test]
    fn changing_tile_layout_preserves_existing_targets() -> TestResult {
        let canvas = TestCanvas::new([96, 32])?;
        let regions = [0, 32, 64].map(|x| SDL_Rect {
            x,
            y: 0,
            w: 32,
            h: 32,
        });
        let mut layer = CommittedLayer {
            tiles: Vec::new(),
            region: SDL_Rect {
                x: 0,
                y: 0,
                w: 96,
                h: 32,
            },
            surface: [96, 32],
            format: SDL_PIXELFORMAT_RGBA32,
            blend: SDL_BLENDMODE_NONE,
            revision: None,
            count: 0,
            append: 0,
            erase: 0,
        };
        layer.resize(&canvas.renderer, &regions[..2])?;
        for (tile, color) in layer
            .tiles
            .iter_mut()
            .zip([[1., 0., 0., 1.], [0., 1., 0., 1.]])
        {
            canvas
                .renderer
                .with_target(&tile.texture, || canvas.renderer.clear(color))?;
            tile.fresh = false;
        }
        layer.resize(&canvas.renderer, &[regions[1], regions[2], regions[0]])?;
        assert_eq!(
            layer
                .tiles
                .iter()
                .map(|tile| tile.region)
                .collect::<Vec<_>>(),
            [regions[1], regions[2], regions[0]]
        );
        assert!(!layer.tiles[0].fresh);
        assert!(layer.tiles[1].fresh);
        assert!(!layer.tiles[2].fresh);
        canvas.renderer.clear([0.; 4])?;
        layer.tiles[0].draw(&canvas.renderer, regions[1])?;
        layer.tiles[2].draw(&canvas.renderer, regions[0])?;
        assert_eq!(canvas.pixel(16, 16)?, [255, 0, 0, 255]);
        assert_eq!(canvas.pixel(48, 16)?, [0, 255, 0, 255]);
        layer.resize(&canvas.renderer, &[regions[1]])?;
        assert_eq!(layer.tiles.len(), 1);
        assert!(!layer.tiles[0].fresh);
        Ok(())
    }

    #[test]
    fn sparse_ink_tiles_match_a_single_layer_across_a_seam() -> TestResult {
        let single_canvas = TestCanvas::new([1920, 360])?;
        let tiled_canvas = TestCanvas::new([1920, 360])?;
        let mut app = app();
        for y in (36..290).step_by(6) {
            let y = y as f32;
            commit(&mut app, Tool::Pen, [85, 175, 245], &[[451., y], [520., y]]);
            commit(
                &mut app,
                Tool::Pen,
                [225, 60, 50],
                &[[1710., y], [1820., y + 4.]],
            );
        }
        let mut tiled = Ink::default();
        tiled_canvas.history(&mut tiled, &mut app)?;
        let plan = tiled.plan.as_ref().ok_or("No tiled plan")?;
        assert!(plan.tiles.len() > 1);
        let mut single = Ink {
            plan: Some(LayerPlan {
                key: plan.key,
                tiles: vec![plan.key.region],
            }),
            ..Ink::default()
        };
        single_canvas.history(&mut single, &mut app)?;
        assert!(tiled.cached_bytes() < single.cached_bytes());
        let tiled_pixels = tiled_canvas.pixels()?;
        let single_pixels = single_canvas.pixels()?;
        let difference = tiled_pixels
            .iter()
            .zip(&single_pixels)
            .position(|(a, b)| a != b);
        assert!(
            difference.is_none(),
            "Tiled output differs at index {difference:?}"
        );
        Ok(())
    }

    #[test]
    fn sparse_bands_skip_empty_rows_inside_a_bucket() -> TestResult {
        let canvas = TestCanvas::new([960, 720])?;
        let mut app = app();
        app.history.append([7., 25.].into_iter().map(|y| {
            Stroke {
                width: 1.,
                opacity: 1.,
                points: [16., 912.]
                    .into_iter()
                    .map(|x| Point::new(x, y, 1., [0.; 2]))
                    .collect(),
                ..Stroke::default()
            }
        }));
        let full = SDL_Rect {
            x: 0,
            y: 0,
            w: 960,
            h: 720,
        };
        let bands = ink_bands(&canvas.frame(), &app.history, full);
        assert_eq!(bands.len(), 2);
        assert!(bands[0].y + bands[0].h < 16);
        assert!(bands[1].y > 16);
        Ok(())
    }

    #[test]
    fn fragmented_bands_keep_the_coarse_layout_within_the_texture_limit() -> TestResult {
        let size = [960, 1600];
        let canvas = TestCanvas::new(size)?;
        let mut app = app();
        app.history.append((0..24).flat_map(|bucket| {
            [7., 25.].into_iter().map(move |offset| Stroke {
                width: 1.,
                opacity: 1.,
                points: [16., 912.]
                    .into_iter()
                    .map(|x| Point::new(x, (bucket * 64) as f32 + offset, 1., [0.; 2]))
                    .collect(),
                ..Stroke::default()
            })
        }));
        let full = SDL_Rect {
            x: 0,
            y: 0,
            w: size[0],
            h: size[1],
        };
        let bands = ink_bands(&canvas.frame(), &app.history, full);
        assert_eq!(bands.len(), 24);
        assert!(bands.iter().all(|band| band.h < INK_BAND_HEIGHT));
        Ok(())
    }

    #[test]
    fn sparse_bands_preserve_pixels_and_use_less_memory_after_edits() -> TestResult {
        let sparse = TestCanvas::new([960, 720])?;
        let mut app = app();
        for y in (16..660).step_by(64) {
            for x in (8..840).step_by(100) {
                let (x, y) = (x as f32, y as f32);
                commit(
                    &mut app,
                    Tool::Pen,
                    [70, 150, 220],
                    &[[x, y], [x + 55., y + 3.]],
                );
            }
        }
        let mut frame = sparse.frame();
        let mut ink = Ink::default();
        for edit in 0..4 {
            match edit {
                1 => commit(
                    &mut app,
                    Tool::Arrow,
                    [220, 120, 50],
                    &[[320., 630.], [680., 620.]],
                ),
                2 => app.erase_sample(1, Point::new(50., 80., 1., [0.; 2])),
                3 => {
                    app.reset_contacts();
                    frame.scale = [1.25, 1.5];
                    frame.aa = antialias(frame.scale);
                }
                _ => {}
            }
            for color in [[0.; 4], [0.9, 0.6, 0.3, 1.]] {
                sparse.renderer.clear(color)?;
                ink.committed(&frame, &mut app)?;
                let plan = ink.plan.as_ref().ok_or("No ink plan")?;
                let region = plan.key.region;
                assert!(plan.tiles.len() > 1);
                assert!(
                    ink.cached_bytes() < layer_bytes([region.w, region.h], SDL_PIXELFORMAT_RGBA32)
                );
                let actual = sparse.pixels()?;
                sparse.renderer.clear(color)?;
                let texture = Texture::new(
                    &sparse.renderer,
                    [region.w, region.h],
                    SDL_TEXTUREACCESS_TARGET,
                    SDL_BLENDMODE_BLEND_PREMULTIPLIED,
                )?;
                sparse.renderer.with_target(&texture, || {
                    StrokePainter::default().repaint_layer(&frame, &app, region, None, None, 1.)
                })?;
                sparse.renderer.with_pixel_scale(frame.scale, || {
                    InkTile {
                        texture,
                        region,
                        fresh: false,
                    }
                    .draw(&sparse.renderer, region)
                })?;
                assert!(
                    actual == sparse.pixels()?,
                    "Pixels differ after edit {edit} over {color:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn software_controller_hole_matches_native_pixels_at_fractional_scale() -> TestResult {
        let canvas = TestCanvas::new([12, 12])?;
        let scale = [1.25, 1.5];
        let hole = Rect {
            x: 1,
            y: 1,
            w: 3,
            h: 3,
        };
        let renderer = &canvas.renderer;
        renderer.set_render_scale(scale)?;
        renderer.clear([1.; 4])?;
        clear_hole(renderer, hole, scale)?;

        let pixels = canvas.pixels()?;
        for y in 0..12 {
            for x in 0..12 {
                let expected = if (1..5).contains(&x) && (1..6).contains(&y) {
                    [0; 4]
                } else {
                    [255; 4]
                };
                assert_eq!(pixels[y * 12 + x], expected, "pixel ({x}, {y})");
            }
        }
        renderer.replace_rect(
            &SDL_FRect {
                x: 8.,
                y: 5.,
                w: 1.,
                h: 1.,
            },
            [0., 1., 0., 1.],
        )?;
        assert_eq!(canvas.pixel(10, 7)?, [0, 255, 0, 255]);
        Ok(())
    }

    fn color_copy_app() -> App {
        let mut app = app();
        commit(
            &mut app,
            Tool::Pen,
            [230, 54, 16],
            &[[30., 22.], [180., 116.]],
        );
        commit(
            &mut app,
            Tool::Marker,
            [54, 160, 210],
            &[[80., 38.], [120., 160.]],
        );
        app
    }

    #[test]
    fn copying_premultiplied_ink_matches_blending_over_zero() -> TestResult {
        let canvas = TestCanvas::new([320, 240])?;
        let mut app = color_copy_app();
        let mut frame = canvas.frame();
        frame.scale = [1.25, 1.5];
        frame.aa = antialias(frame.scale);
        let mut ink = Ink::default();
        let mut reference = Ink::default();
        canvas.renderer.set_render_scale(frame.scale)?;
        for clear in [
            [0.; 4],
            [0., 0., 0., 1. / 255.],
            [0.2, 0.4, 0.1, 0.7],
            [0.; 4],
        ] {
            canvas.renderer.clear(clear)?;
            reference.committed(&frame, &mut app)?;
            let expected = canvas.pixels()?;

            canvas.renderer.clear(clear)?;
            let copy = Frame {
                base: if clear == [0.; 4] {
                    InkBase::Transparent
                } else if clear == ORDINARY_BACKGROUND {
                    InkBase::Ordinary
                } else {
                    InkBase::Other
                },
                ..frame
            };
            ink.committed(&copy, &mut app)?;
            let blend = if copy.base != InkBase::Other {
                SDL_BLENDMODE_NONE
            } else {
                SDL_BLENDMODE_BLEND_PREMULTIPLIED
            };
            assert_eq!(ink.layer.as_ref().map(|layer| layer.blend), Some(blend));
            assert!(canvas.pixels()? == expected, "Cached pixels over {clear:?}");
            canvas.renderer.clear(clear)?;
            ink.committed(&copy, &mut app)?;
            assert_eq!(canvas.pixels()?, expected);
            let layer = ink.layer.as_ref().ok_or("Missing ink cache")?;
            assert_eq!(
                layer.revision.as_ref().map(|revision| revision.ordinary),
                Some(copy.base == InkBase::Ordinary)
            );
        }
        Ok(())
    }

    #[test]
    fn ordinary_single_texture_tracks_append_erase_and_undo() -> TestResult {
        let canvas = TestCanvas::new([320, 240])?;
        let mut app = app();
        let mut ink = Ink::default();
        let reference = canvas.frame();
        let ordinary = Frame {
            base: InkBase::Ordinary,
            ..reference
        };
        let compare = |ink: &mut Ink, app: &mut App| -> TestResult {
            canvas.renderer.clear(ORDINARY_BACKGROUND)?;
            ink.committed(&ordinary, app)?;
            let actual = canvas.pixels()?;
            canvas.renderer.clear(ORDINARY_BACKGROUND)?;
            Ink::default().committed(&reference, app)?;
            assert_eq!(actual, canvas.pixels()?);
            Ok(())
        };
        commit(
            &mut app,
            Tool::Pen,
            [230, 54, 16],
            &[[20., 60.], [280., 60.]],
        );
        compare(&mut ink, &mut app)?;
        commit(
            &mut app,
            Tool::Marker,
            [54, 160, 210],
            &[[140., 20.], [140., 200.]],
        );
        compare(&mut ink, &mut app)?;
        app.erase_sample(1, Point::new(100., 60., 1., [0.; 2]));
        compare(&mut ink, &mut app)?;
        app.reset_contacts();
        compare(&mut ink, &mut app)?;
        app.erase_sample(2, Point::new(100., 60., 1., [0.; 2]));
        compare(&mut ink, &mut app)?;
        app.commit_erase(2);
        compare(&mut ink, &mut app)?;
        app.history.undo();
        compare(&mut ink, &mut app)?;
        app.history.redo();
        compare(&mut ink, &mut app)?;
        Ok(())
    }

    #[test]
    fn ordinary_rgbx_cache_copies_without_extra_textures() -> TestResult {
        let canvas = TestCanvas::from_surface(TestSurface::with_format(
            [320, 240],
            sdl3::pixels::PixelFormat::XRGB8888,
        )?)?;
        let mut app = color_copy_app();
        let mut reference = Ink::default();
        let mut ink = Ink::default();
        let frame = canvas.frame();
        canvas.renderer.clear(ORDINARY_BACKGROUND)?;
        reference.committed(&frame, &mut app)?;
        let expected = canvas.pixels()?;
        let ordinary = Frame {
            base: InkBase::Ordinary,
            ..frame
        };
        for _ in 0..3 {
            canvas.renderer.clear(ORDINARY_BACKGROUND)?;
            ink.committed(&ordinary, &mut app)?;
            assert_eq!(canvas.pixels()?, expected);
        }
        assert!(canvas.renderer.software_output_is_rgb8());
        let layer = ink.layer.as_ref().ok_or("Missing ink cache")?;
        assert_eq!(layer.blend, SDL_BLENDMODE_NONE);
        assert!(layer.bytes() <= 320 * 240 * 4);
        Ok(())
    }

    #[test]
    fn software_cache_preserves_fractional_damage_clip_and_restores_it() -> TestResult {
        let canvas = TestCanvas::new([270, 180])?;
        let mut frame = canvas.frame();
        frame.scale = [1.25, 1.5];
        frame.aa = antialias(frame.scale);
        let mut app = app();
        commit(
            &mut app,
            Tool::Pen,
            [200, 70, 30],
            &[[120., 40.], [120., 110.]],
        );
        let mut ink = Ink::default();
        canvas.renderer.set_render_scale(frame.scale)?;
        canvas.renderer.clear([0.; 4])?;
        ink.committed(&frame, &mut app)?;
        let full = canvas.pixels()?;

        let clip = SDL_Rect {
            x: 107,
            y: 49,
            w: 27,
            h: 43,
        };
        frame.clip = Some(clip);
        canvas.renderer.clear([0.; 4])?;
        canvas.renderer.try_set_clip_rect(Some(&clip))?;
        ink.committed(&frame, &mut app)?;
        let pixels = canvas.pixels()?;
        let [width, height] = canvas.pixels;
        let visible = pixel_clip_rect(clip, frame.scale);
        let mut drew_ink = false;
        for y in 0..height {
            for x in 0..width {
                let index = (y * width + x) as usize;
                let expected = if (visible.x..visible.x + visible.w).contains(&x)
                    && (visible.y..visible.y + visible.h).contains(&y)
                {
                    full[index]
                } else {
                    [0; 4]
                };
                drew_ink |= expected[3] != 0;
                assert_eq!(pixels[index], expected, "pixel ({x}, {y})");
            }
        }
        assert!(drew_ink);
        canvas.renderer.replace_rect(
            &SDL_FRect {
                x: 0.,
                y: 0.,
                w: 216.,
                h: 120.,
            },
            [1.; 4],
        )?;
        assert_eq!(canvas.pixel(visible.x, visible.y)?, [255; 4]);
        assert_eq!(canvas.pixel(visible.x - 1, visible.y)?, [0; 4]);
        Ok(())
    }

    #[test]
    fn software_marker_skips_tiles_outside_damage_clip() -> TestResult {
        let canvas = TestCanvas::new([3072, 64])?;
        let mut frame = canvas.frame();
        let mut app = app();
        let points: Vec<_> = (20..=3000).step_by(4).map(|x| [x as f32, 32.]).collect();
        commit(&mut app, Tool::Marker, [200, 70, 30], &points);
        let stroke = &app.history.strokes()[0];
        let mut ink = Ink::default();
        canvas.renderer.clear([0.; 4])?;
        ink.painter.stroke(&frame, stroke)?;
        let full = canvas.pixels()?;
        let full_indices = ink.painter.submitted_indices;

        let clip = SDL_Rect {
            x: 1100,
            y: 0,
            w: 50,
            h: 64,
        };
        frame.clip = Some(clip);
        canvas.renderer.clear([0.; 4])?;
        canvas.renderer.try_set_clip_rect(Some(&clip))?;
        ink.painter.submitted_indices = 0;
        ink.painter.stroke(&frame, stroke)?;
        let clipped = canvas.pixels()?;
        assert!(ink.painter.submitted_indices > 0);
        assert!(ink.painter.submitted_indices < full_indices / 10);
        let mut visible = false;
        for (index, (&actual, &original)) in clipped.iter().zip(&full).enumerate() {
            let x = (index % 3072) as i32;
            let expected = if (clip.x..clip.x + clip.w).contains(&x) {
                original
            } else {
                [0; 4]
            };
            visible |= expected[3] != 0;
            assert_eq!(actual, expected);
        }
        assert!(visible);

        frame.clip = None;
        canvas.renderer.try_set_clip_rect(None)?;
        canvas.renderer.clear([0.; 4])?;
        ink.painter.stroke(&frame, stroke)?;
        assert_eq!(canvas.pixels()?, full);

        let mut painter = StrokePainter::default();
        let clip = SDL_Rect {
            x: 0,
            y: 0,
            w: 3072,
            h: 4,
        };
        frame.clip = Some(clip);
        canvas.renderer.clear([0.; 4])?;
        canvas.renderer.try_set_clip_rect(Some(&clip))?;
        painter.stroke(&frame, stroke)?;
        assert!(painter.marker_mask.is_none());
        assert_eq!(painter.submitted_indices, 0);
        assert!(canvas.pixels()?.iter().all(|pixel| *pixel == [0; 4]));
        Ok(())
    }

    #[test]
    fn software_tile_offsets_preserve_fractional_strokes() -> TestResult {
        let canvas = TestCanvas::new([256, 192])?;
        let mut frame = canvas.frame();
        frame.scale = [1.25, 1.5];
        frame.aa = antialias(frame.scale);
        let mut app = app();
        for (tool, points) in [
            (Tool::Pen, [[65.2, 31.3], [110.7, 63.6], [152.4, 94.1]]),
            (Tool::Pencil, [[63.4, 81.1], [114.8, 57.4], [171.2, 45.6]]),
            (Tool::Marker, [[70.7, 97.9], [106.4, 75.7], [167.2, 100.4]]),
        ] {
            commit(&mut app, tool, [185, 72, 223], &points);
        }
        let draw = |regions: &[SDL_Rect]| -> Result<Vec<[u8; 4]>, String> {
            let renderer = &canvas.renderer;
            renderer.clear([0.2, 0.14, 0.4, 0.5])?;
            let mut painter = StrokePainter::default();
            for &region in regions {
                let texture = Texture::new(
                    renderer,
                    [region.w, region.h],
                    SDL_TEXTUREACCESS_TARGET,
                    SDL_BLENDMODE_BLEND_PREMULTIPLIED,
                )?;
                renderer.with_target(&texture, || {
                    painter.repaint_layer(&frame, &app, region, None, None, 1.)
                })?;
                InkTile {
                    texture,
                    region,
                    fresh: false,
                }
                .draw(renderer, region)?;
            }
            canvas.pixels()
        };
        let full = SDL_Rect {
            x: 0,
            y: 0,
            w: 256,
            h: 192,
        };
        let split = [
            SDL_Rect { w: 128, ..full },
            SDL_Rect {
                x: 128,
                w: 128,
                ..full
            },
        ];
        let reference = draw(&[full])?;
        let actual = draw(&split)?;
        let changed = reference
            .iter()
            .zip(actual)
            .filter(|(a, b)| **a != *b)
            .count();
        assert_eq!(changed, 0);
        Ok(())
    }

    #[test]
    fn diagonal_strokes_allocate_near_the_path_and_preserve_pixels() -> TestResult {
        let canvas = TestCanvas::new([3840, 2160])?;
        let mut frame = canvas.frame();
        frame.scale = [1.25, 1.5];
        frame.aa = antialias(frame.scale);
        let mut app = app();
        app.history.append(
            [Tool::Pen, Tool::Pencil, Tool::Marker]
                .into_iter()
                .enumerate()
                .map(|(offset, tool)| Stroke {
                    tool,
                    color: InkColor::from_rgb8([95, 161, 232]),
                    width: 14.,
                    opacity: 0.5,
                    pressure_curve: 1.,
                    pressure_enabled: true,
                    points: (0..1600)
                        .map(|i| {
                            let t = i as f32 / 1599.;
                            Point::new(
                                8. + t * 3020.,
                                12. + t * 1380. + (t * 60.).sin() * 11. + offset as f32 * 8.,
                                0.65 + (t * 90.).sin() * 0.35,
                                [15., 22.],
                            )
                        })
                        .collect(),
                }),
        );

        let renderer = &canvas.renderer;
        let mut ink = Ink::default();
        // Force the retained path so this fixture compares its allocations
        // rather than the idle replay heuristic.
        ink.activity.last_use = Some(Instant::now());
        renderer.clear([0.; 4])?;
        ink.committed(&frame, &mut app)?;
        let plan = ink.plan.as_ref().ok_or("No sparse plan")?;
        let region = plan.key.region;
        assert!(plan.tiles.len() > 1);
        let full_bytes = layer_bytes([region.w, region.h], SDL_PIXELFORMAT_RGBA32);
        assert!(
            ink.cached_bytes() * 4 < full_bytes * 3,
            "{} tiles allocate {} of {full_bytes} bytes",
            plan.tiles.len(),
            ink.cached_bytes()
        );
        let sparse = canvas.pixels()?;

        let mut full = Ink {
            plan: Some(LayerPlan {
                key: plan.key,
                tiles: vec![region],
            }),
            ..Ink::default()
        };
        full.activity.last_use = Some(Instant::now());
        renderer.clear([0.; 4])?;
        full.committed(&frame, &mut app)?;
        assert!(sparse == canvas.pixels()?);
        Ok(())
    }

    #[test]
    fn software_laser_keeps_caps_turns_and_fade_changes() {
        let mut samples: Vec<_> = (0..21)
            .map(|x| {
                Point::new(
                    x as f32,
                    if x == 6 { 3. } else { 0. },
                    if x == 13 { 0.2 } else { 1. - x as f32 / 100. },
                    [0.; 2],
                )
            })
            .collect();
        simplify_laser(&mut samples, [1.25, 2.]);
        assert!(samples.len() < 18);
        for x in [0., 1., 6., 13., 19., 20.] {
            assert!(samples.iter().any(|point| point.x == x));
        }
    }

    #[test]
    fn fading_laser_keeps_breaks_and_prunes_expired_samples() -> TestResult {
        let canvas = TestCanvas::new([104, 64])?;
        let mut app = app();
        let mut ink = Ink::default();
        for (x, starts_segment) in [
            (5., true),
            (20., false),
            (30., false),
            (65., true),
            (80., false),
        ] {
            app.laser_sample(1, Point::new(x, 30., 1., [0.; 2]), starts_segment);
        }
        let first = app
            .input
            .laser
            .get_mut(&1)
            .and_then(|trail| trail.front_mut())
            .ok_or("No laser sample")?;
        first.at -= LASER_LIFETIME;
        canvas.renderer.clear([0.; 4])?;
        let now = Instant::now();
        app.input.prune_laser(now);
        ink.paint_laser(&canvas.frame(), &app, now)?;
        assert!(canvas.pixel(24, 30)?[3] > 200);
        assert_eq!(canvas.pixel(48, 30)?[3], 0);
        assert!(canvas.pixel(72, 30)?[3] > 200);
        assert_eq!(canvas.pixel(8, 30)?[3], 0);
        assert!(ink.painter.samples.is_empty());

        // Pruning before a damage calculation must also remove the final
        // expired trail and allow the canvas animation timer to stop.
        app.input.prune_laser(now + LASER_LIFETIME);
        assert!(app.input.laser.is_empty());
        Ok(())
    }

    #[test]
    fn cached_ink_keeps_alpha_and_tracks_history_and_eraser_edits() -> TestResult {
        let canvas = TestCanvas::new([128, 96])?;
        let mut app = app();
        let mut ink = Ink::default();
        commit(&mut app, Tool::Pen, [255, 0, 0], &[[10., 20.], [100., 20.]]);
        canvas.history(&mut ink, &mut app)?;
        let red = canvas.pixel(50, 20)?;
        assert!((125..=129).contains(&red[0]), "{red:?}");
        assert_eq!(red[0], red[3]);
        assert_eq!(ink.layer.as_ref().map(|layer| layer.count), Some(1));

        ink.painter.vertices.clear();
        canvas.history(&mut ink, &mut app)?;
        assert!(ink.painter.vertices.is_empty());
        assert_eq!(canvas.pixel(50, 20)?, red);

        commit(&mut app, Tool::Pen, [0, 255, 0], &[[10., 70.], [100., 70.]]);
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(ink.layer.as_ref().map(|layer| layer.count), Some(2));
        assert_eq!(canvas.pixel(50, 20)?, red);
        let green = canvas.pixel(50, 70)?;
        assert!(green[1] > 120);
        app.history.undo();
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(canvas.pixel(50, 70)?, [0; 4]);
        app.history.redo();
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(canvas.pixel(50, 70)?, green);

        app.erase_sample(1, Point::new(50., 20., 1., [0.; 2]));
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(canvas.pixel(50, 20)?, [0; 4]);
        app.reset_contacts();
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(canvas.pixel(50, 20)?, red);

        let outside_hole = canvas.pixel(60, 20)?;
        clear_hole(
            &canvas.renderer,
            Rect {
                x: 47,
                y: 16,
                w: 8,
                h: 8,
            },
            [1.; 2],
        )?;
        assert_eq!(canvas.pixel(50, 20)?, [0; 4]);
        assert_eq!(canvas.pixel(60, 20)?, outside_hole);
        app.history.clear();
        canvas.history(&mut ink, &mut app)?;
        assert!(ink.layer.is_none());
        Ok(())
    }

    #[test]
    fn committed_marker_releases_its_scratch_texture() -> TestResult {
        let canvas = TestCanvas::new([960, 960])?;
        let mut app = app();
        let mut ink = Ink::default();
        commit(
            &mut app,
            Tool::Marker,
            [255, 200, 0],
            &[[20., 20.], [920., 920.]],
        );
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(
            ink.painter.marker_mask.as_ref().map(Texture::dimensions),
            Some([1024, 1024])
        );
        let before = canvas.pixel(480, 480)?;
        assert!(before[3] > 0);
        ink.release_unused_layer(&app);
        assert!(ink.painter.marker_mask.is_none());
        canvas.history(&mut ink, &mut app)?;
        assert!(ink.painter.marker_mask.is_none());
        assert_eq!(canvas.pixel(480, 480)?, before);
        Ok(())
    }

    #[test]
    fn small_marker_mask_grows_with_its_pixel_bounds() -> TestResult {
        let canvas = TestCanvas::new([1280, 160])?;
        let mut app = app();
        let mut ink = Ink::default();
        commit(
            &mut app,
            Tool::Marker,
            [255, 200, 0],
            &[[24., 35.], [110., 35.]],
        );
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(
            ink.painter.marker_mask.as_ref().map(Texture::dimensions),
            Some([128, 32])
        );
        let small = canvas.pixel(64, 35)?;
        assert!(small[3] > 0);

        commit(
            &mut app,
            Tool::Marker,
            [255, 200, 0],
            &[[16., 80.], [1250., 80.]],
        );
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(
            ink.painter.marker_mask.as_ref().map(Texture::dimensions),
            Some([1024, 32])
        );
        assert_eq!(canvas.pixel(64, 35)?, small);
        assert_eq!(canvas.pixel(1026, 80)?, canvas.pixel(1080, 80)?);
        commit(
            &mut app,
            Tool::Marker,
            [255, 200, 0],
            &[[24., 124.], [110., 124.]],
        );
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(canvas.pixel(64, 124)?, small);
        assert_eq!(canvas.pixel(124, 124)?, [0; 4]);
        Ok(())
    }

    #[test]
    fn diagonal_marker_blits_only_occupied_bands() -> TestResult {
        let clip = SDL_Rect {
            x: 0,
            y: 0,
            w: 1024,
            h: 1024,
        };
        let mut coverage = MarkerCoverage::new(clip);
        let vertices = [(0., 0.), (1024., 1024.), (1016., 1024.)].map(|(x, y)| SDL_Vertex {
            position: SDL_FPoint { x, y },
            ..Default::default()
        });
        coverage.include(&vertices, &[0, 1, 2]);
        let mut area = 0;
        coverage.blend(|rect| {
            assert!(rect.w <= MARKER_BAND_ROWS + 10);
            area += rect_area(rect);
            Ok(())
        })?;
        assert!(area > 0 && area < rect_area(clip) / 16);
        Ok(())
    }

    #[test]
    fn software_marker_dot_draws_at_the_canvas_edge() -> TestResult {
        let canvas = TestCanvas::new([96, 96])?;
        let mut app = app();
        let mut ink = Ink::default();
        commit(&mut app, Tool::Marker, [255, 200, 0], &[[1.5, 48.25]]);
        canvas.history(&mut ink, &mut app)?;
        assert!(canvas.pixel(0, 48)?[3] > 0);
        assert!(canvas.pixel(2, 48)?[3] > 0);
        assert_eq!(canvas.pixel(20, 48)?, [0; 4]);
        Ok(())
    }

    #[test]
    fn marker_crossing_has_the_same_opacity_as_the_rest_of_the_stroke() -> TestResult {
        let canvas = TestCanvas::new([1280, 96])?;
        let mut app = app();
        let mut ink = Ink::default();
        commit(
            &mut app,
            Tool::Marker,
            [255, 200, 0],
            &[
                [10., 25.],
                [1240., 25.],
                [1240., 75.],
                [45., 75.],
                [45., 10.],
            ],
        );
        canvas.history(&mut ink, &mut app)?;
        assert!(ink.painter.marker_mask.is_some());
        let straight = canvas.pixel(65, 25)?;
        assert!((125..=129).contains(&straight[3]), "{straight:?}");
        assert_eq!(canvas.pixel(45, 25)?, straight);
        assert_eq!(canvas.pixel(MARKER_TILE - 1, 25)?, straight);
        assert_eq!(canvas.pixel(MARKER_TILE, 25)?, straight);
        Ok(())
    }

    #[test]
    fn marker_split_updates_a_crossing_away_from_the_cut() -> TestResult {
        let canvas = TestCanvas::new([600, 160])?;
        let full = TestCanvas::new([600, 160])?;
        let mut app = app();
        let mut ink = Ink::default();
        commit(
            &mut app,
            Tool::Marker,
            [255, 200, 0],
            &[
                [20., 60.],
                [180., 60.],
                [300., 60.],
                [380., 60.],
                [420., 60.],
                [460., 60.],
                [540., 60.],
                [540., 130.],
                [100., 130.],
                [100., 20.],
            ],
        );
        let crossing = |canvas: &TestCanvas| canvas.pixel(100, 60);
        canvas.history(&mut ink, &mut app)?;
        let before = crossing(&canvas)?;
        assert_eq!(before, canvas.pixel(160, 60)?);

        app.erase_sample(1, Point::new(420., 60., 1., [0.; 2]));
        canvas.history(&mut ink, &mut app)?;
        full.history(&mut Ink::default(), &mut app)?;
        let split = crossing(&full)?;
        assert!(split[3] > before[3]);
        assert_eq!(crossing(&canvas)?, split);

        app.reset_contacts();
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(crossing(&canvas)?, before);

        app.erase_sample(2, Point::new(420., 60., 1., [0.; 2]));
        canvas.history(&mut ink, &mut app)?;
        app.commit_erase(2);
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(app.history.strokes().len(), 2);
        assert_eq!(crossing(&canvas)?, split);
        app.history.undo();
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(crossing(&canvas)?, before);
        app.history.redo();
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(crossing(&canvas)?, split);
        Ok(())
    }

    #[test]
    fn a_single_stroke_and_local_erase_on_4k_do_not_allocate_a_layer() -> TestResult {
        let canvas = TestCanvas::new([3840, 2160])?;
        let mut app = app();
        let mut ink = Ink::default();
        commit(&mut app, Tool::Pen, [255, 0, 0], &[[10., 20.], [100., 20.]]);
        canvas.history(&mut ink, &mut app)?;
        assert!(canvas.pixel(50, 20)?[0] > 0);
        assert!(ink.layer.is_none());
        app.erase_sample(1, Point::new(50., 20., 1., [0.; 2]));
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(canvas.pixel(50, 20)?[3], 0);
        assert!(ink.layer.is_none());
        app.reset_contacts();
        canvas.history(&mut ink, &mut app)?;
        assert!(canvas.pixel(50, 20)?[0] > 0);
        Ok(())
    }

    #[test]
    fn dense_local_ink_on_4k_keeps_a_small_offset_layer() -> TestResult {
        let canvas = TestCanvas::new([3840, 2160])?;
        let mut app = app();
        let mut ink = Ink::default();
        for i in 0..CACHE_STROKES {
            let y = 145. + i as f32;
            commit(
                &mut app,
                Tool::Marker,
                [255, 200, 0],
                &[[530., y], [610., y]],
            );
        }
        canvas.history(&mut ink, &mut app)?;
        let region = ink
            .layer
            .as_ref()
            .ok_or("expected cropped ink layer")?
            .region;
        assert_eq!(
            [region.x, region.y, region.w, region.h],
            [512, 128, 128, 128]
        );
        assert_eq!(
            layer_bytes([region.w, region.h], SDL_PIXELFORMAT_RGBA32),
            64 * 1024
        );
        let drawn = canvas.pixel(570, 172)?;
        assert!(drawn[3] > 0);
        assert_eq!(canvas.pixel(58, 44)?, [0; 4]);
        app.erase_sample(1, Point::new(570., 172., 1., [0.; 2]));
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(canvas.pixel(570, 172)?, [0; 4]);
        app.commit_erase(1);
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(canvas.pixel(570, 172)?, [0; 4]);
        app.history.undo();
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(canvas.pixel(570, 172)?, drawn);
        app.history.redo();
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(canvas.pixel(570, 172)?, [0; 4]);
        Ok(())
    }

    #[test]
    fn dense_mixed_ink_replays_when_texture_budget_is_exhausted() -> TestResult {
        let canvas = TestCanvas::new([320, 160])?;
        let mut app = app();
        let mut ink = Ink::default();
        for (index, tool) in [Tool::Pen, Tool::Pencil, Tool::Marker]
            .into_iter()
            .cycle()
            .take(CACHE_STROKES + 2)
            .enumerate()
        {
            let count = if index < 3 { 2048 } else { 160 };
            app.history.append(std::iter::once(Stroke {
                tool,
                color: InkColor::from_rgb8([80, 160, 240]),
                width: 8.,
                points: (0..count)
                    .map(|point| {
                        let x = 10. + (point % 150) as f32 * 2.;
                        let y = 20. + ((point / 150 + index) % 6) as f32 * 20.;
                        Point::new(x, y, 1., [0.; 2])
                    })
                    .collect(),
                ..Stroke::default()
            }));
        }
        assert!(document_needs_layer(&app));
        canvas.history(&mut ink, &mut app)?;
        assert!(ink.cached_bytes() > 0);
        canvas.renderer.clear([0.; 4])?;
        let frame = Frame {
            texture_budget: 0,
            ..canvas.frame()
        };
        ink.committed(&frame, &mut app)?;
        assert_eq!(ink.cached_bytes(), 0);
        let actual = canvas.pixels()?;
        canvas.renderer.clear([0.; 4])?;
        StrokePainter::default().history(&frame, &app, 0, None, 1.)?;
        assert_eq!(actual, canvas.pixels()?);
        Ok(())
    }

    #[test]
    fn small_extended_cache_releases_its_layer_after_erase() -> TestResult {
        let canvas = TestCanvas::new([320, 160])?;
        let mut app = app();
        let mut ink = Ink::default();
        commit(
            &mut app,
            Tool::Pen,
            [255, 200, 0],
            &[[10., 60.], [300., 60.]],
        );
        assert!(!document_needs_layer(&app));
        for (id, x) in [(1, 100.), (2, 180.)] {
            app.erase_sample(id, Point::new(x, 60., 1., [0.; 2]));
            canvas.history(&mut ink, &mut app)?;
            // Exercise the lifetime policy with a software-backed target.
            let Some(layer) = ink.layer.as_mut() else {
                panic!("expected a cached ink layer");
            };
            layer.format = SDL_PIXELFORMAT_RGBA64_FLOAT;
            ink.release_unused_layer(&app);
            assert_eq!(
                ink.cached_bytes(),
                layer_bytes([320, 128], SDL_PIXELFORMAT_RGBA64_FLOAT)
            );

            if id == 1 {
                app.commit_erase(id);
            } else {
                app.reset_contacts();
            }
            assert!(!document_needs_layer(&app));
            ink.release_unused_layer(&app);
            assert!(ink.layer.is_none());
            assert_eq!(ink.cached_bytes(), 0);
        }

        let style = app.stroke(Tool::Pen);
        app.history.append((0..CACHE_STROKES).map(|_| Stroke {
            points: vec![Point::new(50., 50., 1., [0.; 2])],
            ..style
        }));
        assert!(document_needs_layer(&app));
        Ok(())
    }

    #[test]
    fn three_expensive_replays_must_fit_in_one_window_and_expire_after_last_use() {
        let mut ink = Ink::default();
        let start = Instant::now();
        ink.activity.observe(start, Duration::from_micros(20));
        for ms in [10, 710, 960] {
            ink.activity
                .observe(start + Duration::from_millis(ms), EXPENSIVE_REPLAY);
            assert!(ink.activity.last_use.is_none());
        }
        let last = start + Duration::from_secs(1);
        ink.activity.observe(last, EXPENSIVE_REPLAY);
        ink.painter.samples.reserve(1024);
        ink.painter.mesh.vertices.reserve(1024);
        ink.painter.mesh.indices.reserve(4096);
        ink.painter.vertices.reserve(1024);
        assert_eq!(ink.activity.last_use, Some(last));
        assert_eq!(
            ink.release_idle_layer(last + CACHE_IDLE_EXPIRY - Duration::from_millis(1)),
            Some(last + CACHE_IDLE_EXPIRY)
        );
        assert_eq!(ink.activity.last_use, Some(last));
        assert!(ink.painter.samples.capacity() >= 1024);
        assert_eq!(ink.release_idle_layer(last + CACHE_IDLE_EXPIRY), None);
        assert_eq!(ink.painter.samples.capacity(), 0);
        assert_eq!(ink.painter.mesh.vertices.capacity(), 0);
        assert_eq!(ink.painter.mesh.indices.capacity(), 0);
        assert_eq!(ink.painter.vertices.capacity(), 0);
        assert!(ink.activity.last_use.is_none());
        ink.activity
            .observe(last + CACHE_IDLE_EXPIRY, EXPENSIVE_REPLAY);
        assert!(ink.activity.last_use.is_none());
    }

    #[test]
    fn local_erase_matches_a_full_rebuild_at_fractional_scale() -> TestResult {
        let canvas = TestCanvas::new([840, 240])?;
        let full = TestCanvas::new([840, 240])?;
        let mut app = app();
        let mut ink = Ink::default();
        let mut reference = Ink::default();
        let mut frame = canvas.frame();
        frame.scale = [1.5; 2];
        frame.aa = 0.8 / 1.5;
        let reference_frame = Frame {
            renderer: &full.renderer,
            color: &full.color,
            ..frame
        };
        for renderer in [&canvas.renderer, &full.renderer] {
            renderer.set_render_scale(frame.scale)?;
        }
        for (tool, color, points) in [
            (
                Tool::Pen,
                [255, 0, 0],
                [[8., 70.], [210., 70.], [340., 95.], [550., 95.]],
            ),
            (
                Tool::Marker,
                [10, 220, 0],
                [[10., 72.], [260., 70.], [480., 74.], [500., 90.]],
            ),
            (
                Tool::Pencil,
                [10, 0, 220],
                [[5., 112.], [180., 100.], [300., 70.], [550., 58.]],
            ),
            (
                Tool::Arrow,
                [30, 70, 220],
                [[40., 50.], [100., 70.], [210., 50.], [310., 30.]],
            ),
        ] {
            commit(&mut app, tool, color, &points);
        }
        // Add a distant stroke so the dirty update must keep pixels outside its clip.
        commit(
            &mut app,
            Tool::Pen,
            [0, 0, 255],
            &[[390., 122.], [540., 122.]],
        );
        let mut compare = |app: &mut App| -> TestResult {
            canvas.renderer.clear([0.; 4])?;
            full.renderer.clear([0.; 4])?;
            ink.committed(&frame, app)?;
            reference.invalidate_layer();
            reference.committed(&reference_frame, app)?;
            let actual = canvas.pixels()?;
            let expected = full.pixels()?;
            let difference = actual.iter().zip(&expected).position(|(a, b)| a != b);
            assert!(
                difference.is_none(),
                "{:?}",
                difference.map(|i| (i % 840, i / 840, actual[i], expected[i]))
            );
            Ok(())
        };
        let point = |x, y| Point::new(x, y, 1., [0.; 2]);
        compare(&mut app)?;
        app.erase_sample(1, point(240., 70.));
        compare(&mut app)?;
        app.erase_sample(1, point(260., 78.));
        compare(&mut app)?;
        app.erase_sample(2, point(300., 70.));
        compare(&mut app)?;
        app.commit_erase(2);
        compare(&mut app)?;
        app.reset_contacts();
        compare(&mut app)?;
        app.history.undo();
        compare(&mut app)?;
        app.history.redo();
        compare(&mut app)?;
        Ok(())
    }

    #[test]
    fn direct_software_replay_culls_geometry_before_tessellation() -> TestResult {
        let canvas = TestCanvas::new([1024, 256])?;
        let mut app = app();
        app.history.append([60., 190.].into_iter().map(|y| {
            Stroke {
                width: 4.,
                opacity: 0.8,
                points: (0..500)
                    .map(|i| Point::new(10. + 2. * i as f32, y, 1., [0.; 2]))
                    .collect(),
                ..Stroke::default()
            }
        }));
        let mut frame = canvas.frame();
        let mut painter = StrokePainter::default();
        canvas.renderer.clear([0.; 4])?;
        painter.history(&frame, &app, 0, None, 1.)?;
        let full = canvas.pixels()?;
        let full_indices = std::mem::take(&mut painter.submitted_indices);
        let clip = SDL_Rect {
            x: 480,
            y: 40,
            w: 32,
            h: 40,
        };
        frame.clip = Some(clip);
        canvas.renderer.clear([0.; 4])?;
        canvas.renderer.try_set_clip_rect(Some(&clip))?;
        painter.history(&frame, &app, 0, None, 1.)?;
        let clipped = canvas.pixels()?;
        assert!(painter.submitted_indices > 0);
        assert!(painter.submitted_indices < full_indices / 10);
        let mut visible = false;
        for (index, (&actual, &original)) in clipped.iter().zip(&full).enumerate() {
            let (x, y) = ((index % 1024) as i32, (index / 1024) as i32);
            let expected = if (clip.x..clip.x + clip.w).contains(&x)
                && (clip.y..clip.y + clip.h).contains(&y)
            {
                original
            } else {
                [0; 4]
            };
            visible |= expected[3] != 0;
            assert_eq!(actual, expected);
        }
        assert!(visible);
        Ok(())
    }

    #[test]
    fn local_erase_skips_distant_geometry_on_dense_canvas() -> TestResult {
        let canvas = TestCanvas::new([1024, 768])?;
        let mut app = app();
        let mut ink = Ink::default();
        app.history.append((0..100).map(|row| {
            Stroke {
                width: 1.,
                opacity: 0.8,
                points: [0., 1023.]
                    .map(|x| Point::new(x, 10. + row as f32 * 7., 1., [0.; 2]))
                    .to_vec(),
                ..Stroke::default()
            }
        }));
        // Chop 100 long strokes into 10,000 short pieces in one gesture.
        let points = app.draft_point_count();
        let mut draft = Erasure::default();
        for column in 1..100 {
            let x = column as f32 * 10.;
            for y in [0., 720.] {
                draft.sample(
                    &app.history,
                    points,
                    Erasure::available_budget(std::iter::empty()),
                    Point::new(x, y, 1., [0.; 2]),
                    2.,
                );
            }
            draft.break_path(
                &app.history,
                points,
                Erasure::available_budget(std::iter::empty()),
            );
        }
        app.input.pending_erasures.insert(0, draft);
        app.commit_erase(0);
        assert_eq!(app.history.strokes().len(), 10_000);
        canvas.history(&mut ink, &mut app)?;
        let full_indices = std::mem::take(&mut ink.painter.submitted_indices);
        app.erase_sample(1, Point::new(500., 350., 1., [0.; 2]));
        canvas.history(&mut ink, &mut app)?;
        let preview_indices = std::mem::take(&mut ink.painter.submitted_indices);
        eprintln!("Full canvas: {full_indices} indices. Erase preview: {preview_indices} indices.");
        assert!(preview_indices > 0 && preview_indices < full_indices / 100);
        app.commit_erase(1);
        canvas.history(&mut ink, &mut app)?;
        assert_eq!(ink.painter.submitted_indices, 0);
        Ok(())
    }

    #[test]
    fn offset_ink_layer_matches_direct_rendering_at_fractional_scale() -> TestResult {
        let canvas = TestCanvas::new([640, 256])?;
        let direct = TestCanvas::new([640, 256])?;
        let mut app = app();
        let mut ink = Ink::default();
        commit(
            &mut app,
            Tool::Pen,
            [255, 0, 0],
            &[[352., 50.], [352., 150.]],
        );
        let frame = Frame {
            scale: [1.21; 2],
            aa: 0.8 / 1.21,
            ..canvas.frame()
        };
        let reference = Frame {
            renderer: &direct.renderer,
            color: &direct.color,
            ..frame
        };
        for renderer in [&canvas.renderer, &direct.renderer] {
            renderer.set_render_scale(frame.scale)?;
            renderer.clear([0.; 4])?;
        }
        ink.committed(&frame, &mut app)?;
        assert_eq!(ink.layer.as_ref().map(|layer| layer.region.x), Some(384));
        let mut painter = StrokePainter::default();
        painter.history(&reference, &app, 0, None, 1.)?;
        let pixels = canvas.pixels()?;
        let expected = direct.pixels()?;
        let difference = pixels.iter().zip(&expected).position(|(a, b)| a[3] != b[3]);
        assert_eq!(
            difference.map(|i| (i % 640, i / 640, pixels[i], expected[i])),
            None
        );
        Ok(())
    }

    #[test]
    fn committed_layer_maps_logical_coordinates_at_high_pixel_density() -> TestResult {
        let canvas = TestCanvas::new([128, 96])?;
        let mut app = app();
        let mut ink = Ink::default();
        commit(&mut app, Tool::Pen, [255, 0, 0], &[[30., 16.], [58., 16.]]);
        let mut frame = canvas.frame();
        frame.scale = [2.; 2];
        frame.aa = 0.4;
        canvas.renderer.set_render_scale([2., 2.])?;
        canvas.renderer.clear([0.; 4])?;
        ink.committed(&frame, &mut app)?;
        assert!(canvas.pixel(100, 32)?[3] > 120);
        assert_eq!(canvas.pixel(35, 16)?, [0; 4]);
        Ok(())
    }
}
