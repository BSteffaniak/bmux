//! The machine's installed fonts, listed once and read only as their glyphs are needed.
//!
//! The list (names, styles, files) is made when something first asks for an installed font: a
//! configured family that is not bundled, or text no loaded face covers. Every rasterizer of
//! the process shares it. A face's file is mapped, not read, so looking for a character touches
//! its character map only, and what is mapped is the system's to drop.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use bmux_fonts::system::{FaceId, FontDatabase, FontSource, Style};
use swash::FontRef;

use crate::text::TextStyle;

/// The bytes of a font file.
#[derive(Clone)]
pub(crate) enum FaceData {
    /// Compiled into the program.
    Bundled(&'static [u8]),
    Mapped(Arc<memmap2::Mmap>),
    /// Decoded from a compressed file, or held in memory by whoever listed it.
    Held(Arc<[u8]>),
}

impl std::ops::Deref for FaceData {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Bundled(bytes) => bytes,
            Self::Mapped(bytes) => bytes,
            Self::Held(bytes) => bytes,
        }
    }
}

/// One installed face.
pub(crate) struct SystemFace {
    id: FaceId,
    pub families: Vec<String>,
    pub style: TextStyle,
    pub index: u32,
    source: Option<PathBuf>,
    /// Its bytes once opened; `None` when they cannot be, or hold no usable font.
    data: OnceLock<Option<FaceData>>,
}

/// Installed faces, those that make the best fallback first: emoji, then monospace, then by
/// name (never by the order the file system lists them in).
pub(crate) struct SystemFonts {
    database: FontDatabase,
    pub faces: Vec<SystemFace>,
    listed: Instant,
}

impl SystemFonts {
    pub(crate) fn new(mut database: FontDatabase) -> Self {
        let mut faces: Vec<_> = database
            .faces()
            // It has a box for every character there is, to say which font is missing.
            .filter(|(_, face)| !is_named(&face.families, ".LastResort"))
            .map(|(id, face)| {
                let emoji = face
                    .families
                    .iter()
                    .any(|name| name.to_lowercase().contains("emoji"));
                let source = match &face.source {
                    FontSource::File(path) => Some(path.clone()),
                    FontSource::Memory(_) => None,
                };
                (
                    (
                        !emoji,
                        !face.monospace,
                        face.families.clone(),
                        face.postscript_name.clone().unwrap_or_default(),
                    ),
                    SystemFace {
                        id,
                        families: face.families.clone(),
                        style: TextStyle {
                            bold: face.weight.0 >= 600.0,
                            italic: face.style != Style::Normal,
                        },
                        index: face.index,
                        source,
                        data: OnceLock::new(),
                    },
                )
            })
            .collect();
        faces.sort_by(|(a, left), (b, right)| {
            (a, &left.source, left.index).cmp(&(b, &right.source, right.index))
        });
        Self {
            database,
            faces: faces.into_iter().map(|(_, face)| face).collect(),
            listed: Instant::now(),
        }
    }

    /// The process's list, made now if it was not, and made again when it lacks a family of
    /// `wanted` (it may have been installed since).
    pub(crate) fn shared(wanted: &[&str]) -> Arc<Self> {
        static SHARED: Mutex<Option<Arc<SystemFonts>>> = Mutex::new(None);
        /// A list this recent is not made again: a family it lacks is not installed.
        const RECENT: Duration = Duration::from_secs(2);
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(fonts) = shared.as_ref()
            && (fonts.listed.elapsed() < RECENT || wanted.iter().all(|name| fonts.has(name)))
        {
            return Arc::clone(fonts);
        }
        let mut database = FontDatabase::new();
        database.load_system_fonts();
        let fonts = Arc::new(Self::new(database));
        *shared = Some(Arc::clone(&fonts));
        fonts
    }

    fn has(&self, name: &str) -> bool {
        self.faces.iter().any(|face| is_named(&face.families, name))
    }

    /// The bytes of `face`, opened the first time.
    pub(crate) fn data<'a>(&self, face: &'a SystemFace) -> Option<&'a FaceData> {
        face.data
            .get_or_init(|| {
                let usable = |data: &FaceData| {
                    FontRef::from_index(data, face.index as usize)
                        .is_some_and(super::supports_renderer)
                };
                face.source
                    .as_ref()
                    .and_then(|path| map(path))
                    .filter(usable)
                    .or_else(|| {
                        // Not a plain font file: compressed, or never a file.
                        self.database
                            .face_data(face.id)
                            .map(|(bytes, _)| FaceData::Held(bytes))
                            .filter(usable)
                    })
            })
            .as_ref()
    }
}

/// Whether one of `families` is `name`, in any case.
pub(crate) fn is_named(families: &[String], name: &str) -> bool {
    families
        .iter()
        .any(|family| family.eq_ignore_ascii_case(name))
}

fn map(path: &std::path::Path) -> Option<FaceData> {
    let file = std::fs::File::open(path).ok()?;
    // SAFETY: the mapping is read only and private. Font files are replaced by renaming a new
    // one over them, which leaves a mapped one as it is; one cut short in place while bterm
    // shows its glyphs could fault, as it would in any program that maps fonts.
    #[allow(unsafe_code)]
    let mapped = unsafe { memmap2::MmapOptions::new().map_copy_read_only(&file) }.ok()?;
    Some(FaceData::Mapped(Arc::new(mapped)))
}
