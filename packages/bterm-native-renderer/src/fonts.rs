//! Immutable, bounded font faces; third-party font database and scaler types stay private.
//!
//! The bundled faces and the families a configuration names are loaded up front. Any other
//! installed font is looked for only when text needs a character none of those has.

use std::{collections::HashMap, sync::Arc};

use swash::{CacheKey, FontRef};

use crate::text::TextStyle;

#[path = "system_fonts.rs"]
mod system_fonts;
use system_fonts::{FaceData, SystemFonts, is_named};

/// The most faces loaded at once. Mapped, they cost address space, not memory.
const MAX_FONTS: usize = 256;
/// Clusters whose face is remembered; past this they are found anew.
const MAX_SELECTIONS: usize = 4096;

/// Validate the tables consumed by the configured Swash shape/raster path before
/// retaining a face. No byte slicing/rebasing: collection table offsets remain
/// relative to the complete file. This is not a replacement for raster errors.
fn supports_renderer(font: FontRef<'_>) -> bool {
    let table = |tag| font.table(swash::tag_from_bytes(tag));
    let glyphs = table(b"maxp")
        .and_then(|bytes| bytes.get(4..6))
        .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]));
    let Some(glyphs) = glyphs.filter(|&count| count > 0) else {
        return false;
    };
    let metrics_valid = |header, metrics| {
        let count = table(header)
            .and_then(|bytes| bytes.get(34..36))
            .map(|bytes| u16::from_be_bytes([bytes[0], bytes[1]]));
        count.is_some_and(|count| {
            count > 0
                && count <= glyphs
                && table(metrics).is_some_and(|bytes| {
                    bytes.len() >= usize::from(count) * 4 + usize::from(glyphs - count) * 2
                })
        })
    };
    if !metrics_valid(b"hhea", b"hmtx")
        || (table(b"vhea").is_some() && !metrics_valid(b"vhea", b"vmtx"))
    {
        return false;
    }
    // These are exactly the source families requested by text.rs (no legacy
    // Apple bdat/bloc and no monochrome bitmap source in that render list).
    (table(b"glyf").is_some() && table(b"loca").is_some())
        || table(b"CFF ").is_some()
        || table(b"CFF2").is_some()
        || (table(b"COLR").is_some() && table(b"CPAL").is_some())
        || table(b"sbix").is_some()
        || (table(b"CBDT").is_some() && table(b"CBLC").is_some())
}

/// Cheap to clone: the font's bytes are shared.
#[derive(Clone)]
pub(crate) struct Face {
    data: FaceData,
    offset: u32,
    key: CacheKey,
    style: TextStyle,
    families: Vec<String>,
    priority: usize,
    /// Whether it has colour glyphs.
    color: bool,
}

impl Face {
    pub(crate) fn font(&self) -> FontRef<'_> {
        FontRef {
            data: &self.data,
            offset: self.offset,
            key: self.key,
        }
    }
}

pub(crate) struct Fonts {
    faces: Vec<Face>,
    system: System,
    /// The face found for each cluster and style that the loaded faces alone did not settle.
    selections: HashMap<(Box<str>, TextStyle, Form), usize>,
}

/// How a character that is both a symbol and an emoji is to look.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Form {
    /// In colour, or at least as an emoji.
    Emoji,
    /// A plain symbol that goes with text.
    Text,
    /// As the best face has it.
    Any,
}

impl Form {
    /// What `text` in `columns` cells asks for. A program gives an emoji two cells, so a symbol
    /// in one is text unless it says otherwise.
    fn of(text: &str, columns: u16) -> Self {
        if text.contains('\u{fe0f}') {
            Self::Emoji
        } else if text.contains('\u{fe0e}') {
            Self::Text
        } else if text
            .chars()
            .any(|ch| (0x1f000..=0x1faff).contains(&(ch as u32)))
        {
            Self::Emoji
        } else if columns <= 1 {
            Self::Text
        } else {
            Self::Any
        }
    }

    /// Whether `font`, which has all of `text`, has it in this form.
    fn suits(self, font: FontRef<'_>, color: bool, text: &str) -> bool {
        match self {
            Self::Emoji => color,
            Self::Text => !color && !is_emoji_wide(font, text),
            Self::Any => true,
        }
    }
}

/// Whether a glyph for `text` is as wide as only emoji are. Fonts of emoji without colour have
/// nothing else that tells: the bundled one draws a button for a symbol that text has as a dot.
fn is_emoji_wide(font: FontRef<'_>, text: &str) -> bool {
    let em = f32::from(font.metrics(&[]).units_per_em);
    let glyphs = font.glyph_metrics(&[]);
    let map = font.charmap();
    text.chars()
        .any(|ch| glyphs.advance_width(map.map(ch)) > em * 1.1)
}

/// Where faces beyond the loaded ones come from.
enum System {
    /// Nowhere: only the loaded faces are used.
    None,
    /// The machine's fonts, not asked for yet.
    Unlisted,
    Listed(Arc<SystemFonts>),
}

impl Fonts {
    fn empty() -> Self {
        Self {
            faces: Vec::new(),
            system: System::None,
            selections: HashMap::new(),
        }
    }

    pub(crate) fn bundled() -> Self {
        let mut fonts = Self::empty();
        for face in bmux_fonts::bundled_fonts_for_preset(bmux_fonts::FontPreset::GhosttyNerd) {
            let style = match face.style {
                bmux_fonts::FontStyle::Regular => TextStyle::default(),
                bmux_fonts::FontStyle::Bold => TextStyle {
                    bold: true,
                    italic: false,
                },
                bmux_fonts::FontStyle::Italic => TextStyle {
                    bold: false,
                    italic: true,
                },
                bmux_fonts::FontStyle::BoldItalic => TextStyle {
                    bold: true,
                    italic: true,
                },
            };
            fonts.add(
                FaceData::Bundled(face.data),
                0,
                style,
                vec![face.family.to_owned()],
            );
        }
        // The existing OFL diagram derivative supplies deterministic monochrome emoji
        // fallback without requiring a host font installation.
        fonts.add(
            FaceData::Bundled(bmux_fonts::DIAGRAM_FONT),
            0,
            TextStyle::default(),
            vec![bmux_fonts::DIAGRAM_FONT_FAMILY.to_owned()],
        );
        fonts
    }

    fn add(&mut self, data: FaceData, index: u32, style: TextStyle, families: Vec<String>) {
        if self.faces.len() >= MAX_FONTS {
            return;
        }
        if let Some(font) = FontRef::from_index(&data, index as usize) {
            // Character coverage alone does not establish renderer compatibility.
            // For example, macOS NISC18030 has cmap + legacy bdat/bloc/bhed,
            // but no horizontal metrics or a source understood by Swash. Passing
            // it to the shaper underflows Swash's zero long-metric count in debug
            // builds and fails rasterization in release builds. Do not let such a
            // face shadow a usable fallback for the same character.
            if !supports_renderer(font) {
                return;
            }
            let offset = font.offset;
            let color = has_color(font);
            self.faces.push(Face {
                data,
                offset,
                key: CacheKey::new(),
                style,
                families,
                priority: 0,
                color,
            });
        }
    }

    /// The bundled faces and the installed ones of the families named, best first, with every
    /// other installed font to fall back to.
    pub(crate) fn configured(family: Option<&str>, fallback: &[String]) -> Self {
        Self::configured_from(family, fallback, SystemFonts::shared)
    }

    fn configured_from(
        family: Option<&str>,
        fallback: &[String],
        system: impl FnOnce(&[&str]) -> Arc<SystemFonts>,
    ) -> Self {
        let mut fonts = Self::bundled();
        fonts.system = System::Unlisted;
        for face in &mut fonts.faces {
            face.priority = family_rank(&face.families, family, fallback, true);
        }
        // Bundled families need no search of the machine.
        let wanted: Vec<&str> = family
            .into_iter()
            .chain(fallback.iter().map(String::as_str))
            .filter(|name| {
                !fonts
                    .faces
                    .iter()
                    .any(|face| is_named(&face.families, name))
            })
            .collect();
        if !wanted.is_empty() {
            let system = system(&wanted);
            for face in &system.faces {
                let priority = family_rank(&face.families, family, fallback, false);
                // Past the last fallback: not named, so left until text needs it.
                if priority <= fallback.len()
                    && let Some(data) = system.data(face)
                {
                    let before = fonts.faces.len();
                    fonts.add(data.clone(), face.index, face.style, face.families.clone());
                    if let Some(face) = fonts.faces.get_mut(before) {
                        face.priority = priority;
                    }
                }
            }
            fonts.system = System::Listed(system);
        }
        fonts.faces.sort_by_key(|face| {
            (
                face.priority,
                u8::from(face.style.bold) + u8::from(face.style.italic),
            )
        });
        fonts
    }

    pub(crate) fn get(&self, index: usize) -> &Face {
        &self.faces[index]
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.faces.is_empty()
    }

    /// Whether a loaded or installed face has all of `text`.
    #[cfg(test)]
    pub(crate) fn covered(&mut self, text: &str) -> bool {
        let index = self.select(text, TextStyle::default(), 1);
        covers(self.faces[index].font(), text)
    }

    /// Whether the face cells are measured by has all of `text`.
    pub(crate) fn first_covers(&self, text: &str) -> bool {
        self.faces
            .first()
            .is_some_and(|face| covers(face.font(), text))
    }

    /// The face to draw `text`, which takes `columns` cells, in `style` with: the best loaded
    /// one having all of it in the form it asks for, else an installed one, loaded now, else a
    /// loaded one having it in another form. The first face when nothing has it.
    pub(crate) fn select(&mut self, text: &str, style: TextStyle, columns: u16) -> usize {
        let form = Form::of(text, columns);
        let loaded = self
            .faces
            .iter()
            .enumerate()
            .filter(|(_, face)| covers(face.font(), text))
            .map(|(index, face)| {
                let suits = form.suits(face.font(), face.color, text);
                ((!suits, face.priority, mismatch(face.style, style)), index)
            })
            .min()
            .map(|((unsuited, ..), index)| (index, !unsuited));
        if let Some((index, true)) = loaded {
            return index;
        }
        let key = (Box::from(text), style, form);
        if let Some(index) = self.selections.get(&key) {
            return *index;
        }
        // The right form is worth looking for even when a loaded face has another.
        let form = if loaded.is_some() { form } else { Form::Any };
        let index = self
            .load_covering(text, style, form)
            .or(loaded.map(|(index, _)| index))
            .unwrap_or(0);
        if self.selections.len() >= MAX_SELECTIONS {
            self.selections.clear();
        }
        self.selections.insert(key, index);
        index
    }

    /// Load the best installed face having all of `text` in `form`.
    fn load_covering(&mut self, text: &str, style: TextStyle, form: Form) -> Option<usize> {
        let system = match &self.system {
            System::None => return None,
            System::Unlisted => SystemFonts::shared(&[]),
            System::Listed(system) => Arc::clone(system),
        };
        self.system = System::Listed(Arc::clone(&system));
        // In the list's order for each step away from the style wanted.
        let mut best = None;
        for face in &system.faces {
            let off = mismatch(face.style, style);
            if best.is_some_and(|(_, least)| least <= off) {
                continue;
            }
            let Some(data) = system.data(face) else {
                continue;
            };
            if FontRef::from_index(data, face.index as usize)
                .is_some_and(|font| covers(font, text) && form.suits(font, has_color(font), text))
            {
                best = Some((face, off));
                if off == 0 {
                    break;
                }
            }
        }
        let (face, _) = best?;
        let index = self.faces.len();
        self.add(
            system.data(face)?.clone(),
            face.index,
            face.style,
            face.families.clone(),
        );
        let added = self.faces.get_mut(index)?;
        // Behind everything named or bundled.
        added.priority = usize::MAX;
        Some(index)
    }
}

/// Whether `font` has a glyph for every character of `text` that needs one.
fn covers(font: FontRef<'_>, text: &str) -> bool {
    let map = font.charmap();
    text.chars()
        .all(|ch| matches!(ch, '\u{200d}' | '\u{fe0e}' | '\u{fe0f}') || map.map(ch) != 0)
}

fn has_color(font: FontRef<'_>) -> bool {
    [b"COLR", b"CBDT", b"sbix"]
        .into_iter()
        .any(|tag| font.table(swash::tag_from_bytes(tag)).is_some())
}

/// How many of bold and italic differ.
fn mismatch(a: TextStyle, b: TextStyle) -> u8 {
    u8::from(a.bold != b.bold) + u8::from(a.italic != b.italic)
}

/// Requested families precede the bundled safety net. Unknown names are ignored;
/// installed-font enumeration order never decides equal-priority fallback.
fn family_rank(
    names: &[String],
    family: Option<&str>,
    fallback: &[String],
    bundled: bool,
) -> usize {
    let matches = |requested: &str| {
        names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(requested))
    };
    if family.is_some_and(matches) {
        return 0;
    }
    if family.is_none() && bundled {
        return 0;
    }
    if let Some(index) = fallback.iter().position(|name| matches(name)) {
        return index + 1;
    }
    fallback.len() + if bundled { 1 } else { 2 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_families_have_ordered_case_insensitive_priority() {
        let names = vec!["Chosen Mono".to_owned()];
        let fallback = vec!["Other Mono".to_owned(), "chosen mono".to_owned()];
        assert_eq!(
            family_rank(&names, Some("CHOSEN MONO"), &fallback, false),
            0
        );
        assert_eq!(
            family_rank(&names, Some("Unavailable"), &fallback, false),
            2
        );
        assert_eq!(family_rank(&names, None, &fallback, true), 0);
        assert_eq!(family_rank(&names, Some("Unavailable"), &[], true), 1);
        assert_eq!(family_rank(&names, Some("Unavailable"), &[], false), 2);
    }

    #[test]
    fn selected_bundled_family_controls_metrics_and_style_order() {
        // Exercise selection without depending on installed family names.
        let mut fonts = Fonts::bundled();
        let requested = Some(bmux_fonts::DIAGRAM_FONT_FAMILY);
        for face in &mut fonts.faces {
            face.priority = family_rank(&face.families, requested, &[], true);
        }
        fonts.faces.sort_by_key(|face| {
            (
                face.priority,
                u8::from(face.style.bold) + u8::from(face.style.italic),
            )
        });
        assert!(
            fonts
                .get(0)
                .families
                .iter()
                .any(|name| name == bmux_fonts::DIAGRAM_FONT_FAMILY)
        );
        assert_eq!(fonts.select("ABC", TextStyle::default(), 1), 0);
    }

    /// A machine with two fonts in files: one ordinary, one not a font.
    fn machine(name: &str) -> (std::path::PathBuf, Arc<SystemFonts>) {
        let directory =
            std::env::temp_dir().join(format!("bterm-fonts-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("diagram.ttf"), bmux_fonts::DIAGRAM_FONT).unwrap();
        std::fs::write(directory.join("broken.ttf"), b"not a font").unwrap();
        let mut database = bmux_fonts::system::FontDatabase::new();
        database.load_fonts_dir(&directory);
        (directory, Arc::new(SystemFonts::new(database)))
    }

    #[test]
    fn bundled_faces_are_not_copied_and_need_no_search() {
        let fonts = Fonts::configured_from(
            Some("jetbrainsmono nerd font"),
            &[bmux_fonts::DIAGRAM_FONT_FAMILY.to_owned()],
            |_| panic!("every family named is bundled"),
        );
        assert!(
            fonts
                .faces
                .iter()
                .all(|face| matches!(face.data, FaceData::Bundled(_)))
        );
        assert!(matches!(fonts.system, System::Unlisted));
    }

    #[test]
    fn named_families_are_loaded_first_and_mapped() {
        let (directory, system) = machine("named");
        let family = system.faces[0].families[0].clone();
        // Hide the bundled face of that name: this one is to be found on the machine.
        let mut fonts = Fonts::configured_from(Some("Not Installed"), &[], |wanted| {
            assert_eq!(wanted, ["Not Installed"]);
            Arc::clone(&system)
        });
        assert_eq!(fonts.faces.len(), Fonts::bundled().faces.len());
        assert!(fonts.select("A", TextStyle::default(), 1) < fonts.faces.len());
        let data = system.data(&system.faces[0]).unwrap();
        assert!(matches!(data, FaceData::Mapped(_)), "{family}");
        std::fs::remove_dir_all(directory).unwrap();
        // Mapped before, still readable.
        assert_eq!(&data[..], bmux_fonts::DIAGRAM_FONT);
    }

    #[test]
    fn installed_fonts_are_loaded_for_text_the_loaded_ones_lack() {
        let (directory, system) = machine("lazy");
        let mut fonts = Fonts::bundled();
        // Without the bundled copy of the machine's font, its emoji are missing.
        fonts
            .faces
            .retain(|face| face.families[0] != bmux_fonts::DIAGRAM_FONT_FAMILY);
        let loaded = fonts.faces.len();
        assert_eq!(fonts.select("😀", TextStyle::default(), 2), 0, "no system");
        fonts.selections.clear();
        fonts.system = System::Listed(system);
        assert_eq!(fonts.select("A", TextStyle::default(), 1), 0);
        assert_eq!(fonts.faces.len(), loaded, "nothing was missing");
        let found = fonts.select("😀", TextStyle::default(), 2);
        assert_eq!(found, loaded);
        assert!(covers(fonts.get(found).font(), "😀"));
        // Found once, for this and for other text it has; and never ahead of a loaded face.
        assert_eq!(fonts.select("😀", TextStyle::default(), 2), found);
        assert_eq!(fonts.select("A", TextStyle::default(), 1), 0);
        // What nothing has is drawn as missing, by the first face, and remembered.
        assert_eq!(fonts.select("\u{10fffd}", TextStyle::default(), 1), 0);
        assert_eq!(fonts.faces.len(), loaded + 1);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn primary_data() -> Vec<u8> {
        bmux_fonts::bundled_fonts_for_preset(bmux_fonts::FontPreset::GhosttyNerd)[0]
            .data
            .to_vec()
    }

    fn table_record(data: &[u8], tag: &[u8; 4]) -> usize {
        let count = usize::from(u16::from_be_bytes([data[4], data[5]]));
        (0..count)
            .map(|index| 12 + index * 16)
            .find(|&offset| &data[offset..offset + 4] == tag)
            .unwrap()
    }

    #[test]
    fn admission_rejects_missing_and_zero_metrics_before_shaping() {
        let original = primary_data();
        assert!(supports_renderer(
            FontRef::from_index(&original, 0).unwrap()
        ));
        let mut data = original.clone();
        let record = table_record(&data, b"hhea");
        let offset = u32::from_be_bytes(data[record + 8..record + 12].try_into().unwrap()) as usize;
        data[offset + 34..offset + 36].fill(0);
        assert!(!supports_renderer(FontRef::from_index(&data, 0).unwrap()));
        // Removing the complete directory entry preserves the sorted directory,
        // modelling the absent hhea in the legacy Apple bitmap-only face.
        let mut data = original;
        let record = table_record(&data, b"hhea");
        let count = u16::from_be_bytes([data[4], data[5]]);
        data.copy_within(record + 16..12 + usize::from(count) * 16, record);
        data[4..6].copy_from_slice(&(count - 1).to_be_bytes());
        assert!(!supports_renderer(FontRef::from_index(&data, 0).unwrap()));
        let mut fonts = Fonts::empty();
        fonts.add(
            FaceData::Held(data.into()),
            0,
            TextStyle::default(),
            Vec::new(),
        );
        assert!(fonts.is_empty());
    }

    #[test]
    fn collection_face_keeps_full_file_and_directory_offset() {
        let data = primary_data();
        // A minimal one-face TTC built from the existing real bundled font.
        // All SFNT table offsets must be rebased by the TTC header length.
        const HEADER: u32 = 16;
        let mut collection = b"ttcf\x00\x01\x00\x00\x00\x00\x00\x01\x00\x00\x00\x10".to_vec();
        collection.extend_from_slice(&data);
        let count = usize::from(u16::from_be_bytes([data[4], data[5]]));
        for index in 0..count {
            let offset = HEADER as usize + 12 + index * 16 + 8;
            let value = u32::from_be_bytes(collection[offset..offset + 4].try_into().unwrap());
            collection[offset..offset + 4].copy_from_slice(&(value + HEADER).to_be_bytes());
        }
        let mut fonts = Fonts::empty();
        fonts.add(
            FaceData::Held(collection.clone().into()),
            0,
            TextStyle::default(),
            Vec::new(),
        );
        assert_eq!(fonts.faces.len(), 1);
        let font = fonts.get(0).font();
        assert_eq!(font.offset, HEADER);
        assert_eq!(font.data.len(), collection.len());
        assert!(supports_renderer(font));
        assert_ne!(font.charmap().map('M'), 0);
        assert!(
            font.glyph_metrics(&[])
                .advance_width(font.charmap().map('M'))
                > 0.0
        );
    }

    #[test]
    fn a_symbol_in_one_cell_is_text_unless_it_says_otherwise() {
        for (text, columns, form) in [
            ("✳", 1, Form::Text),
            ("✳\u{fe0f}", 2, Form::Emoji),
            ("⭐", 2, Form::Any),
            ("⭐\u{fe0e}", 2, Form::Text),
            ("😀", 2, Form::Emoji),
            ("A", 1, Form::Text),
        ] {
            assert_eq!(Form::of(text, columns), form, "{text:?}");
        }
        // The bundled diagram face has this only as an emoji, the primary face not at all.
        let fonts = Fonts::bundled();
        let symbol = fonts
            .faces
            .iter()
            .find(|face| covers(face.font(), "✳"))
            .expect("bundled");
        assert_eq!(symbol.families[0], bmux_fonts::DIAGRAM_FONT_FAMILY);
        assert!(!Form::Text.suits(symbol.font(), symbol.color, "✳"));
        assert!(Form::Text.suits(symbol.font(), symbol.color, "✶"));
    }

    #[test]
    fn text_prefers_an_installed_symbol_to_a_bundled_emoji() {
        // The machine's font has a plain ✳: the primary face with its ✶ under that character.
        let mut data = primary_data();
        let map = table_record(&data, b"cmap");
        let start = u32::from_be_bytes(data[map + 8..map + 12].try_into().unwrap()) as usize;
        let length = u32::from_be_bytes(data[map + 12..map + 16].try_into().unwrap()) as usize;
        let star = FontRef::from_index(&data, 0).unwrap().charmap().map('✶');
        // One format 12 group, which is shorter than the table it takes the place of.
        let mut table = vec![0, 0, 0, 1, 0, 3, 0, 10, 0, 0, 0, 12, 0, 12, 0, 0];
        for value in [28, 0, 1, 0x2733, 0x2733, u32::from(star)] {
            table.extend_from_slice(&value.to_be_bytes());
        }
        assert!(table.len() <= length);
        data[start..start + table.len()].copy_from_slice(&table);
        let mut database = bmux_fonts::system::FontDatabase::new();
        database.load_font_data(data);
        let mut fonts = Fonts::bundled();
        let loaded = fonts.faces.len();
        let emoji = fonts.select("✳", TextStyle::default(), 1);
        assert!(emoji < loaded, "without a machine's fonts, the emoji");
        fonts.selections.clear();
        fonts.system = System::Listed(Arc::new(SystemFonts::new(database)));
        assert_eq!(fonts.select("✳", TextStyle::default(), 1), loaded);
        assert_eq!(fonts.select("✳", TextStyle::default(), 1), loaded, "kept");
        assert_eq!(fonts.select("✳\u{fe0f}", TextStyle::default(), 2), emoji);
    }
}
