#![forbid(unsafe_code)]

use egui::{
    Color32, FontData, FontDefinitions, FontFamily, FontId, Ui,
    text::{ByteIndex, Galley, LayoutJob, LayoutSection, TextFormat, TextWrapping},
};
use skrifa::{FontRef, GlyphId, MetadataProvider, string::StringId};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    ops::Range,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};
use unicode_segmentation::UnicodeSegmentation;

pub const INCLUDED_FONT: &str = "Sarasa Fixed Slab SC";
const COLOR: &str = "OpenMoji Color";
const MONO: &str = "OpenMoji Black";
const ANNOTATION: &str = "Annotations";
const MAX_FONT_BYTES: u64 = 64 * 1024 * 1024;

pub struct TextFonts {
    custom: Vec<CustomFont>,
    order: Vec<Arc<str>>,
    pub revision: u64,
}

impl Default for TextFonts {
    fn default() -> Self {
        Self {
            custom: Vec::new(),
            order: FALLBACK.into_iter().map(Arc::from).collect(),
            revision: 0,
        }
    }
}

struct CustomFont {
    id: Arc<str>,
    name: String,
    face: FontFace,
}

/// A font installed in the operating system, displayed by its font name.
pub struct SystemFont {
    pub name: String,
    pub path: PathBuf,
    // Avoid allocating a lowercase copy for every row on every hover frame.
    search_name: String,
}

impl SystemFont {
    pub fn matches_search(&self, lower_query: &str) -> bool {
        self.search_name.contains(lower_query)
    }
}

struct FontFace {
    data: Arc<FontData>,
    shaping_font: harfrust::Font,
    color: bool,
}

impl FontFace {
    fn new(data: FontData) -> Result<Self, String> {
        use skrifa::raw::TableProvider as _;
        let font =
            FontRef::from_index(data.bytes(), data.index).map_err(|error| error.to_string())?;
        if font.charmap().mappings().next().is_none() {
            return Err("The font has no Unicode character map".into());
        }
        let color = font.colr().is_ok() || font.sbix().is_ok() || font.cbdt().is_ok();
        let shaping_font = harfrust::Font::new(data.font.clone(), data.index)
            .ok_or("Cannot prepare the font for text shaping")?;
        Ok(Self {
            data: Arc::new(data),
            shaping_font,
            color,
        })
    }

    fn font(&self) -> Option<FontRef<'_>> {
        FontRef::from_index(self.data.bytes(), self.data.index).ok()
    }

    fn has_base(&self, base: char) -> bool {
        self.font()
            .is_some_and(|font| font.charmap().map(base).is_some())
    }

    fn has_color_glyph(&self, glyph: GlyphId) -> bool {
        if !self.color {
            return false;
        }
        let Some(font) = self.font() else {
            return false;
        };
        font.color_glyphs().get(glyph).is_some()
            || font
                .bitmap_strikes()
                .iter()
                .any(|strike| strike.get(glyph).is_some())
    }

    fn shape_cluster(&self, cluster: &str) -> Option<GlyphId> {
        let base = cluster.chars().next()?;
        if !self.has_base(base) {
            return None;
        }
        let font = harfrust::ShaperFont::new(&self.shaping_font);
        let mut buffer = harfrust::Buffer::new();
        buffer.set_flags(harfrust::BufferFlags::REMOVE_DEFAULT_IGNORABLES);
        buffer.push_str(cluster);
        buffer.guess_segment_properties();
        harfrust::shape(&font, &mut buffer, Default::default()).ok()?;
        if !buffer.allocation_successful() {
            return None;
        }
        match buffer.glyph_infos() {
            [glyph] if glyph.glyph_id != GlyphId::NOTDEF.to_u32() => {
                Some(GlyphId::new(glyph.glyph_id))
            }
            _ => None,
        }
    }
}

const FALLBACK: [&str; 3] = [INCLUDED_FONT, COLOR, MONO];

struct BundledFonts {
    faces: [Option<FontFace>; 3],
    definitions: FontDefinitions,
}

fn bundled() -> &'static BundledFonts {
    static BUNDLED: OnceLock<BundledFonts> = OnceLock::new();
    BUNDLED.get_or_init(|| {
        let faces = [
            FontData::from_static(include_bytes!(
                "../assets/fonts/SarasaFixedSlabSC-Regular.ttf"
            )),
            FontData::from_static(include_bytes!(
                "../assets/fonts/OpenMoji-color-glyf_colr_0.ttf"
            )),
            FontData::from_static(include_bytes!("../assets/fonts/OpenMoji-black-glyf.ttf")),
        ]
        .map(|data| FontFace::new(data).ok());
        let mut definitions = FontDefinitions::default();
        let mut available: Vec<_> = FALLBACK
            .into_iter()
            .zip(&faces)
            .filter_map(|(name, face)| {
                definitions
                    .font_data
                    .insert(name.into(), Arc::clone(&face.as_ref()?.data));
                definitions
                    .families
                    .insert(FontFamily::Name(name.into()), vec![name.into()]);
                Some(name.to_owned())
            })
            .collect();
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            definitions
                .families
                .entry(family)
                .or_default()
                .splice(..0, available.iter().cloned());
        }
        if available.is_empty()
            && let Some(fallback) = definitions.families.get(&FontFamily::Proportional)
        {
            available.extend(fallback.iter().cloned());
        }
        definitions
            .families
            .insert(FontFamily::Name(ANNOTATION.into()), available);
        BundledFonts { faces, definitions }
    })
}

pub fn ui_definitions() -> FontDefinitions {
    bundled().definitions.clone()
}

fn read_custom_font(path: &Path) -> Result<(String, FontFace), String> {
    if !fs::metadata(path)
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err("Select a font file".into());
    }
    let mut data = Vec::new();
    File::open(path)
        .and_then(|file| file.take(MAX_FONT_BYTES + 1).read_to_end(&mut data))
        .map_err(|error| error.to_string())?;
    if data.len() as u64 > MAX_FONT_BYTES {
        return Err("Font exceeds 64 MiB".into());
    }
    let face = FontFace::new(FontData::from_owned(data))?;
    let name = face
        .font()
        .and_then(|font| {
            font.localized_strings(StringId::FULL_NAME)
                .english_or_first()
                .map(|name| name.chars().take(100).collect())
        })
        .unwrap_or_else(|| "Imported font".into());
    Ok((name, face))
}

impl TextFonts {
    /// Restore the last saved priority order. Built-in fonts are always present,
    /// and invalid or missing user-font entries are ignored.
    pub fn load(legacy_path: &Path) -> Self {
        let mut result = Self::default();
        let Some(base) = legacy_path.parent() else {
            return result;
        };
        let saved: Vec<Arc<str>> = std::fs::read(base.join("annotation-fonts.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let mut priorities = Vec::new();
        for id in saved.into_iter().take(35) {
            if priorities.contains(&id) {
                continue;
            }
            if FALLBACK.contains(&id.as_ref()) {
                priorities.push(id);
            } else if is_custom_id(&id) {
                let file = font_file(base, legacy_path, &id);
                if let Ok((name, face)) = read_custom_font(&file) {
                    result.custom.push(CustomFont {
                        id: Arc::clone(&id),
                        name,
                        face,
                    });
                    priorities.push(id);
                }
            }
        }
        if result.custom.is_empty()
            && let Ok((name, face)) = read_custom_font(legacy_path)
        {
            let id: Arc<str> = "legacy".into();
            result.custom.push(CustomFont {
                id: Arc::clone(&id),
                name,
                face,
            });
            priorities.insert(0, id);
        }
        for included in FALLBACK {
            if !priorities.iter().any(|id| id.as_ref() == included) {
                priorities.push(included.into());
            }
        }
        result.order = priorities;
        result
    }

    pub fn entries(&self) -> impl Iterator<Item = (&str, &str, bool)> {
        self.order.iter().filter_map(|id| {
            if FALLBACK.contains(&id.as_ref()) {
                return Some((id.as_ref(), id.as_ref(), true));
            }
            self.custom
                .iter()
                .find(|font| font.id == *id)
                .map(|font| (id.as_ref(), font.name.as_str(), false))
        })
    }

    fn save_priority(&self, legacy_path: &Path) -> Result<(), String> {
        let base = legacy_path.parent().ok_or("No font settings directory")?;
        fs::create_dir_all(base).map_err(|error| error.to_string())?;
        // Keep the previous configuration intact if serialization or a
        // storage write fails. The tempfile lives in the same directory, so
        // persist can replace the destination without a partial JSON write.
        let mut temporary =
            tempfile::NamedTempFile::new_in(base).map_err(|error| error.to_string())?;
        serde_json::to_writer_pretty(&mut temporary, &self.order)
            .map_err(|error| error.to_string())?;
        temporary.flush().map_err(|error| error.to_string())?;
        temporary
            .as_file()
            .sync_all()
            .map_err(|error| error.to_string())?;
        temporary
            .persist(base.join("annotation-fonts.json"))
            .map_err(|error| error.error.to_string())?;
        Ok(())
    }

    /// Add a system font to a private copy, without retaining a dependency on
    /// the OS installation path or distributing an additional bundled font.
    pub fn install(&mut self, source: &Path, legacy_path: &Path) -> Result<(), String> {
        if self.custom.len() >= 32 {
            return Err("At most 32 imported annotation fonts can be enabled".into());
        }
        let (name, face) = read_custom_font(source)?;
        if self.custom.iter().any(|existing| existing.name == name) {
            return Err("Font is already in the priority list".into());
        }
        let base = legacy_path.parent().ok_or("No font settings directory")?;
        let folder = base.join("annotation-fonts");
        fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_nanos();
        let id: Arc<str> = format!("font-{nanos}-{}", std::process::id()).into();
        let path = folder.join(format!("{id}.font"));
        fs::write(&path, face.data.bytes()).map_err(|error| error.to_string())?;
        self.custom.insert(
            0,
            CustomFont {
                id: Arc::clone(&id),
                name,
                face,
            },
        );
        self.order.insert(0, id);
        if let Err(error) = self.save_priority(legacy_path) {
            self.order.remove(0);
            self.custom.remove(0);
            let _ = fs::remove_file(path);
            return Err(error);
        }
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    pub fn move_font(&mut self, from: usize, to: usize, legacy_path: &Path) -> Result<(), String> {
        if from >= self.order.len() || to >= self.order.len() || from == to {
            return Ok(());
        }
        let item = self.order.remove(from);
        self.order.insert(to, item);
        if let Err(error) = self.save_priority(legacy_path) {
            // A write failure must not leave the displayed order different
            // from the one that will be loaded on the next launch.
            let item = self.order.remove(to);
            self.order.insert(from, item);
            return Err(error);
        }
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    pub fn remove_font(&mut self, id: &str, legacy_path: &Path) -> Result<(), String> {
        if !is_custom_id(id) {
            return Err("Built-in fonts cannot be removed".into());
        }
        let index = self
            .order
            .iter()
            .position(|item| item.as_ref() == id)
            .ok_or("Font is not in the priority list")?;
        let custom_index = self
            .custom
            .iter()
            .position(|font| font.id.as_ref() == id)
            .ok_or("Imported font data is missing")?;
        let removed_order = self.order.remove(index);
        let removed_font = self.custom.remove(custom_index);
        if let Err(error) = self.save_priority(legacy_path) {
            self.order.insert(index, removed_order);
            self.custom.insert(custom_index, removed_font);
            return Err(error);
        }
        // Only delete the private font copy once the settings have been
        // saved. An OS-level unlink failure can leave an orphaned file, but
        // must never restore a font the user has already removed.
        let base = legacy_path.parent().ok_or("No font settings directory")?;
        let file = font_file(base, legacy_path, id);
        if let Err(error) = fs::remove_file(file)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("OverInk: could not clean up removed font {id}: {error}");
        }
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    pub fn reset(&mut self, legacy_path: &Path) -> Result<(), String> {
        // One persisted transaction instead of rewriting the settings file
        // once for every imported font. Restore both collections on failure.
        let previous_order = std::mem::replace(
            &mut self.order,
            FALLBACK.into_iter().map(Arc::from).collect(),
        );
        let previous_custom = std::mem::take(&mut self.custom);
        if let Err(error) = self.save_priority(legacy_path) {
            self.order = previous_order;
            self.custom = previous_custom;
            return Err(error);
        }
        let base = legacy_path.parent().ok_or("No font settings directory")?;
        for font in &previous_custom {
            if let Err(error) = fs::remove_file(font_file(base, legacy_path, &font.id))
                && error.kind() != io::ErrorKind::NotFound
            {
                eprintln!(
                    "OverInk: could not clean up reset font {}: {error}",
                    font.id
                );
            }
        }
        self.revision = self.revision.wrapping_add(1);
        Ok(())
    }

    pub fn definitions(&self) -> FontDefinitions {
        let mut definitions = bundled().definitions.clone();
        for font in &self.custom {
            definitions
                .font_data
                .insert(font.id.as_ref().into(), font.face.data.clone());
            definitions.families.insert(
                FontFamily::Name(font.id.as_ref().into()),
                vec![font.id.as_ref().into()],
            );
        }
        let order: Vec<_> = self
            .order
            .iter()
            .filter(|id| definitions.font_data.contains_key(id.as_ref()))
            .map(|id| id.as_ref().to_owned())
            .collect();
        if !order.is_empty() {
            definitions
                .families
                .insert(FontFamily::Name(ANNOTATION.into()), order);
        }
        definitions
    }

    fn family_for_cluster(&self, cluster: &str) -> &str {
        let mut chars = cluster.chars();
        let Some(base) = chars.next() else {
            return ANNOTATION;
        };
        let mut selector = None;
        let mut sequence = false;
        for ch in chars {
            if selector.is_none() && matches!(ch, '\u{fe0e}' | '\u{fe0f}') {
                selector = Some(ch);
            }
            sequence |= matches!(ch, '\u{200d}' | '\u{20e3}' | '\u{1f3fb}'..='\u{1f3ff}' | '\u{e0020}'..='\u{e007f}')
                || matches!(base, '\u{1f1e6}'..='\u{1f1ff}')
                    && matches!(ch, '\u{1f1e6}'..='\u{1f1ff}');
        }
        if selector.is_none() && !sequence {
            return ANNOTATION;
        }

        let mut monochrome_fallback = None;
        for id in &self.order {
            let face = if let Some(index) = FALLBACK.iter().position(|name| *name == id.as_ref()) {
                let Some(face) = &bundled().faces[index] else {
                    continue;
                };
                face
            } else if let Some(font) = self.custom.iter().find(|font| font.id == *id) {
                &font.face
            } else {
                continue;
            };
            let Some(glyph) = face.shape_cluster(cluster) else {
                continue;
            };
            match selector {
                Some('\u{fe0f}') if !face.has_color_glyph(glyph) => {
                    monochrome_fallback.get_or_insert(id.as_ref());
                }
                Some('\u{fe0e}') if id.as_ref() == COLOR || face.has_color_glyph(glyph) => (),
                _ => return id,
            }
        }
        monochrome_fallback.unwrap_or(ANNOTATION)
    }

    pub fn layout(
        &self,
        ui: &Ui,
        text: &str,
        size: f32,
        color: Color32,
        width: f32,
    ) -> Arc<Galley> {
        let mut job = layout_job(text, width);
        self.fallback_runs(text, |range, family| {
            job.sections
                .push(layout_section(range, Arc::from(family), size, color));
        });
        ui.fonts_mut(|fonts| fonts.layout_job(job))
    }

    fn fallback_runs(&self, text: &str, mut append: impl FnMut(Range<usize>, &str)) {
        let mut current = ANNOTATION;
        let mut start = 0;
        for (index, cluster) in text.grapheme_indices(true) {
            let next = self.family_for_cluster(cluster);
            if next != current {
                if start < index {
                    append(start..index, current);
                }
                start = index;
                current = next;
            }
        }
        append(start..text.len(), current);
    }

    pub fn font_id(size: f32) -> FontId {
        FontId::new(size, FontFamily::Name(ANNOTATION.into()))
    }
}

/// One editor's fallback decisions. Galleys belong to egui's current glyph
/// atlas. Keep only the source and its family runs across passes.
#[derive(Default)]
pub(crate) struct LayoutRuns {
    revision: u64,
    text: String,
    runs: Vec<(usize, Arc<str>)>,
}

impl LayoutRuns {
    pub fn layout(
        &mut self,
        fonts: &TextFonts,
        ui: &Ui,
        text: &str,
        size: f32,
        color: Color32,
        width: f32,
    ) -> Arc<Galley> {
        if self.revision != fonts.revision || self.text != text || self.runs.is_empty() {
            self.revision = fonts.revision;
            self.text.clear();
            self.text.push_str(text);
            self.runs.clear();
            fonts.fallback_runs(text, |range, family| {
                self.runs.push((range.end, Arc::from(family)));
            });
        }
        let mut job = layout_job(text, width);
        job.sections.reserve(self.runs.len());
        let mut start = 0;
        for (end, family) in &self.runs {
            job.sections
                .push(layout_section(start..*end, Arc::clone(family), size, color));
            start = *end;
        }
        ui.fonts_mut(|fonts| fonts.layout_job(job))
    }
}

fn layout_job(text: &str, width: f32) -> LayoutJob {
    LayoutJob {
        text: text.to_owned(),
        wrap: TextWrapping {
            max_width: width,
            ..TextWrapping::default()
        },
        keep_trailing_whitespace: true,
        ..LayoutJob::default()
    }
}

fn layout_section(
    byte_range: Range<usize>,
    family: Arc<str>,
    size: f32,
    color: Color32,
) -> LayoutSection {
    LayoutSection {
        leading_space: 0.,
        byte_range: ByteIndex(byte_range.start)..ByteIndex(byte_range.end),
        format: TextFormat::simple(FontId::new(size, FontFamily::Name(family)), color),
    }
}

fn is_custom_id(id: &str) -> bool {
    id == "legacy"
        || (id.starts_with("font-")
            && id.len() <= 80
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'))
}

fn font_file(base: &Path, legacy_path: &Path, id: &str) -> PathBuf {
    if id == "legacy" {
        legacy_path.to_owned()
    } else {
        base.join("annotation-fonts").join(format!("{id}.font"))
    }
}

/// Read font names from standard OS font directories. Paths remain internal;
/// the settings UI only exposes family names and never asks for a file path.
pub fn installed_system_fonts() -> Vec<SystemFont> {
    let mut roots: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        if let Some(windir) = std::env::var_os("WINDIR") {
            roots.push(PathBuf::from(windir).join("Fonts"));
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            roots.push(PathBuf::from(local).join("Microsoft/Windows/Fonts"));
        }
    }
    #[cfg(target_os = "macos")]
    {
        roots.extend(["/System/Library/Fonts", "/Library/Fonts"].map(PathBuf::from));
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        roots.extend(["/usr/share/fonts", "/usr/local/share/fonts"].map(PathBuf::from));
    }
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "freebsd"))]
    if let Some(home) = std::env::var_os("HOME") {
        let home = PathBuf::from(home);
        #[cfg(target_os = "macos")]
        roots.push(home.join("Library/Fonts"));
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        roots.push(home.join(".local/share/fonts"));
    }
    let mut available = std::collections::BTreeMap::<String, PathBuf>::new();
    let mut examined = 0usize;
    while let Some(folder) = roots.pop() {
        let Ok(entries) = fs::read_dir(folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            // Never recurse through directory symlinks (which can form cycles).
            if kind.is_dir() {
                if roots.len() < 4096 {
                    roots.push(path);
                }
                continue;
            }
            let supported = path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "ttf" | "otf" | "ttc" | "otc"
                    )
                });
            if !supported {
                continue;
            }
            examined += 1;
            if examined > 512 {
                break;
            }
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_FONT_BYTES {
                continue;
            }
            let Ok(data) = fs::read(&path) else {
                continue;
            };
            let Ok(font) = FontRef::from_index(&data, 0) else {
                continue;
            };
            let name = font
                .localized_strings(StringId::FULL_NAME)
                .english_or_first()
                .map(|name| name.chars().take(100).collect::<String>());
            if let Some(name) = name.filter(|name| !name.is_empty()) {
                available.entry(name).or_insert(path);
            }
        }
        if examined > 512 {
            break;
        }
    }
    available
        .into_iter()
        .map(|(name, path)| SystemFont {
            search_name: name.to_lowercase(),
            name,
            path,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glyphs(fonts: &TextFonts, text: &str) -> Vec<(char, bool)> {
        let context = egui::Context::default();
        context.set_fonts(fonts.definitions());
        let mut glyphs = Vec::new();
        let frame = context.run_ui(egui::RawInput::default(), |ui| {
            let galley = fonts.layout(ui, text, 28., Color32::WHITE, 800.);
            glyphs = galley
                .rows
                .iter()
                .flat_map(|row| &row.glyphs)
                .filter(|glyph| !glyph.uv_rect.is_nothing())
                .map(|glyph| (glyph.chr, glyph.is_color))
                .collect();
        });
        frame.drop_without_applying_deltas();
        glyphs
    }

    #[test]
    fn editor_fallback_runs_follow_text_and_font_revision() {
        let mut fonts = TextFonts::default();
        let mut runs = LayoutRuns::default();
        let context = egui::Context::default();
        for (revision, text, width) in [
            (0, "标注 👩🏽‍🎨 🇨🇳 ⚽️ 1️⃣", 300.),
            (0, "标注 👩🏽‍🎨 🇨🇳 ⚽️ 1️⃣", 110.),
            (0, "预编辑 🇨🇳", 110.),
            (1, "预编辑 🇨🇳", 110.),
        ] {
            fonts.revision = revision;
            context.set_fonts(fonts.definitions());
            let output = context.run_ui(Default::default(), |ui| {
                let cached = runs.layout(&fonts, ui, text, 26., Color32::WHITE, width);
                let fresh = fonts.layout(ui, text, 26., Color32::WHITE, width);
                assert_eq!(cached.job, fresh.job);
            });
            output.drop_without_applying_deltas();
            assert_eq!(runs.revision, revision);
            assert_eq!(runs.text, text);
        }
    }

    #[test]
    fn failed_font_move_restores_the_original_priority_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let blocker = temp.path().join("not-a-directory");
        fs::write(&blocker, b"block")?;
        let mut fonts = TextFonts::default();
        let before = fonts.order.to_vec();

        assert!(
            fonts
                .move_font(0, 2, &blocker.join("annotation-font"))
                .is_err()
        );
        assert_eq!(fonts.order, before);
        assert_eq!(fonts.revision, 0);
        Ok(())
    }

    #[test]
    fn failed_removal_and_reset_preserve_font_entries() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("system-font.ttf");
        fs::write(
            &source,
            include_bytes!("../assets/fonts/SarasaFixedSlabSC-Regular.ttf"),
        )?;
        let settings = temp.path().join("annotation-font");
        let mut fonts = TextFonts::default();
        fonts.install(&source, &settings)?;
        assert_eq!(TextFonts::load(&settings).order, fonts.order);
        let id = fonts.custom[0].id.to_owned();
        let private_file = font_file(temp.path(), &settings, &id);
        assert!(private_file.exists());
        let before_revision = fonts.revision;

        let blocker = temp.path().join("blocked");
        fs::write(&blocker, b"block")?;
        let invalid_settings = blocker.join("annotation-font");
        assert!(fonts.remove_font(&id, &invalid_settings).is_err());
        assert!(fonts.reset(&invalid_settings).is_err());
        assert_eq!(fonts.custom.len(), 1);
        assert_eq!(fonts.order.first().map(AsRef::as_ref), Some(id.as_ref()));
        assert_eq!(fonts.revision, before_revision);
        assert!(private_file.exists());

        fonts.reset(&settings)?;
        assert!(fonts.custom.is_empty());
        assert_eq!(fonts.order, FALLBACK.map(Arc::<str>::from));
        assert!(!private_file.exists());
        Ok(())
    }

    #[test]
    fn empty_cluster_has_a_safe_default_family() {
        let fonts = TextFonts::default();
        assert_eq!(fonts.family_for_cluster(""), ANNOTATION);
        assert_eq!(fonts.family_for_cluster("ABC"), ANNOTATION);
    }

    #[test]
    fn chinese_text_and_emoji_sequences_share_a_line() {
        let fonts = TextFonts::default();
        assert_eq!(
            glyphs(&fonts, "中臺 1️⃣ 👩🏽‍🎨 🇨🇳 🏳️‍🌈 ☀️"),
            [
                ('中', false),
                ('臺', false),
                ('1', true),
                ('👩', true),
                ('🇨', true),
                ('🏳', true),
                ('☀', true)
            ]
        );
    }

    #[test]
    fn explicit_text_presentation_can_use_the_mono_emoji() {
        let fonts = TextFonts::default();
        assert_eq!(glyphs(&fonts, "✏︎ ✏️"), [('✏', false), ('✏', true)]);
    }

    #[test]
    fn explicit_emoji_presentation_prefers_actual_color_over_a_default_outline() {
        assert_eq!(
            glyphs(&TextFonts::default(), "⚽ ⚽️ ⚽︎"),
            [('⚽', false), ('⚽', true), ('⚽', false)]
        );
    }
}
