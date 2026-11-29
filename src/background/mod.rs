#[cfg(target_os = "macos")]
mod macos;
mod png;
pub mod screenshot;
#[cfg(any(target_os = "windows", target_os = "macos"))]
mod system;
#[cfg(target_os = "windows")]
mod windows;
use crate::{icc::ColorManager, sdl::*};
#[cfg(any(target_os = "macos", target_os = "windows", test))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

const MAX_SNAPSHOT_BYTES: usize = 256 * 1024 * 1024;
const SNAPSHOT_UPLOAD_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Encoding {
    Srgb8,
    LinearRgba16,
}

impl Encoding {
    fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Srgb8 => 4,
            Self::LinearRgba16 => 8,
        }
    }

    fn predict<const INVERSE: bool>(self, bytes: &mut [u8]) {
        match self {
            Self::Srgb8 => pixel_delta::<4, INVERSE>(bytes),
            Self::LinearRgba16 => pixel_delta::<8, INVERSE>(bytes),
        }
    }
}

// Bytewise subtraction is reversible for every FP16 bit pattern, including
// negative values, NaNs and extended highlights. Each block starts at zero.
fn pixel_delta<const N: usize, const INVERSE: bool>(bytes: &mut [u8]) {
    let mut previous = [0_u8; N];
    for pixel in bytes.as_chunks_mut::<N>().0 {
        if INVERSE {
            for (value, last) in pixel.iter_mut().zip(previous) {
                *value = value.wrapping_add(last);
            }
            previous = *pixel;
        } else {
            let current = *pixel;
            for (value, last) in pixel.iter_mut().zip(previous) {
                *value = value.wrapping_sub(last);
            }
            previous = current;
        }
    }
}

pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    encoding: Encoding,
}
impl Image {
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos", test))]
    pub fn buffer(width: u32, height: u32) -> Result<Self, String> {
        Self::allocate(width, height, Encoding::Srgb8)
    }
    #[cfg(test)]
    fn hdr_buffer(width: u32, height: u32) -> Result<Self, String> {
        Self::allocate(width, height, Encoding::LinearRgba16)
    }
    fn byte_len(width: u32, height: u32, encoding: Encoding) -> Result<usize, String> {
        let size = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(encoding.bytes_per_pixel()))
            .ok_or("Capture is too large")?;
        if size == 0 || size > MAX_SNAPSHOT_BYTES {
            return Err("Capture exceeds the 256 MiB limit".into());
        }
        Ok(size)
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", test))]
    pub(crate) fn rgba8_len(width: u32, height: u32) -> Result<usize, String> {
        Self::byte_len(width, height, Encoding::Srgb8)
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", test))]
    pub(crate) fn from_rgba8(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, String> {
        if Self::rgba8_len(width, height)? != rgba.len() {
            return Err("Invalid capture pixel buffer size".into());
        }
        Ok(Self {
            width,
            height,
            rgba,
            encoding: Encoding::Srgb8,
        })
    }

    fn allocate(width: u32, height: u32, encoding: Encoding) -> Result<Self, String> {
        let size = Self::byte_len(width, height, encoding)?;
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(size)
            .map_err(|error| error.to_string())?;
        rgba.resize(size, 0);
        Ok(Self {
            width,
            height,
            rgba,
            encoding,
        })
    }
    #[cfg(any(not(target_os = "windows"), test))]
    pub fn crop(mut self, [left, top, right, bottom]: [u32; 4]) -> Result<Self, String> {
        if left >= right || top >= bottom || right > self.width || bottom > self.height {
            return Err("The selection is outside the screenshot".into());
        }
        let [width, height] = [right - left, bottom - top];
        if width != self.width || height != self.height {
            let bytes = self.encoding.bytes_per_pixel();
            let row_bytes = width as usize * bytes;
            for (row, y) in (top..bottom).enumerate() {
                let offset = (y as usize * self.width as usize + left as usize) * bytes;
                self.rgba
                    .copy_within(offset..offset + row_bytes, row * row_bytes);
            }
            self.rgba.truncate(height as usize * row_bytes);
            self.rgba.shrink_to_fit();
            self.width = width;
            self.height = height;
        }
        Ok(self)
    }

    #[cfg(any(target_os = "windows", test))]
    fn capture_row_layout(&self, stride: usize) -> Option<(usize, usize)> {
        let row_bytes = (self.width as usize).checked_mul(self.encoding.bytes_per_pixel())?;
        let height = self.height as usize;
        if row_bytes.checked_mul(height)? != self.rgba.len() {
            return None;
        }
        let needed = capture_row_span(row_bytes, height, stride)?;
        Some((row_bytes, needed))
    }

    #[cfg(any(target_os = "windows", test))]
    fn copy_hdr_rows(
        &mut self,
        len: usize,
        stride: usize,
        mut copy: impl FnMut(usize, &mut [u8]),
    ) -> Result<(), String> {
        let (row_bytes, _) = self
            .capture_row_layout(stride)
            .filter(|&(_, needed)| self.encoding == Encoding::LinearRgba16 && needed <= len)
            .ok_or("Invalid HDR capture row pitch")?;
        for (y, row) in self.rgba.chunks_exact_mut(row_bytes).enumerate() {
            copy(y * stride, row);
            make_hdr_opaque(row);
        }
        Ok(())
    }

    #[cfg(any(target_os = "macos", test))]
    fn from_hdr_capture(
        mut pixels: Vec<u8>,
        stride: usize,
        full: [u32; 2],
        crop: Option<screenshot::Crop>,
    ) -> Result<Self, String> {
        let [width, height] = full;
        let encoding = Encoding::LinearRgba16;
        Self::byte_len(width, height, encoding)?;
        let bytes_per_pixel = encoding.bytes_per_pixel();
        capture_row_span(width as usize * bytes_per_pixel, height as usize, stride)
            .filter(|&needed| needed <= pixels.len())
            .ok_or("Invalid HDR capture row pitch")?;
        let area = screenshot::CaptureArea::new(full, crop)?;
        let [left, top, ..] = area.bounds;
        let [width, height] = area.dimensions();
        let row_bytes = width as usize * bytes_per_pixel;
        let start = top as usize * stride + left as usize * bytes_per_pixel;
        if start != 0 || stride != row_bytes {
            for row in 0..height as usize {
                let offset = start + row * stride;
                pixels.copy_within(offset..offset + row_bytes, row * row_bytes);
            }
        }
        pixels.truncate(height as usize * row_bytes);
        pixels.shrink_to_fit();
        make_hdr_opaque(&mut pixels);
        Ok(Self {
            width,
            height,
            rgba: pixels,
            encoding,
        })
    }
    // WGC supplies BGRA8 for SDR monitors. Validate the mapped D3D11 pitch
    // before copying; the snapshot format consumed by SDL remains opaque RGBA8.
    #[cfg(any(target_os = "windows", test))]
    fn copy_sdr_bgra_rows(
        &mut self,
        len: usize,
        stride: usize,
        mut copy: impl FnMut(usize, &mut [u8]),
    ) -> Result<(), String> {
        let (row_bytes, _) = self
            .capture_row_layout(stride)
            .filter(|&(_, needed)| self.encoding == Encoding::Srgb8 && needed <= len)
            .ok_or("Invalid SDR capture row pitch")?;
        for (y, row) in self.rgba.chunks_exact_mut(row_bytes).enumerate() {
            copy(y * stride, row);
            for pixel in row.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
        }
        Ok(())
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", test))]
    pub fn load(path: &std::path::Path) -> Result<Self, String> {
        use image::ImageDecoder;
        let mut reader = image::ImageReader::open(path)
            .map_err(|e| e.to_string())?
            .with_guessed_format()
            .map_err(|e| e.to_string())?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(16384);
        limits.max_image_height = Some(16384);
        limits.max_alloc = Some(MAX_SNAPSHOT_BYTES as u64);
        reader.limits(limits);
        let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
        // Source pixels can expand substantially when converted to RGBA8
        // (for example, grayscale PNG/JPEG). Check the output before decoding.
        let (width, height) = decoder.dimensions();
        Self::rgba8_len(width, height)?;
        let profile = decoder.icc_profile().ok().flatten();
        let pixels = image::DynamicImage::from_decoder(decoder)
            .map_err(|e| e.to_string())?
            .into_rgba8();
        let mut result = Self::from_rgba8(pixels.width(), pixels.height(), pixels.into_raw())?;
        if let Some(profile) = profile {
            result.convert_to_srgb(&profile);
        }
        Ok(result)
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd", test))]
    pub fn convert_to_srgb(&mut self, profile: &[u8]) {
        crate::icc::convert_rgba8_to_srgb(&mut self.rgba, profile);
    }
}

#[cfg(any(target_os = "windows", target_os = "macos", test))]
fn capture_row_span(row_bytes: usize, height: usize, stride: usize) -> Option<usize> {
    if row_bytes == 0 || row_bytes > stride {
        return None;
    }
    height
        .checked_sub(1)?
        .checked_mul(stride)?
        .checked_add(row_bytes)
}

#[cfg(any(target_os = "windows", target_os = "macos", test))]
fn make_hdr_opaque(pixels: &mut [u8]) {
    // Preserve extended and negative FP16 color components.
    for pixel in pixels.as_chunks_mut::<8>().0 {
        pixel[6..].copy_from_slice(&0x3c00_u16.to_ne_bytes());
    }
}

// Keep the original channels available for a renderer reset without retaining
// a second uncompressed copy of native captures beside the active texture.
struct Snapshot {
    width: u32,
    height: u32,
    encoding: Encoding,
    bytes: Vec<u8>,
    blocks: Vec<usize>,
}

impl From<Image> for Snapshot {
    fn from(image: Image) -> Self {
        Self {
            width: image.width,
            height: image.height,
            encoding: image.encoding,
            bytes: image.rgba,
            blocks: Vec::new(),
        }
    }
}

impl Snapshot {
    fn rows_per_block(&self, stride: usize) -> usize {
        (SNAPSHOT_UPLOAD_BYTES / stride)
            .max(1)
            .min(self.height as usize)
    }

    #[cfg(any(target_os = "macos", target_os = "windows", test))]
    fn compress(image: Image, cancelled: &AtomicBool) -> Result<Option<Self>, String> {
        use flate2::{Compress, Compression, FlushCompress, Status};
        let mut snapshot = Self::from(image);
        if cancelled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let stride = snapshot.width as usize * snapshot.encoding.bytes_per_pixel();
        let block_size = snapshot.rows_per_block(stride) * stride;
        let mut scratch = vec![0; block_size];
        let mut compressor = Compress::new(Compression::fast(), true);
        let mut write = 0;
        let size = snapshot.bytes.len();
        snapshot.blocks = Vec::with_capacity(size.div_ceil(block_size));
        for start in (0..size).step_by(block_size) {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let end = (start + block_size).min(size);
            let len = end - start;
            snapshot
                .encoding
                .predict::<false>(&mut snapshot.bytes[start..end]);
            compressor.reset();
            let status = compressor
                .compress(
                    &snapshot.bytes[start..end],
                    &mut scratch[..len],
                    FlushCompress::Finish,
                )
                .map_err(|error| error.to_string())?;
            let packed = compressor.total_out() as usize;
            // Only store compressed data when it actually saves space.
            // Each block fits in its original slot, so compacting earlier
            // blocks can never overwrite input that has yet to be processed.
            let stored = if status == Status::StreamEnd && packed < len {
                snapshot.bytes[write..write + packed].copy_from_slice(&scratch[..packed]);
                packed
            } else {
                // Restore the original bytes when Deflate does not save space.
                snapshot
                    .encoding
                    .predict::<true>(&mut snapshot.bytes[start..end]);
                if write != start {
                    snapshot.bytes.copy_within(start..end, write);
                }
                len
            };
            snapshot.blocks.push(stored);
            write += stored;
        }
        if cancelled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if write == size {
            snapshot.blocks = Vec::new();
        } else {
            drop(compressor);
            drop(scratch);
            snapshot.bytes.truncate(write);
            snapshot.bytes.shrink_to_fit();
        }
        Ok(Some(snapshot))
    }

    fn upload_rows(
        &self,
        color: &ColorManager,
        mut upload: impl FnMut(usize, &[u8]) -> Result<(), String>,
    ) -> Result<(), String> {
        let size = Image::byte_len(self.width, self.height, self.encoding)?;
        let convert = self.encoding == Encoding::Srgb8 && !color.is_identity();
        if self.blocks.is_empty() {
            if self.bytes.len() != size {
                return Err("Invalid frozen desktop snapshot size".into());
            }
            if !convert {
                return upload(0, &self.bytes);
            }
        }
        let stride = self.width as usize * self.encoding.bytes_per_pixel();
        let rows = self.rows_per_block(stride);
        let mut buffer = vec![0; rows * stride + 1];
        let mut decoder = None;
        let mut bytes = self.bytes.as_slice();
        let mut blocks = self.blocks.iter();
        for first in (0..self.height as usize).step_by(rows) {
            let len = rows.min(self.height as usize - first) * stride;
            let stored = if self.blocks.is_empty() {
                len
            } else {
                *blocks.next().ok_or("Missing frozen desktop block")?
            };
            if stored == 0 || stored > len {
                return Err("Invalid frozen desktop snapshot size".into());
            }
            let (data, remaining) = bytes
                .split_at_checked(stored)
                .ok_or("Invalid frozen desktop snapshot size")?;
            bytes = remaining;
            if stored == len {
                if !convert {
                    upload(first, data)?;
                    continue;
                }
                buffer[..len].copy_from_slice(data);
            } else {
                let decoder = decoder.get_or_insert_with(|| flate2::Decompress::new(true));
                decoder.reset(true);
                let status = decoder
                    .decompress(data, &mut buffer[..=len], flate2::FlushDecompress::Finish)
                    .map_err(|error| error.to_string())?;
                if status != flate2::Status::StreamEnd
                    || decoder.total_in() != stored as u64
                    || decoder.total_out() != len as u64
                {
                    return Err("Invalid frozen desktop snapshot size".into());
                }
                self.encoding.predict::<true>(&mut buffer[..len]);
            }
            let chunk = &mut buffer[..len];
            if convert {
                color.map_rgba8(chunk);
            }
            upload(first, chunk)?;
        }
        if !bytes.is_empty() || blocks.next().is_some() {
            return Err("Invalid frozen desktop snapshot size".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotMode {
    Sdr,
    Linear,
    LiveOnly(crate::appearance::Text),
}
impl SnapshotMode {
    pub fn unavailable(self) -> Option<crate::appearance::Text> {
        match self {
            Self::LiveOnly(reason) => Some(reason),
            _ => None,
        }
    }
    fn accepts(self, encoding: Encoding) -> bool {
        matches!(
            (self, encoding),
            (Self::Sdr, Encoding::Srgb8) | (Self::Linear, Encoding::LinearRgba16)
        )
    }
}

pub fn is_xwayland(driver: &str) -> bool {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    if driver == "x11" {
        return crate::picker_desktop::is_xwayland();
    }
    let _ = driver;
    false
}

pub fn snapshot_mode(
    hdr: bool,
    extended_available: bool,
    driver: &str,
    xwayland: bool,
) -> SnapshotMode {
    if driver == "wayland" || xwayland {
        return SnapshotMode::LiveOnly(crate::appearance::text(
            "This session cannot guarantee HDR in a desktop screenshot",
        ));
    }
    if hdr && (cfg!(target_os = "windows") || cfg!(target_os = "macos")) {
        if extended_available {
            SnapshotMode::Linear
        } else {
            SnapshotMode::LiveOnly(crate::appearance::text(
                "Freezing this desktop requires an extended-linear-sRGB renderer",
            ))
        }
    } else if hdr {
        SnapshotMode::LiveOnly(crate::appearance::text(
            "HDR desktop capture is unavailable on this backend",
        ))
    } else {
        SnapshotMode::Sdr
    }
}

enum Capture {
    Idle,
    Wait(Instant),
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    System(system::Job<Snapshot>),
}
pub struct Background {
    pub frozen: bool,
    display: Option<u32>,
    bounds: [i32; 4],
    images: BTreeMap<u32, Snapshot>,
    texture: Option<SnapshotTexture>,
    capture: Capture,
    started: Instant,
    mode: SnapshotMode,
}
impl Default for Background {
    fn default() -> Self {
        Self {
            frozen: false,
            display: None,
            bounds: [0; 4],
            images: BTreeMap::new(),
            texture: None,
            capture: Capture::Idle,
            started: Instant::now(),
            mode: SnapshotMode::Sdr,
        }
    }
}
impl Background {
    pub fn pending(&self) -> bool {
        !matches!(self.capture, Capture::Idle)
    }
    pub fn live(&mut self) {
        self.frozen = false;
        self.capture = Capture::Idle;
        self.images.clear();
        self.texture = None;
    }
    pub fn freeze(&mut self) {
        self.frozen = true;
        if let Some(id) = self.display {
            self.images.remove(&id);
        }
        self.texture = None;
        self.capture = Capture::Wait(Instant::now() + Duration::from_millis(120));
        self.started = Instant::now();
    }
    pub fn pause_capture(&mut self) {
        self.capture = Capture::Idle;
    }
    pub fn display(
        &mut self,
        display: Option<&crate::display::Display>,
        connected: &BTreeSet<u32>,
        mode: SnapshotMode,
        drawing: bool,
    ) -> Result<(), crate::appearance::Text> {
        self.images.retain(|id, _| connected.contains(id));
        let id = display.map(|d| d.id);
        let bounds = display.map_or([0; 4], |d| d.bounds);
        if id != self.display || bounds != self.bounds || self.mode != mode {
            let resized = id == self.display && bounds != self.bounds;
            if resized && let Some(id) = id {
                self.images.remove(&id);
            }
            self.capture = Capture::Idle;
            self.texture = None;
            self.display = id;
            self.bounds = bounds;
            self.mode = mode;
        }
        if let Some(id) = id
            && self
                .images
                .get(&id)
                .is_some_and(|image| !mode.accepts(image.encoding))
        {
            self.images.remove(&id);
            self.texture = None;
        }
        if self.frozen
            && let Some(reason) = mode.unavailable()
        {
            self.live();
            return Err(reason);
        }
        if !drawing {
            self.pause_capture();
        } else if !self.pending()
            && self.frozen
            && id.is_some_and(|id| !self.images.contains_key(&id))
        {
            self.capture = Capture::Wait(Instant::now() + Duration::from_millis(120));
            self.started = Instant::now();
        }
        Ok(())
    }
    pub fn invalidate_texture(&mut self) {
        self.texture = None;
    }

    pub fn poll(&mut self, window: &Window) -> Option<Result<(), String>> {
        if self.pending() && self.started.elapsed() > Duration::from_secs(120) {
            self.live();
            return Some(Err("Desktop capture timed out".into()));
        }
        let result = match &mut self.capture {
            Capture::Wait(due) if Instant::now() >= *due => self.start_capture(window),
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            Capture::System(job) => job.poll(),
            _ => None,
        };
        Some(self.finish_capture(result?))
    }
    fn finish_capture(&mut self, result: Result<Option<Snapshot>, String>) -> Result<(), String> {
        self.capture = Capture::Idle;
        match result {
            Ok(Some(image)) if self.mode.accepts(image.encoding) => {
                if let Some(id) = self.display {
                    // Include the full retained allocation for each snapshot.
                    let mut retained = self
                        .images
                        .values()
                        .map(|v| v.bytes.capacity())
                        .sum::<usize>()
                        + image.bytes.capacity();
                    while retained > MAX_SNAPSHOT_BYTES {
                        let Some((_, evicted)) = self.images.pop_first() else {
                            break;
                        };
                        retained -= evicted.bytes.capacity();
                    }
                    self.images.insert(id, image);
                    self.texture = None;
                }
                Ok(())
            }
            Ok(Some(_)) => {
                self.live();
                Err("The screenshot did not preserve the desktop's color range".into())
            }
            Ok(None) => {
                self.live();
                Err("Desktop capture cancelled".into())
            }
            Err(error) => {
                self.live();
                Err(error)
            }
        }
    }
    fn start_capture(&mut self, window: &Window) -> Option<Result<Option<Snapshot>, String>> {
        let Some(id) = self.display.filter(|id| window.display_id() == Some(*id)) else {
            return Some(Err(
                "The drawing surface is not on the selected display".into()
            ));
        };
        if let Some(reason) = self.mode.unavailable() {
            return Some(Err(reason.get(crate::appearance::Language::English).into()));
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            #[cfg(target_os = "windows")]
            let job = windows::start(
                id,
                self.mode == SnapshotMode::Linear,
                None,
                Snapshot::compress,
            );
            #[cfg(target_os = "macos")]
            let job = macos::start(
                self.bounds,
                window.pixel_size(),
                self.mode,
                None,
                Snapshot::compress,
            );
            let _ = id;
            match job {
                Ok(job) => {
                    self.capture = Capture::System(job);
                    None
                }
                Err(error) => Some(Err(error)),
            }
        }
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        {
            let _ = id;
            if self.mode != SnapshotMode::Sdr {
                return Some(Err(
                    "HDR desktop capture is unavailable on this backend".into()
                ));
            }
            Some(crate::picker_desktop::capture(window).map(|image| Some(image.into())))
        }
    }
    pub fn draw(
        &mut self,
        render: &Renderer,
        window: &Window,
        color: &ColorManager,
    ) -> Result<(), String> {
        if !self.frozen {
            return Ok(());
        }
        let Some(image) = self.display.and_then(|id| self.images.get(&id)) else {
            return Ok(());
        };
        let texture = match &mut self.texture {
            Some(texture) => texture,
            slot @ None => {
                let texture = SnapshotTexture::new(
                    render,
                    [image.width, image.height],
                    image.encoding == Encoding::LinearRgba16,
                )?;
                image.upload_rows(color, |first, rgba| texture.update_rows(first, rgba))?;
                slot.insert(texture)
            }
        };
        let [w, h] = window.size();
        let dst = SDL_FRect { x: 0., y: 0., w, h };
        texture.draw(render, &dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn portal_image_checks_rgba_size_before_decoding() -> Result<(), Box<dyn std::error::Error>> {
        let file = tempfile::NamedTempFile::new()?;
        // The grayscale source fits the decoder limit but would expand to
        // 366 MiB in RGBA8. The allocation check must precede pixel decoding.
        let mut image = ::png::Encoder::new(file.as_file(), 12_000, 8_000);
        image.set_color(::png::ColorType::Grayscale);
        let mut png = image.write_header()?;
        png.write_chunk(::png::chunk::IDAT, &[0x78, 0x01])?;
        png.finish()?;
        let result = Image::load(file.path());
        assert_eq!(
            result.err().as_deref(),
            Some("Capture exceeds the 256 MiB limit")
        );
        Ok(())
    }

    #[test]
    fn sdr_capture_converts_bgra_with_stride_and_rejects_short_frames() -> TestResult {
        let mut image = Image::buffer(2, 2)?;
        let row0 = [3_u8, 2, 1, 45, 6, 5, 4, 12, 99, 99, 99, 99];
        let row1 = [9_u8, 8, 7, 32, 12, 11, 10, 0, 88, 88, 88, 88];
        let mut data = Vec::from(row0);
        data.extend_from_slice(&row1);
        assert!(image.copy_sdr_bgra_rows(18, 12, |_, _| {}).is_err());
        image.copy_sdr_bgra_rows(data.len(), 12, |offset, row| {
            row.copy_from_slice(&data[offset..offset + row.len()]);
        })?;
        assert_eq!(
            image.rgba,
            [1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
        );
        assert_eq!(image.encoding, Encoding::Srgb8);
        Ok(())
    }

    fn display_result(result: Result<(), crate::appearance::Text>) -> TestResult {
        result.map_err(|message| message.get(crate::appearance::Language::English).into())
    }
    #[test]
    fn disconnect_forgets_frozen_frames_and_live_mode_releases_images() -> TestResult {
        let mut bg = Background::default();
        bg.images.insert(7, Image::buffer(2, 2)?.into());
        bg.display = Some(7);
        bg.frozen = true;
        display_result(bg.display(None, &BTreeSet::new(), SnapshotMode::Sdr, true))?;
        assert!(bg.images.is_empty());
        assert!(!bg.pending());
        bg.freeze();
        assert!(bg.pending());
        bg.live();
        assert!(!bg.pending());
        assert!(!bg.frozen);
        assert!(Image::buffer(u32::MAX, u32::MAX).is_err());
        Ok(())
    }
    #[test]
    fn frozen_png_decodes_without_modifying_the_source_file() -> TestResult {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "overink-png-test-{}-{unique}.png",
            std::process::id()
        ));
        image::RgbaImage::from_pixel(3, 2, image::Rgba([18, 171, 239, 255])).save(&path)?;
        let image = Image::load(&path)?;
        assert_eq!((image.width, image.height), (3, 2));
        assert!(
            image
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|v| *v == [18, 171, 239, 255])
        );
        assert!(path.exists());
        std::fs::remove_file(path)?;
        Ok(())
    }
    #[test]
    fn mouse_mode_defers_capture_without_discarding_frozen_pages() -> TestResult {
        let mut bg = Background::default();
        let screen = crate::display::Display {
            id: 7,
            name: "Display".into(),
            bounds: [0, 0, 100, 100],
            refresh: 60.,
            scale: 1.,
        };
        let connected = BTreeSet::from([7]);
        display_result(bg.display(Some(&screen), &connected, SnapshotMode::Sdr, true))?;
        bg.freeze();
        display_result(bg.display(Some(&screen), &connected, SnapshotMode::Sdr, false))?;
        assert!(!bg.pending());
        assert!(bg.frozen);
        bg.images.insert(7, Image::buffer(2, 2)?.into());
        display_result(bg.display(Some(&screen), &connected, SnapshotMode::Sdr, true))?;
        assert!(!bg.pending());
        assert!(bg.images.contains_key(&7));
        Ok(())
    }
    #[test]
    fn enabling_hdr_replaces_the_cached_sdr_capture() -> TestResult {
        let mut bg = Background::default();
        let screen = crate::display::Display {
            id: 7,
            name: "Display".into(),
            bounds: [0, 0, 100, 100],
            refresh: 60.,
            scale: 1.,
        };
        let connected = BTreeSet::from([7]);
        display_result(bg.display(Some(&screen), &connected, SnapshotMode::Sdr, true))?;
        bg.images.insert(7, Image::buffer(2, 2)?.into());
        bg.frozen = true;
        display_result(bg.display(Some(&screen), &connected, SnapshotMode::Linear, true))?;
        assert!(bg.images.is_empty());
        assert!(bg.pending());
        let reason = crate::appearance::text("No HDR screenshot backend");
        let unavailable = SnapshotMode::LiveOnly(reason);
        assert!(
            bg.display(Some(&screen), &connected, unavailable, true)
                .is_err()
        );
        assert!(!bg.pending());
        assert!(!bg.frozen);
        Ok(())
    }
    #[test]
    fn completed_capture_exits_pending_and_exposes_the_snapshot() -> TestResult {
        let mut bg = Background {
            display: Some(7),
            mode: SnapshotMode::Linear,
            ..Default::default()
        };
        bg.freeze();
        assert!(bg.pending());
        let snapshot = compress_snapshot(Image::hdr_buffer(128, 128)?)?;
        assert!(bg.finish_capture(Ok(Some(snapshot))).is_ok());
        assert!(bg.frozen && !bg.pending());
        assert_eq!(bg.images[&7].encoding, Encoding::LinearRgba16);
        Ok(())
    }
    #[test]
    fn fp16_capture_keeps_highlights_and_negative_color_components() -> TestResult {
        let mut image = Image::hdr_buffer(1, 2)?;
        let mut padded = [0; 24];
        padded[..2].copy_from_slice(&0x4800_u16.to_ne_bytes()); // 8.0
        padded[2..4].copy_from_slice(&0xb800_u16.to_ne_bytes()); // -0.5
        padded[12..14].copy_from_slice(&0x4000_u16.to_ne_bytes()); // 2.0
        image.copy_hdr_rows(padded.len(), 12, |offset, row| {
            row.copy_from_slice(&padded[offset..offset + row.len()]);
        })?;
        assert_eq!(&image.rgba[..6], &padded[..6]);
        assert_eq!(&image.rgba[8..14], &padded[12..18]);
        assert_eq!(&image.rgba[6..8], &0x3c00_u16.to_ne_bytes());
        assert_eq!(&image.rgba[14..16], &0x3c00_u16.to_ne_bytes());
        Ok(())
    }
    #[test]
    fn compressed_hdr_snapshot_can_rebuild_the_texture_losslessly() -> TestResult {
        let (width, height) = (2048, 129);
        let mut image = Image::hdr_buffer(width, height)?;
        let pixel = [0x4800_u16, 0xb800, 0x4000, 0x3c00].map(u16::to_ne_bytes);
        for bytes in image.rgba.as_chunks_mut::<8>().0 {
            bytes.copy_from_slice(pixel.as_flattened());
        }
        let snapshot = compress_snapshot(image)?;
        assert!(!snapshot.blocks.is_empty());
        assert_eq!(snapshot.encoding, Encoding::LinearRgba16);
        assert!(snapshot.bytes.len() < SNAPSHOT_UPLOAD_BYTES);
        for _ in 0..2 {
            let mut next_row = 0;
            let mut uploads = 0;
            snapshot.upload_rows(&ColorManager::default(), |first, rgba| {
                assert_eq!(first, next_row);
                assert!(rgba.len() <= SNAPSHOT_UPLOAD_BYTES);
                assert!(
                    rgba.as_chunks::<8>()
                        .0
                        .iter()
                        .all(|rgba| rgba == pixel.as_flattened())
                );
                next_row += rgba.len() / (width as usize * 8);
                uploads += 1;
                Ok(())
            })?;
            assert_eq!(next_row, height as usize);
            assert_eq!(uploads, 3);
        }
        Ok(())
    }

    #[test]
    fn incompressible_snapshot_keeps_the_original_channels() -> TestResult {
        let mut image = Image::hdr_buffer(128, 128)?;
        let mut random = 1_u32;
        for bytes in image.rgba.as_chunks_mut::<4>().0 {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            *bytes = random.to_ne_bytes();
        }
        let original = image.rgba.to_vec();
        let snapshot = compress_snapshot(image)?;
        assert!(snapshot.blocks.is_empty());
        assert_eq!(snapshot.bytes, original);
        Ok(())
    }

    fn compress_snapshot(image: Image) -> Result<Snapshot, String> {
        Snapshot::compress(image, &AtomicBool::new(false))?.ok_or("Unexpected cancellation".into())
    }

    #[test]
    fn mixed_snapshot_compacts_without_a_global_compression_limit() -> TestResult {
        let mut image = Image::hdr_buffer(2048, 193)?;
        let mut random = 1_u32;
        // Compact a compressible first block, then move two raw blocks
        // forward over the freed space. The total remains above half size.
        for bytes in image.rgba[SNAPSHOT_UPLOAD_BYTES..3 * SNAPSHOT_UPLOAD_BYTES]
            .as_chunks_mut::<4>()
            .0
        {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            *bytes = random.to_ne_bytes();
        }
        let original = image.rgba.to_vec();
        let snapshot = compress_snapshot(image)?;
        assert_eq!(snapshot.blocks.len(), 4);
        assert!(snapshot.blocks[0] < SNAPSHOT_UPLOAD_BYTES);
        assert_eq!(&snapshot.blocks[1..3], &[SNAPSHOT_UPLOAD_BYTES; 2]);
        assert!(snapshot.bytes.len() > original.len() / 2);
        assert!(snapshot.bytes.len() < original.len());
        snapshot.upload_rows(&ColorManager::default(), |first, rgba| {
            let start = first * 2048 * 8;
            assert_eq!(rgba, &original[start..start + rgba.len()]);
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    #[ignore = "4K HDR snapshot resource profiling workload"]
    fn profile_snapshot_compaction() -> TestResult {
        let mut image = Image::hdr_buffer(3840, 2160)?;
        let size = image.rgba.len();
        let mut random = 1_u32;
        for bytes in image.rgba[..size / 2].as_chunks_mut::<4>().0 {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            *bytes = random.to_ne_bytes();
        }
        let start = Instant::now();
        let snapshot = compress_snapshot(image)?;
        println!(
            "SNAPSHOT,{size},{},{},{:.3}",
            snapshot.bytes.len(),
            snapshot.bytes.capacity(),
            start.elapsed().as_secs_f64() * 1000.,
        );
        assert!(snapshot.bytes.len() < size);
        std::hint::black_box(snapshot);
        Ok(())
    }

    #[test]
    fn predicted_snapshots_preserve_every_byte() -> TestResult {
        for encoding in [Encoding::Srgb8, Encoding::LinearRgba16] {
            let bpp = encoding.bytes_per_pixel();
            let mut image = Image::allocate(511, 513, encoding)?;
            for (index, pixel) in image.rgba.chunks_exact_mut(bpp).enumerate() {
                for (lane, value) in pixel.iter_mut().enumerate() {
                    *value = (index / (lane + 1)) as u8;
                }
            }
            let original = image.rgba.to_vec();
            let snapshot = compress_snapshot(image)?;
            assert!(!snapshot.blocks.is_empty());
            snapshot.upload_rows(&ColorManager::default(), |first, data| {
                let start = first * 511 * bpp;
                assert_eq!(data, &original[start..start + data.len()]);
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    #[ignore = "Compare raw Deflate and pixel predictor on identical synthetic pixels"]
    fn profile_snapshot_predictor() -> TestResult {
        use flate2::{Compress, Compression, FlushCompress, Status};
        for encoding in [Encoding::Srgb8, Encoding::LinearRgba16] {
            let bpp = encoding.bytes_per_pixel();
            let mut original = vec![0; SNAPSHOT_UPLOAD_BYTES];
            let mut input = vec![0; original.len()];
            let mut output = vec![0; lz4_flex::block::get_maximum_output_size(original.len())];
            let mut decoded = vec![0; original.len() + 1];
            let mut compressor = Compress::new(Compression::fast(), true);
            let mut decompressor = flate2::Decompress::new(true);
            let mut table = lz4_flex::block::CompressTable::large();
            for scene in ["ui", "gradient", "noise"] {
                let mut random = 1_u32;
                for (i, pixel) in original.chunks_exact_mut(bpp).enumerate() {
                    random ^= random << 13;
                    random ^= random >> 17;
                    random ^= random << 5;
                    let x = i % 512;
                    let y = i / 512;
                    for (lane, value) in pixel.iter_mut().enumerate() {
                        if lane == 4 {
                            random ^= random << 13;
                            random ^= random >> 17;
                            random ^= random << 5;
                        }
                        *value = match scene {
                            "ui" => (x / 64 + y / 32 + lane * 32) as u8,
                            "gradient" => (x / (lane + 1) + y + lane * 32) as u8,
                            _ => random.to_ne_bytes()[lane % 4],
                        };
                    }
                }
                for codec in ["deflate", "lz4"] {
                    for predict in [false, true] {
                        let mut elapsed = Duration::ZERO;
                        let mut decode = Duration::ZERO;
                        let mut stored = 0;
                        for _ in 0..16 {
                            input.copy_from_slice(&original);
                            let started = Instant::now();
                            if predict {
                                encoding.predict::<false>(&mut input);
                            }
                            stored = if codec == "lz4" {
                                lz4_flex::block::compress_into_with_table(
                                    &input,
                                    &mut output,
                                    &mut table,
                                )
                                .map_err(|error| format!("{error:?}"))?
                                .min(input.len())
                            } else {
                                compressor.reset();
                                let status = compressor.compress(
                                    &input,
                                    &mut output[..input.len()],
                                    FlushCompress::Finish,
                                )?;
                                if status == Status::StreamEnd {
                                    (compressor.total_out() as usize).min(input.len())
                                } else {
                                    input.len()
                                }
                            };
                            if predict && stored == input.len() {
                                encoding.predict::<true>(&mut input);
                            }
                            elapsed += started.elapsed();
                            if stored == input.len() {
                                assert_eq!(input, original);
                                continue;
                            }
                            let started = Instant::now();
                            if codec == "lz4" {
                                let count = lz4_flex::block::decompress_into(
                                    &output[..stored],
                                    &mut decoded[..input.len()],
                                )
                                .map_err(|error| format!("{error:?}"))?;
                                assert_eq!(count, input.len());
                            } else {
                                decompressor.reset(true);
                                let status = decompressor.decompress(
                                    &output[..stored],
                                    &mut decoded,
                                    flate2::FlushDecompress::Finish,
                                )?;
                                assert_eq!(status, Status::StreamEnd);
                                assert_eq!(decompressor.total_out() as usize, input.len());
                            }
                            if predict {
                                encoding.predict::<true>(&mut decoded[..input.len()]);
                            }
                            decode += started.elapsed();
                            assert_eq!(&decoded[..input.len()], &original);
                        }
                        println!(
                            "CODEC,{encoding:?},{scene},{codec},{predict},{stored},{:.3},{:.3}",
                            elapsed.as_secs_f64() * 1000. / 16.,
                            decode.as_secs_f64() * 1000. / 16.,
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn cancelled_snapshot_returns_no_frame() -> TestResult {
        let cancelled = AtomicBool::new(true);
        assert!(Snapshot::compress(Image::hdr_buffer(1, 1)?, &cancelled)?.is_none());
        Ok(())
    }

    #[test]
    fn streamed_frozen_snapshot_rejects_short_or_extra_rows() -> TestResult {
        use std::io::Write;
        for bytes in [15, 17] {
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(&[0; 17][..bytes])?;
            let packed = encoder.finish()?;
            let snapshot = Snapshot {
                width: 2,
                height: 2,
                encoding: Encoding::Srgb8,
                blocks: vec![packed.len()],
                bytes: packed,
            };
            assert!(
                snapshot
                    .upload_rows(&ColorManager::default(), |_, _| Ok(()))
                    .is_err()
            );
        }
        Ok(())
    }
}
