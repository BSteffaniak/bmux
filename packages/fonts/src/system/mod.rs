//! System font discovery and CSS font matching, replacing `fontdb`.
//!
//! [`FontDatabase`] collects font sources (files, directories, the platform font
//! directories and in-memory data). File lists are gathered eagerly but cheaply; face
//! metadata (families, weight, stretch, style) is parsed on the first query, and Unicode
//! coverage is computed per face only when fallback needs it. Directory listings are
//! sorted, so results are deterministic for a given set of files.
//!
//! Platform directories: on Linux and other Unix systems the XDG data directories
//! (`$XDG_DATA_HOME/fonts`, `~/.fonts`, `$XDG_DATA_DIRS/*/fonts`) plus every `<dir>` named
//! by `/etc/fonts/fonts.conf` and the user's `fontconfig/fonts.conf` (parsed directly; no
//! libfontconfig); on macOS `/System/Library/Fonts` (and `Supplemental`),
//! `/Library/Fonts` and `~/Library/Fonts`; on Windows `%WINDIR%\Fonts` and the per-user
//! `%LOCALAPPDATA%\Microsoft\Windows\Fonts`.
//!
//! [`FontDatabase::query`] implements the CSS Fonts 4 font matching algorithm (§5.2):
//! family by family, narrowing candidates by `font-stretch`, then `font-style`, then
//! `font-weight`, honouring variable-font axis ranges. [`FontDatabase::fallback`] finds a
//! face covering a code point when the requested families do not.

pub mod fontconfig;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::face::Face;
use crate::reader::Tag;

const MAX_FILE: u64 = 256 << 20;
const MAX_FILES: usize = 100_000;
const MAX_DEPTH: usize = 16;

/// `font-style`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Style {
    /// Upright.
    #[default]
    Normal,
    /// Italic.
    Italic,
    /// Oblique.
    Oblique,
}

/// A family in a CSS family list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Family {
    /// A named family (matched case-insensitively).
    Name(String),
    /// `serif`.
    Serif,
    /// `sans-serif`.
    SansSerif,
    /// `monospace`.
    Monospace,
    /// `cursive`.
    Cursive,
    /// `fantasy`.
    Fantasy,
    /// `system-ui`.
    SystemUi,
    /// `emoji`.
    Emoji,
    /// `math`.
    Math,
}

impl Family {
    /// Parse one CSS family name (quotes removed by the caller); generic keywords map to
    /// generic families.
    #[must_use]
    pub fn parse(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "serif" => Self::Serif,
            "sans-serif" => Self::SansSerif,
            "monospace" => Self::Monospace,
            "cursive" => Self::Cursive,
            "fantasy" => Self::Fantasy,
            "system-ui" => Self::SystemUi,
            "emoji" => Self::Emoji,
            "math" => Self::Math,
            _ => Self::Name(name.trim().to_owned()),
        }
    }

    const fn generic_key(&self) -> Option<&'static str> {
        Some(match self {
            Self::Name(_) => return None,
            Self::Serif => "serif",
            Self::SansSerif => "sans-serif",
            Self::Monospace => "monospace",
            Self::Cursive => "cursive",
            Self::Fantasy => "fantasy",
            Self::SystemUi => "system-ui",
            Self::Emoji => "emoji",
            Self::Math => "math",
        })
    }
}

/// A font request.
#[derive(Debug, Clone, PartialEq)]
pub struct FontQuery {
    /// Family list in preference order.
    pub families: Vec<Family>,
    /// `font-weight` (1..=1000).
    pub weight: f32,
    /// `font-stretch` as a percentage.
    pub stretch: f32,
    /// `font-style`.
    pub style: Style,
}

impl Default for FontQuery {
    fn default() -> Self {
        Self {
            families: vec![Family::SansSerif],
            weight: 400.0,
            stretch: 100.0,
            style: Style::Normal,
        }
    }
}

/// Where a face's data lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontSource {
    /// A file on disk.
    File(PathBuf),
    /// Data held in memory.
    Memory(Arc<[u8]>),
}

/// An opaque face handle within one database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FaceId(pub usize);

/// Metadata of one face.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceInfo {
    /// Source of the font data.
    pub source: FontSource,
    /// Collection index.
    pub index: u32,
    /// Family names (typographic and legacy, every language).
    pub families: Vec<String>,
    /// PostScript name.
    pub postscript_name: Option<String>,
    /// Full name.
    pub full_name: Option<String>,
    /// Weight range (min, max); equal for static fonts.
    pub weight: (f32, f32),
    /// Stretch range in percent.
    pub stretch: (f32, f32),
    /// Style.
    pub style: Style,
    /// Whether the face is monospaced.
    pub monospace: bool,
    /// Whether the face has colour glyph tables.
    pub color: bool,
}

struct Entry {
    info: FaceInfo,
    coverage: OnceLock<Vec<(u32, u32)>>,
}

/// A collection of font faces with CSS matching and code point fallback.
pub struct FontDatabase {
    pending: Vec<FontSource>,
    entries: Vec<Entry>,
    indexed: bool,
    generics: BTreeMap<&'static str, Vec<String>>,
}

impl std::fmt::Debug for FontDatabase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FontDatabase")
            .field("pending", &self.pending.len())
            .field("faces", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl Default for FontDatabase {
    fn default() -> Self {
        Self::new()
    }
}

fn default_generics() -> BTreeMap<&'static str, Vec<String>> {
    let list = |names: &[&str]| names.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let mut m = BTreeMap::new();
    m.insert(
        "serif",
        list(&[
            "Times New Roman",
            "Times",
            "DejaVu Serif",
            "Liberation Serif",
            "Noto Serif",
            "FreeSerif",
            "Georgia",
            "TeX Gyre Termes",
        ]),
    );
    m.insert(
        "sans-serif",
        list(&[
            "Helvetica",
            "Arial",
            "DejaVu Sans",
            "Liberation Sans",
            "Noto Sans",
            "Segoe UI",
            "Roboto",
            "FreeSans",
            "TeX Gyre Heros",
        ]),
    );
    m.insert(
        "monospace",
        list(&[
            "SF Mono",
            "Menlo",
            "Consolas",
            "DejaVu Sans Mono",
            "Liberation Mono",
            "Noto Sans Mono",
            "JetBrains Mono",
            "Fira Code",
            "Courier New",
            "FreeMono",
        ]),
    );
    m.insert(
        "cursive",
        list(&[
            "Apple Chancery",
            "Comic Sans MS",
            "TeX Gyre Chorus",
            "URW Chancery L",
        ]),
    );
    m.insert("fantasy", list(&["Papyrus", "Impact"]));
    m.insert(
        "system-ui",
        list(&[
            "SF Pro",
            ".SF NS",
            "Segoe UI",
            "Cantarell",
            "Ubuntu",
            "Noto Sans",
            "DejaVu Sans",
        ]),
    );
    m.insert(
        "emoji",
        list(&[
            "Apple Color Emoji",
            "Segoe UI Emoji",
            "Noto Color Emoji",
            "Twemoji Mozilla",
            "Noto Emoji",
        ]),
    );
    m.insert(
        "math",
        list(&[
            "STIX Two Math",
            "Cambria Math",
            "Latin Modern Math",
            "DejaVu Math TeX Gyre",
            "Noto Sans Math",
        ]),
    );
    m
}

/// The platform font directories (see the module docs), in search order.
#[must_use]
pub fn platform_font_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(target_os = "macos") {
        dirs.extend(
            [
                "/System/Library/Fonts",
                "/System/Library/Fonts/Supplemental",
                "/Library/Fonts",
                "/Network/Library/Fonts",
            ]
            .map(PathBuf::from),
        );
        if let Some(h) = &home {
            dirs.push(h.join("Library/Fonts"));
        }
    } else if cfg!(windows) {
        let windir = std::env::var_os("WINDIR")
            .or_else(|| std::env::var_os("SystemRoot"))
            .map_or_else(|| PathBuf::from("C:\\Windows"), PathBuf::from);
        dirs.push(windir.join("Fonts"));
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            dirs.push(PathBuf::from(local).join("Microsoft\\Windows\\Fonts"));
        }
    } else {
        let env = fontconfig::Env::from_process();
        if let Some(d) = &env.xdg_data_home {
            dirs.push(d.join("fonts"));
        }
        if let Some(h) = &home {
            dirs.push(h.join(".fonts"));
        }
        let data_dirs = std::env::var("XDG_DATA_DIRS")
            .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_owned());
        for d in data_dirs.split(':').filter(|d| !d.is_empty()) {
            dirs.push(Path::new(d).join("fonts"));
        }
        let mut configs = vec![
            std::env::var_os("FONTCONFIG_FILE")
                .map_or_else(|| PathBuf::from("/etc/fonts/fonts.conf"), PathBuf::from),
        ];
        if let Some(c) = &env.xdg_config_home {
            configs.push(c.join("fontconfig/fonts.conf"));
        }
        for c in configs {
            dirs.extend(fontconfig::font_dirs(&c, &env));
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    dirs
}

fn is_font_file(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "ttf" | "otf" | "ttc" | "otc" | "woff" | "woff2"
        )
    })
}

fn collect_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_DEPTH || out.len() >= MAX_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            collect_files(&p, depth + 1, out);
        } else if is_font_file(&p) {
            out.push(p);
        }
    }
}

/// The tables indexing reads ([`read_info`]), and those whose presence alone it reads.
const INDEX_TABLES: [&[u8; 4]; 7] = [
    b"head", b"maxp", b"hhea", b"OS/2", b"post", b"name", b"fvar",
];
const PRESENCE_TABLES: [&[u8; 4]; 3] = [b"COLR", b"sbix", b"CBDT"];

/// A compact SFNT (or collection) of what indexing reads from the font file at `path`:
/// its table directories and the few small tables [`read_info`] looks at, read by range,
/// so indexing a large font (a CJK face is tens of megabytes) never holds it whole.
/// `None` when the file is not a plain SFNT or collection (WOFF and WOFF2 are decoded
/// whole) or cannot be read.
fn index_tables(path: &Path) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let mut read_at = |offset: u64, len: usize| -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len];
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(&mut buf).ok()?;
        Some(buf)
    };
    let be32 = |b: &[u8], at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
    };
    let be16 = |b: &[u8], at: usize| -> Option<u16> {
        Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
    };
    let head = read_at(0, 12)?;
    let (collection, dirs): (bool, Vec<u32>) = match &head[..4] {
        b"ttcf" => {
            let count = be32(&head, 8)?.min(256);
            let offsets = read_at(12, 4 * count as usize)?;
            let dirs = (0..count as usize)
                .map(|i| be32(&offsets, 4 * i))
                .collect::<Option<_>>()?;
            (true, dirs)
        }
        [0, 1, 0, 0] | b"true" | b"typ1" | b"OTTO" => (false, vec![0]),
        _ => return None,
    };
    // Each face's directory: (version, kept records as (tag, original offset, length)).
    let mut faces = Vec::with_capacity(dirs.len());
    for &dir in &dirs {
        let top = read_at(u64::from(dir), 12)?;
        let count = usize::from(be16(&top, 4)?);
        let records = read_at(u64::from(dir) + 12, 16 * count)?;
        let mut kept = Vec::new();
        for i in 0..count {
            let record = &records[16 * i..16 * i + 16];
            let tag: [u8; 4] = record[..4].try_into().ok()?;
            let (offset, length) = (be32(record, 8)?, be32(record, 12)?);
            if INDEX_TABLES.contains(&&tag) {
                kept.push((tag, offset, length));
            } else if PRESENCE_TABLES.contains(&&tag) {
                kept.push((tag, offset, 0));
            }
        }
        faces.push((top[..4].to_vec(), kept));
    }
    // Layout: the collection header, each face's directory, then each table once.
    let header = if collection { 12 + 4 * faces.len() } else { 0 };
    let mut dir_at = Vec::with_capacity(faces.len());
    let mut end = header;
    for (_, kept) in &faces {
        dir_at.push(end);
        end += 12 + 16 * kept.len();
    }
    let mut placed: BTreeMap<(u32, u32), usize> = BTreeMap::new();
    let mut tables: Vec<(usize, u32, u32)> = Vec::new();
    for (_, kept) in &faces {
        for &(_, offset, length) in kept {
            if let std::collections::btree_map::Entry::Vacant(slot) = placed.entry((offset, length))
            {
                slot.insert(end);
                tables.push((end, offset, length));
                end += (length as usize).div_ceil(4) * 4;
            }
        }
    }
    let mut out = vec![0u8; end];
    if collection {
        out[..4].copy_from_slice(b"ttcf");
        out[4..8].copy_from_slice(&head[4..8]);
        out[8..12].copy_from_slice(&u32::try_from(faces.len()).ok()?.to_be_bytes());
        for (i, &at) in dir_at.iter().enumerate() {
            out[12 + 4 * i..16 + 4 * i].copy_from_slice(&u32::try_from(at).ok()?.to_be_bytes());
        }
    }
    for ((version, kept), &at) in faces.iter().zip(&dir_at) {
        out[at..at + 4].copy_from_slice(version);
        out[at + 4..at + 6].copy_from_slice(&u16::try_from(kept.len()).ok()?.to_be_bytes());
        for (i, &(tag, offset, length)) in kept.iter().enumerate() {
            let record = at + 12 + 16 * i;
            let new = placed.get(&(offset, length)).copied()?;
            out[record..record + 4].copy_from_slice(&tag);
            out[record + 8..record + 12].copy_from_slice(&u32::try_from(new).ok()?.to_be_bytes());
            out[record + 12..record + 16].copy_from_slice(&length.to_be_bytes());
        }
    }
    // Tables are read straight into their place (no buffer per table to copy from).
    for (at, offset, length) in tables {
        file.seek(SeekFrom::Start(u64::from(offset))).ok()?;
        file.read_exact(out.get_mut(at..at + length as usize)?)
            .ok()?;
    }
    Some(out)
}

fn read_info(data: &[u8], source: &FontSource) -> Vec<FaceInfo> {
    let Ok(sfnt) = crate::decode_font(data, 64 << 20) else {
        return Vec::new();
    };
    let count = crate::sfnt::face_count(&sfnt).max(1);
    let mut out = Vec::new();
    for index in 0..count.min(256) {
        let Ok(face) = Face::parse(&sfnt, index) else {
            continue;
        };
        // Only the names the index keeps are decoded.
        let names = face.names_with_ids(&[
            crate::tables::basic::name_id::TYPOGRAPHIC_FAMILY,
            crate::tables::basic::name_id::FAMILY,
            crate::tables::basic::name_id::POSTSCRIPT_NAME,
            crate::tables::basic::name_id::FULL_NAME,
        ]);
        let mut families: Vec<String> = Vec::new();
        for id in [
            crate::tables::basic::name_id::TYPOGRAPHIC_FAMILY,
            crate::tables::basic::name_id::FAMILY,
        ] {
            for r in names.iter().filter(|r| r.name_id == id) {
                if !r.value.is_empty() && !families.iter().any(|f| f.eq_ignore_ascii_case(&r.value))
                {
                    families.push(r.value.clone());
                }
            }
        }
        if families.is_empty() {
            continue;
        }
        let axis = |tag: &[u8; 4]| {
            face.axes()
                .iter()
                .find(|a| a.tag == Tag::new(tag))
                .map(|a| (a.min, a.max))
        };
        let w = f32::from(face.weight());
        let style = if face.is_italic() {
            Style::Italic
        } else if face.is_oblique() || face.post().is_some_and(|p| p.italic_angle != 0.0) {
            Style::Oblique
        } else {
            Style::Normal
        };
        out.push(FaceInfo {
            source: source.clone(),
            index,
            families,
            // From the records decoded above (each `Face::name` call decodes the table again).
            postscript_name: crate::tables::basic::best_name(
                &names,
                crate::tables::basic::name_id::POSTSCRIPT_NAME,
            ),
            full_name: crate::tables::basic::best_name(
                &names,
                crate::tables::basic::name_id::FULL_NAME,
            ),
            weight: axis(b"wght").unwrap_or((w, w)),
            stretch: axis(b"wdth").unwrap_or_else(|| (face.stretch(), face.stretch())),
            style,
            monospace: face.is_monospace(),
            color: face.has_color_glyphs(),
        });
    }
    out
}

/// The distance-ordered preference key of `value` against a desired `target`, per the
/// CSS rules for each property (smaller is better).
fn range_distance(range: (f32, f32), target: f32) -> f32 {
    if target < range.0 {
        range.0 - target
    } else if target > range.1 {
        target - range.1
    } else {
        0.0
    }
}

const fn nearest(range: (f32, f32), target: f32) -> f32 {
    target.clamp(range.0, range.1)
}

/// CSS `font-stretch` preference key.
fn stretch_key(range: (f32, f32), desired: f32) -> (u8, f32) {
    let v = nearest(range, desired);
    if range_distance(range, desired) == 0.0 {
        return (0, 0.0);
    }
    if desired <= 100.0 {
        if v < desired {
            (1, desired - v)
        } else {
            (2, v - desired)
        }
    } else if v > desired {
        (1, v - desired)
    } else {
        (2, desired - v)
    }
}

/// CSS `font-weight` preference key.
fn weight_key(range: (f32, f32), desired: f32) -> (u8, f32) {
    if range_distance(range, desired) == 0.0 {
        return (0, 0.0);
    }
    let v = nearest(range, desired);
    if (400.0..=500.0).contains(&desired) {
        if v > desired && v <= 500.0 {
            (1, v - desired)
        } else if v < desired {
            (2, desired - v)
        } else {
            (3, v - desired)
        }
    } else if desired < 400.0 {
        if v < desired {
            (1, desired - v)
        } else {
            (2, v - desired)
        }
    } else if v > desired {
        (1, v - desired)
    } else {
        (2, desired - v)
    }
}

/// CSS `font-style` preference key.
const fn style_key(face: Style, desired: Style) -> u8 {
    match (desired, face) {
        (Style::Italic, Style::Italic)
        | (Style::Oblique, Style::Oblique)
        | (Style::Normal, Style::Normal) => 0,
        (Style::Italic | Style::Normal, Style::Oblique) | (Style::Oblique, Style::Italic) => 1,
        _ => 2,
    }
}

fn better(a: (u8, f32), b: (u8, f32)) -> std::cmp::Ordering {
    a.0.cmp(&b.0).then(a.1.total_cmp(&b.1))
}

/// Pick the best face among `candidates` with the CSS Fonts 4 narrowing order.
fn select(infos: &[&FaceInfo], ids: &[usize], query: &FontQuery) -> Option<usize> {
    if ids.is_empty() {
        return None;
    }
    let mut set: Vec<usize> = (0..ids.len()).collect();
    let best_stretch = set
        .iter()
        .map(|&i| stretch_key(infos[i].stretch, query.stretch))
        .min_by(|a, b| better(*a, *b))?;
    set.retain(|&i| better(stretch_key(infos[i].stretch, query.stretch), best_stretch).is_eq());
    let best_style = set
        .iter()
        .map(|&i| style_key(infos[i].style, query.style))
        .min()?;
    set.retain(|&i| style_key(infos[i].style, query.style) == best_style);
    let best_weight = set
        .iter()
        .map(|&i| weight_key(infos[i].weight, query.weight))
        .min_by(|a, b| better(*a, *b))?;
    set.retain(|&i| better(weight_key(infos[i].weight, query.weight), best_weight).is_eq());
    set.first().map(|&i| ids[i])
}

impl FontDatabase {
    /// An empty database with default generic family mappings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            entries: Vec::new(),
            indexed: true,
            generics: default_generics(),
        }
    }

    /// Queue every font file under the platform font directories.
    pub fn load_system_fonts(&mut self) {
        for dir in platform_font_dirs() {
            self.load_fonts_dir(&dir);
        }
    }

    /// Queue every font file under `dir` (recursively, in sorted order).
    pub fn load_fonts_dir(&mut self, dir: impl AsRef<Path>) {
        let dir = dir.as_ref();
        let mut files = Vec::new();
        collect_files(dir, 0, &mut files);
        for f in files {
            self.load_font_file(f);
        }
    }

    /// Queue one font file.
    pub fn load_font_file(&mut self, path: impl AsRef<Path>) {
        let path = path.as_ref();
        let source = FontSource::File(path.to_path_buf());
        if !self.pending.contains(&source) && !self.entries.iter().any(|e| e.info.source == source)
        {
            self.pending.push(source);
            self.indexed = false;
        }
    }

    /// Add font data held in memory (SFNT, collection, WOFF or WOFF2).
    pub fn load_font_data(&mut self, data: impl Into<Arc<[u8]>>) {
        self.pending.push(FontSource::Memory(data.into()));
        self.indexed = false;
    }

    /// Replace the families a generic family (`"serif"`, `"monospace"`, ...) resolves to.
    pub fn set_generic_families(&mut self, generic: &Family, families: Vec<String>) {
        if let Some(key) = generic.generic_key() {
            self.generics.insert(key, families);
        }
    }

    fn ensure_indexed(&mut self) {
        if self.indexed {
            return;
        }
        for source in std::mem::take(&mut self.pending) {
            let infos = match &source {
                FontSource::File(path) => match std::fs::metadata(path) {
                    Ok(m) if m.len() <= MAX_FILE => index_tables(path)
                        .or_else(|| std::fs::read(path).ok())
                        .map(|d| read_info(&d, &source))
                        .unwrap_or_default(),
                    _ => Vec::new(),
                },
                FontSource::Memory(data) => read_info(data, &source),
            };
            self.entries.extend(infos.into_iter().map(|info| Entry {
                info,
                coverage: OnceLock::new(),
            }));
        }
        self.indexed = true;
    }

    /// All faces (indexing pending sources first).
    pub fn faces(&mut self) -> impl Iterator<Item = (FaceId, &FaceInfo)> {
        self.ensure_indexed();
        self.entries
            .iter()
            .enumerate()
            .map(|(i, e)| (FaceId(i), &e.info))
    }

    /// Metadata of `id`.
    #[must_use]
    pub fn face(&self, id: FaceId) -> Option<&FaceInfo> {
        self.entries.get(id.0).map(|e| &e.info)
    }

    /// The best face for `query` per CSS Fonts 4 §5.2, trying each family in order
    /// (generic families expand to their configured names).
    pub fn query(&mut self, query: &FontQuery) -> Option<FaceId> {
        self.ensure_indexed();
        for family in &query.families {
            let names: Vec<String> = match family {
                Family::Name(n) => vec![n.clone()],
                generic => {
                    let key = generic.generic_key()?;
                    let mut names = self.generics.get(key).cloned().unwrap_or_default();
                    if *generic == Family::Monospace
                        && names.iter().all(|n| self.family_faces(n).is_empty())
                    {
                        // Any monospaced face beats none.
                        let ids: Vec<usize> = self
                            .entries
                            .iter()
                            .enumerate()
                            .filter(|(_, e)| e.info.monospace)
                            .map(|(i, _)| i)
                            .collect();
                        if let Some(id) = self.select_among(&ids, query) {
                            return Some(FaceId(id));
                        }
                    }
                    names.dedup();
                    names
                }
            };
            for name in names {
                let ids = self.family_faces(&name);
                if let Some(id) = self.select_among(&ids, query) {
                    return Some(FaceId(id));
                }
            }
        }
        None
    }

    fn family_faces(&self, name: &str) -> Vec<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.info.families.iter().any(|f| f.eq_ignore_ascii_case(name)))
            .map(|(i, _)| i)
            .collect()
    }

    fn select_among(&self, ids: &[usize], query: &FontQuery) -> Option<usize> {
        let infos: Vec<&FaceInfo> = ids.iter().map(|&i| &self.entries[i].info).collect();
        let local: Vec<usize> = (0..ids.len()).collect();
        select(&infos, &local, query).map(|i| ids[i])
    }

    /// The Unicode coverage of `id` as sorted, merged inclusive ranges (computed lazily).
    #[must_use]
    pub fn coverage(&self, id: FaceId) -> &[(u32, u32)] {
        let Some(entry) = self.entries.get(id.0) else {
            return &[];
        };
        entry.coverage.get_or_init(|| {
            let mut ranges = Vec::new();
            let _ = self.with_face_data(id, |data, index| {
                if let Ok(face) = Face::parse(data, index) {
                    face.cmap().for_each_range(|a, b| ranges.push((a, b)));
                }
            });
            ranges.sort_unstable();
            let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
            for (a, b) in ranges {
                match merged.last_mut() {
                    Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
                    _ => merged.push((a, b)),
                }
            }
            merged
        })
    }

    /// Whether `id` maps `ch`.
    #[must_use]
    pub fn covers(&self, id: FaceId, ch: char) -> bool {
        let cp = u32::from(ch);
        let ranges = self.coverage(id);
        ranges
            .binary_search_by(|&(a, b)| {
                if cp < a {
                    std::cmp::Ordering::Greater
                } else if cp > b {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .is_ok()
    }

    /// A face covering `ch` for `query`: the query's own match when it covers `ch`, else
    /// the best-matching covering face (colour faces first for emoji presentation), in a
    /// deterministic order.
    pub fn fallback(&mut self, ch: char, query: &FontQuery) -> Option<FaceId> {
        if let Some(id) = self.query(query)
            && self.covers(id, ch)
        {
            return Some(id);
        }
        let covering: Vec<usize> = (0..self.entries.len())
            .filter(|&i| self.covers(FaceId(i), ch))
            .collect();
        if covering.is_empty() {
            return None;
        }
        let cp = u32::from(ch);
        let emoji = (0x1F000..=0x1FAFF).contains(&cp) || (0x2600..=0x27BF).contains(&cp);
        if emoji {
            let color: Vec<usize> = covering
                .iter()
                .copied()
                .filter(|&i| self.entries[i].info.color)
                .collect();
            if let Some(id) = self.select_among(&color, query) {
                return Some(FaceId(id));
            }
        }
        // Prefer families from the generic lists of the query, then any face.
        for family in &query.families {
            if let Some(key) = family.generic_key()
                && let Some(names) = self.generics.get(key)
            {
                for name in names {
                    let ids: Vec<usize> = covering
                        .iter()
                        .copied()
                        .filter(|&i| {
                            self.entries[i]
                                .info
                                .families
                                .iter()
                                .any(|f| f.eq_ignore_ascii_case(name))
                        })
                        .collect();
                    if let Some(id) = self.select_among(&ids, query) {
                        return Some(FaceId(id));
                    }
                }
            }
        }
        self.select_among(&covering, query).map(FaceId)
    }

    /// Run `f` with the SFNT data and collection index of `id` (files are read, WOFF and
    /// WOFF2 are decoded).
    pub fn with_face_data<T>(&self, id: FaceId, f: impl FnOnce(&[u8], u32) -> T) -> Option<T> {
        let info = &self.entries.get(id.0)?.info;
        match &info.source {
            FontSource::File(path) => {
                let data = std::fs::read(path).ok()?;
                let sfnt = crate::decode_font(&data, 64 << 20).ok()?;
                Some(f(&sfnt, info.index))
            }
            FontSource::Memory(data) => {
                let sfnt = crate::decode_font(data, 64 << 20).ok()?;
                Some(f(&sfnt, info.index))
            }
        }
    }

    /// The SFNT bytes and collection index of `id`.
    #[must_use]
    pub fn face_data(&self, id: FaceId) -> Option<(Arc<[u8]>, u32)> {
        self.with_face_data(id, |d, i| (Arc::from(d), i))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexing_reads_the_tables_it_needs_and_finds_what_the_whole_file_gives() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fonts");
        let mut files = Vec::new();
        collect_files(&dir, 0, &mut files);
        assert!(files.len() > 5);
        // More files to check (system fonts: large CJK, emoji, collections).
        if let Ok(extra) = std::env::var("BMUX_FONTS_INDEX_FILES") {
            files.extend(extra.split(':').map(PathBuf::from));
        }
        for path in files {
            let source = FontSource::File(path.clone());
            let Ok(whole) = std::fs::read(&path) else {
                continue;
            };
            let expected = read_info(&whole, &source);
            match index_tables(&path) {
                Some(compact) => {
                    assert!(compact.len() < whole.len().max(4096), "{path:?}");
                    assert_eq!(read_info(&compact, &source), expected, "{path:?}");
                }
                // Not a plain SFNT (WOFF, WOFF2): indexed from the whole file.
                None => assert!(!matches!(
                    &whole[..4],
                    [0, 1, 0, 0] | b"OTTO" | b"true" | b"ttcf"
                )),
            }
        }
    }

    fn info(family: &str, weight: (f32, f32), stretch: f32, style: Style) -> FaceInfo {
        FaceInfo {
            source: FontSource::File(PathBuf::from(family)),
            index: 0,
            families: vec![family.to_owned()],
            postscript_name: None,
            full_name: None,
            weight,
            stretch: (stretch, stretch),
            style,
            monospace: false,
            color: false,
        }
    }

    fn pick(faces: &[FaceInfo], weight: f32, stretch: f32, style: Style) -> usize {
        let refs: Vec<&FaceInfo> = faces.iter().collect();
        let ids: Vec<usize> = (0..faces.len()).collect();
        select(
            &refs,
            &ids,
            &FontQuery {
                families: vec![],
                weight,
                stretch,
                style,
            },
        )
        .unwrap()
    }

    #[test]
    fn weight_matching_follows_css_fonts_4() {
        let faces: Vec<FaceInfo> = [100.0, 300.0, 400.0, 500.0, 600.0, 900.0]
            .iter()
            .map(|&w| info("F", (w, w), 100.0, Style::Normal))
            .collect();
        let w = |d: f32| faces[pick(&faces, d, 100.0, Style::Normal)].weight.0;
        assert!((w(400.0) - 400.0).abs() < 1e-3);
        assert!((w(450.0) - 500.0).abs() < 1e-3); // up to 500 first
        assert!((w(350.0) - 300.0).abs() < 1e-3); // below 400: lighter first
        assert!((w(700.0) - 900.0).abs() < 1e-3); // above 500: heavier first
        assert!((w(950.0) - 900.0).abs() < 1e-3);
        let only: Vec<FaceInfo> = [300.0, 600.0]
            .iter()
            .map(|&w| info("F", (w, w), 100.0, Style::Normal))
            .collect();
        assert!((only[pick(&only, 450.0, 100.0, Style::Normal)].weight.0 - 300.0).abs() < 1e-3);
    }

    #[test]
    fn variable_ranges_match_exactly_and_stretch_precedes_style() {
        let faces = vec![
            info("F", (100.0, 900.0), 100.0, Style::Normal),
            info("F", (400.0, 400.0), 75.0, Style::Italic),
        ];
        assert_eq!(pick(&faces, 650.0, 100.0, Style::Normal), 0);
        // Condensed request: narrower beats style.
        assert_eq!(pick(&faces, 400.0, 80.0, Style::Normal), 1);
        // Italic request at normal width prefers... width first, so the normal face.
        assert_eq!(pick(&faces, 400.0, 100.0, Style::Italic), 0);
        let styles = vec![
            info("F", (400.0, 400.0), 100.0, Style::Oblique),
            info("F", (400.0, 400.0), 100.0, Style::Normal),
        ];
        assert_eq!(pick(&styles, 400.0, 100.0, Style::Italic), 0);
        assert_eq!(pick(&styles, 400.0, 100.0, Style::Normal), 1);
    }

    #[test]
    fn memory_fonts_index_query_and_fall_back() {
        let mut db = FontDatabase::new();
        db.load_font_data(crate::DIAGRAM_FONT.to_vec());
        let q = FontQuery {
            families: vec![Family::parse("bmux diagram")],
            ..FontQuery::default()
        };
        let id = db.query(&q).unwrap();
        assert_eq!(db.face(id).unwrap().families[0], crate::DIAGRAM_FONT_FAMILY);
        assert!(db.covers(id, 'A'));
        assert!(!db.covers(id, '\u{10FFFD}'));
        let unknown = FontQuery {
            families: vec![Family::parse("Nope")],
            ..FontQuery::default()
        };
        assert_eq!(db.query(&unknown), None);
        assert_eq!(db.fallback('A', &unknown), Some(id));
        assert_eq!(db.fallback('\u{10FFFD}', &unknown), None);
        let (data, index) = db.face_data(id).unwrap();
        assert_eq!(index, 0);
        assert!(Face::parse(&data, 0).is_ok());
    }
}
