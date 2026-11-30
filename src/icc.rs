//! On X11 the display usually does not transform sRGB windows. Use SDL's
//! current-display ICC profile there. Other backends retain OS-managed sRGB /
//! scRGB surfaces; applying an ICC transform there would double-manage color.
#![forbid(unsafe_code)]

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use crate::sdl::Window;
use crate::{
    appearance::{Text, text},
    icc_native::{DisplayError, Transform},
};
use std::hash::{Hash, Hasher};

/// Convert embedded-profile RGBA8 images without exposing native CMS handles.
#[cfg(any(target_os = "linux", target_os = "freebsd", test))]
pub(crate) use crate::icc_native::convert_rgba8_to_srgb;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DisplayColor {
    System { extended: bool },
    X11(Option<u64>),
}

pub struct ColorManager {
    source: Option<DisplayColor>,
    transform: Option<Transform>,
    pub status: Text,
    pub revision: u64,
}

const SYSTEM_SRGB: Text = text("sRGB surface / system compositor");

impl Default for ColorManager {
    fn default() -> Self {
        Self {
            source: None,
            transform: None,
            status: SYSTEM_SRGB,
            revision: 0,
        }
    }
}

impl ColorManager {
    pub fn refresh(&mut self, window: &crate::sdl::Window, extended: bool) {
        if crate::sdl::driver() == "x11" {
            window.with_icc_profile(|profile| self.refresh_profile(extended, true, profile));
        } else {
            self.refresh_profile(extended, false, None);
        }
    }

    fn refresh_profile(&mut self, extended: bool, x11: bool, profile: Option<&[u8]>) {
        let source = if x11 {
            DisplayColor::X11(profile.map(|profile| {
                let mut hash = std::collections::hash_map::DefaultHasher::new();
                profile.hash(&mut hash);
                hash.finish()
            }))
        } else {
            DisplayColor::System { extended }
        };
        if self.source == Some(source) {
            return;
        }
        self.source = Some(source);
        self.revision = self.revision.wrapping_add(1);
        self.transform = None;
        let Some(profile) = profile else {
            self.status = match source {
                DisplayColor::System { extended: true } => {
                    text("Extended linear sRGB / system display mapping")
                }
                DisplayColor::System { extended: false } => SYSTEM_SRGB,
                DisplayColor::X11(_) => text("X11 uses sRGB when an ICC profile is unavailable"),
            };
            return;
        };
        match Transform::from_srgb_to_display(profile) {
            Ok(transform) => {
                self.transform = Some(transform);
                self.status = text("X11 display ICC / moxcms");
            }
            Err(DisplayError::InvalidProfile) => {
                self.status = text("Invalid ICC profile. X11 is using sRGB.");
            }
            Err(DisplayError::ConversionFailed) => {
                self.status = text("ICC conversion failed. X11 is using sRGB.");
            }
        }
    }

    pub fn map(&self, rgb: [f32; 3]) -> [f32; 3] {
        let Some(transform) = &self.transform else {
            return rgb;
        };
        transform.map_rgb(rgb).map(|v| v.clamp(0., 1.))
    }

    pub fn is_identity(&self) -> bool {
        self.transform.is_none()
    }

    pub fn map_rgba8(&self, rgba: &mut [u8]) {
        self.map_rgba8_where(rgba, |_| true);
    }

    /// The font atlas contains both white coverage masks and colored emoji.
    /// Only the latter need color management; vertex tint handles the masks.
    pub fn map_atlas_rgba8(&self, rgba: &mut [u8]) {
        self.map_rgba8_where(rgba, |pixel| pixel[3] != 0 && pixel[..3] != [255; 3]);
    }

    fn map_rgba8_where(&self, rgba: &mut [u8], selected: impl Fn(&[u8; 4]) -> bool) {
        let Some(transform) = &self.transform else {
            return;
        };
        // A bounded, temporary stack buffer avoids heap allocation and
        // lets moxcms convert contiguous RGB samples in one call.
        let mut rgb = [[0.; 3]; 512];
        for pixels in rgba.as_chunks_mut::<4>().0.chunks_mut(rgb.len()) {
            let mut count = 0;
            for pixel in pixels.iter().filter(|pixel| selected(pixel)) {
                rgb[count] = [pixel[0], pixel[1], pixel[2]].map(|v| f32::from(v) / 255.);
                count += 1;
            }
            if count == 0 {
                continue;
            }
            let mapped = &mut rgb[..count];
            transform.map_rgb_batch(mapped);
            for (pixel, rgb) in pixels
                .iter_mut()
                .filter(|pixel| selected(pixel))
                .zip(mapped)
            {
                for i in 0..3 {
                    pixel[i] = (rgb[i].clamp(0., 1.) * 255.).round() as u8;
                }
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub fn display_sample_to_srgb(window: &Window, rgb: [f32; 3]) -> crate::color::InkColor {
    let mut result = crate::color::InkColor {
        rgb,
        space: crate::color::Space::Srgb,
    };
    window.with_icc_profile(|profile| {
        if let Some(transform) = profile.and_then(Transform::from_display_to_srgb) {
            result.rgb = transform.map_rgb(rgb).map(|v| v.clamp(0., 1.));
        }
    });
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atlas_batches_match_individual_color_mapping() -> Result<(), String> {
        let profile = moxcms::ColorProfile::new_display_p3()
            .encode()
            .map_err(|error| error.to_string())?;
        let transform =
            Transform::from_srgb_to_display(&profile).map_err(|error| format!("{error:?}"))?;
        let manager = ColorManager {
            source: None,
            transform: Some(transform),
            status: SYSTEM_SRGB,
            revision: 0,
        };
        let original: Vec<u8> = (0..1537)
            .flat_map(|i| match i % 5 {
                0 => [255, 255, 255, 127],
                1 => [12, 34, 56, 0],
                _ => [(i % 251) as u8, 100, 190, (i % 254 + 1) as u8],
            })
            .collect();
        let mut expected = original.to_vec();
        for pixel in expected.as_chunks_mut::<4>().0 {
            if pixel[3] != 0 && pixel[..3] != [255; 3] {
                let rgb = manager.map([pixel[0], pixel[1], pixel[2]].map(|v| f32::from(v) / 255.));
                pixel[..3].copy_from_slice(&rgb.map(|v| (v * 255.).round() as u8));
            }
        }
        let mut actual = original;
        manager.map_atlas_rgba8(&mut actual);
        assert_eq!(actual, expected);
        Ok(())
    }

    #[test]
    fn map_rgba8_preserves_alpha_across_chunks() -> Result<(), String> {
        let profile = moxcms::ColorProfile::new_srgb()
            .encode()
            .map_err(|error| error.to_string())?;
        let transform =
            Transform::from_srgb_to_display(&profile).map_err(|error| format!("{error:?}"))?;
        let manager = ColorManager {
            source: None,
            transform: Some(transform),
            status: SYSTEM_SRGB,
            revision: 0,
        };
        let mut rgba = vec![0u8; 4097 * 4];
        for (index, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&[40, 100, 180, (index % 251) as u8]);
        }
        manager.map_rgba8(&mut rgba);
        for (index, pixel) in rgba.as_chunks::<4>().0.iter().enumerate() {
            assert_eq!(pixel[3], (index % 251) as u8);
        }
        Ok(())
    }
}
