use super::{Canvas, CanvasPaintTimings, PaintScope};
use crate::{
    app::{App, Board},
    controller,
    model::{Bounds, Point, Stroke},
    sdl::*,
};
use egui::{Pos2, Rect, Vec2};
use std::time::Instant;

const MIN_INK_COMPOSITION_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq)]
struct CompositionKey {
    pixels: [i32; 2],
    ink: [u64; 3],
    color: u64,
    units: f32,
    board: Option<Board>,
    pass: bool,
    protected: Option<controller::Rect>,
}

pub(super) struct DamageLayer {
    texture: InkTexture,
    key: CompositionKey,
    footprint: Rect,
}

impl DamageLayer {
    pub(super) fn bytes(&self) -> usize {
        crate::app::ink::layer_bytes(self.key.pixels, SDL_PIXELFORMAT_RGBA32)
    }
}

fn dirty_rect(rect: Rect, screen: Rect) -> Option<SDL_Rect> {
    if !rect.is_positive() {
        return None;
    }
    // Expand to include adjacent edge pixels at fractional coordinates.
    let left = (rect.left().floor() - 1.).clamp(0., screen.width()) as i32;
    let top = (rect.top().floor() - 1.).clamp(0., screen.height()) as i32;
    let right = (rect.right().ceil() + 1.).clamp(0., screen.width()) as i32;
    let bottom = (rect.bottom().ceil() + 1.).clamp(0., screen.height()) as i32;
    (right > left && bottom > top).then_some(SDL_Rect {
        x: left,
        y: top,
        w: right - left,
        h: bottom - top,
    })
}

fn active_ink_bounds(app: &App) -> Option<Rect> {
    let mut bounds = None;
    if let Some(stroke) = app.history.active.as_ref() {
        if !stroke.tool.is_shape() {
            return None;
        }
        let mut outline = [Point::EMPTY; Stroke::OUTLINE_POINTS];
        for &point in stroke
            .polyline(&mut outline)
            .iter()
            .chain(stroke.arrow_head().iter().flatten())
        {
            Bounds::include(&mut bounds, Bounds::between(point, point));
        }
        bounds = bounds.map(|bounds| bounds.padded(stroke.max_radius() * 2. + 1.));
    }
    let mut laser = None;
    for sample in app.input.laser.values().flatten() {
        Bounds::include(&mut laser, Bounds::between(sample.point, sample.point));
    }
    if let Some(laser) = laser {
        Bounds::include(&mut bounds, laser.padded(4. * app.input.canvas_units + 1.));
    }
    bounds.map(|bounds| Rect::from_min_max(Pos2::from(bounds.min), Pos2::from(bounds.max)))
}

impl Canvas {
    pub(super) fn paint_damaged_overlay(
        &mut self,
        app: &mut App,
        laser_now: Instant,
        ink_budget: usize,
        mut timings: Option<&mut CanvasPaintTimings>,
    ) -> Result<bool, String> {
        if self.render.name != "software"
            || self.render.extended
            || self.background.frozen
            || app.multi
            || app.hidden
            || app.picking
            || app.tool.is_text()
            || self.text.is_some()
            || !app.history.text_boxes().is_empty()
            || !app.input.pending_erasures.is_empty()
            || !app.input.touches.is_empty()
            || app.screenshot.active()
            || app.history.active.is_none() && app.input.laser.is_empty()
        {
            self.damage = None;
            return Ok(false);
        }
        let cached = self.ink.cached_bytes();
        if cached < MIN_INK_COMPOSITION_BYTES {
            self.damage = None;
            return Ok(false);
        }
        let pixels = self.window.pixel_size();
        let bytes = crate::app::ink::layer_bytes(pixels, SDL_PIXELFORMAT_RGBA32);
        let size = self.window.size();
        if pixels.map(|value| value as f32) != size
            || bytes.saturating_add(cached) > ink_budget
        {
            self.damage = None;
            return Ok(false);
        }
        let Some(footprint) = active_ink_bounds(app) else {
            self.damage = None;
            return Ok(false);
        };
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::from(size));
        let previous = self.damage.as_ref().map(|layer| layer.footprint);
        let dirty = previous.map_or(footprint, |previous| footprint.union(previous));
        // A full-size texture copy costs more than a small direct draw.
        // Use retained composition for a local change over a large ink layer.
        if dirty.intersect(screen).area() > screen.area() / 4. {
            self.damage = None;
            return Ok(false);
        }
        let key = CompositionKey {
            pixels,
            ink: [
                app.history.ink_revision(),
                app.history.append_revision(),
                app.history.erase_revision(),
            ],
            color: self.color.revision,
            units: app.input.canvas_units,
            board: app.board,
            pass: app.pass,
            protected: app.input.protected,
        };
        let (texture, region) = if let Some(layer) = self
            .damage
            .take()
            .filter(|layer| layer.key.pixels == pixels)
        {
            let region = if layer.key == key { dirty } else { screen };
            (layer.texture, region)
        } else {
            let Ok(texture) = InkTexture::with_format(
                &self.render,
                pixels,
                SDL_TEXTUREACCESS_TARGET,
                SDL_BLENDMODE_NONE,
                SDL_PIXELFORMAT_RGBA32,
            ) else {
                return Ok(false);
            };
            (texture, screen)
        };
        let ink_start = timings.as_ref().map(|_| Instant::now());
        if let Some(rect) = dirty_rect(region, screen) {
            let result = self.render.with_target(&texture, || {
                let result = (|| {
                    let scope = PaintScope {
                        texture_budget: ink_budget.saturating_sub(bytes),
                        damage: Some((rect, pixels)),
                    };
                    let scale = self.ink.paint(
                        app,
                        &self.render,
                        &self.window,
                        &self.color,
                        &mut self.background,
                        scope,
                    )?;
                    self.ink.paint_overlays(
                        app,
                        &self.render,
                        &self.window,
                        &self.color,
                        scale,
                        laser_now,
                    )
                })();
                result.and(self.render.try_set_clip_rect(None))
            });
            if result.is_err() {
                self.ink.invalidate_layer();
                return Ok(false);
            }
        }
        if let (Some(start), Some(metrics)) = (ink_start, timings.as_deref_mut()) {
            metrics.ink += start.elapsed();
        }
        let swap_started = timings.as_ref().map(|_| Instant::now());
        self.render.set_render_scale([1.; 2])?;
        self.render.try_set_clip_rect(None)?;
        texture.draw(&self.render, None, None)?;
        self.render.present()?;
        if let (Some(start), Some(metrics)) = (swap_started, timings) {
            metrics.present += start.elapsed();
        }
        self.ink.release_unused_layer(app);
        self.animation = !app.input.laser.is_empty();
        self.damage = Some(DamageLayer {
            texture,
            key,
            footprint,
        });
        Ok(true)
    }
}
