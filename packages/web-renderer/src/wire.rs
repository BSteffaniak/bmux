//! Compact presentation protocol, shared by native and WASM consumers.
//!
//! `BMWP\x05` freezes field order and enum indices below. Changing these types,
//! or the positional TUI metadata projection, requires a new binary version.
//! Rows retain every cell, including explicit wide continuations. This is an
//! output projection, not a compositor or an authoritative state installer.
//!
//! `BMWP\x06` ([`PICTURE_WIRE_VERSION`]) is the `\x05` frame followed by its native
//! picture draws (F7): each draw's picture (cells and coverage runs, identified by the
//! SHA-256 of their encoding), projection, visible cells and hidden runs, and per image
//! placement how many draws lie below it. A delta sends only the pictures its base's draws
//! do not hold, and omits draws and layers that did not change, so an unchanged picture is
//! never resent. Only a viewer that negotiated native pictures receives `\x06`; everyone
//! else keeps receiving `\x05`, whose cells already hold every draw's fallback.
//!
//! `BMWP\x07` ([`EDGE_WIRE_VERSION`]) is the `\x06` message followed by each draw's edge
//! cells (F7 edges): the shown cells along its edges where the cell under the picture is
//! drawn under it, and those cells, so a remote viewer shows what lies under the picture
//! beside it as a local surface does. It is sent only to viewers that negotiated it; `\x06`
//! viewers keep receiving `\x06`, unchanged.
use std::collections::BTreeMap;
use std::sync::Arc;

use bmux_codec::{DecodeLimits, from_positional_bytes_bounded, to_positional_vec};
use bmux_tui::{
    buffer::{Buffer, CellRef},
    geometry::{Point, Rect},
    image::{ImageContribution, ImageKey, ImageLifecycle, ImagePayload, ImagePlacement},
    image_scene::ImageScene,
    style::Style,
};
use serde::{Deserialize, Serialize};

use crate::native::{
    BrowserNativeDraw, BrowserPicture, DrawPath, MAX_NATIVE_DRAWS, MAX_PICTURE_CELLS, NativeLayer,
    PictureCellRun,
};
use crate::{BrowserFrame, DecodeError, Limits};

pub const BINARY_WIRE_VERSION: u8 = 5;
/// The binary version carrying native picture draws beside the cells.
pub const PICTURE_WIRE_VERSION: u8 = 6;
/// The binary version carrying native picture draws and their edge cells.
pub const EDGE_WIRE_VERSION: u8 = 7;
const MAGIC: &[u8; 5] = b"BMWP\x05";
const PICTURE_MAGIC: &[u8; 5] = b"BMWP\x06";
const EDGE_MAGIC: &[u8; 5] = b"BMWP\x07";
const MAX_BYTES: usize = 16 * 1024 * 1024;

// Frozen version-6 schema: the version-5 frame message, then the native section.
#[derive(Serialize, Deserialize)]
struct PictureMessage {
    frame: Message,
    /// Picture encodings the base's draws do not hold.
    pictures: Vec<Blob>,
    /// The draws in paint order; `None` in a delta: the base's draws, unchanged.
    draws: Option<Vec<WireDraw>>,
    /// Per image placement, the draws below it; `None` in a delta: unchanged.
    layers: Option<Vec<u16>>,
}

// Frozen version-7 schema: the version-6 message, then per draw its edge cells.
#[derive(Serialize, Deserialize)]
struct EdgeMessage {
    pictures: PictureMessage,
    /// Per draw of `pictures.draws`, in order; `None` exactly when those are.
    edges: Option<Vec<WireEdges>>,
}

/// A draw's edge cells: the shown row runs where the cell under the picture is drawn under
/// it, and those cells as rows over the draw's visible cells (retained, blank, elsewhere).
#[derive(Serialize, Deserialize)]
struct WireEdges {
    /// Row runs: `(y, x, width)`.
    runs: Vec<(u16, u16, u16)>,
    styles: Vec<Style>,
    glyphs: Vec<Symbol>,
    rows: Vec<Row>,
}

#[derive(Serialize, Deserialize)]
struct WireDraw {
    /// SHA-256 of the picture's encoding.
    picture: Blob,
    matrix: [f64; 9],
    path: DrawPath,
    visible: Rect,
    /// Hidden row runs: `(y, x, width)`.
    hidden: Vec<(u16, u16, u16)>,
}

// Frozen picture encoding; its SHA-256 is the picture's identity.
#[derive(Serialize, Deserialize)]
struct PictureContent {
    bounds: Rect,
    styles: Vec<Style>,
    glyphs: Vec<Symbol>,
    rows: Vec<Row>,
    runs: Vec<PictureCellRun>,
}

struct NativeSection {
    pictures: Vec<Blob>,
    draws: Option<Vec<WireDraw>>,
    layers: Option<Vec<u16>>,
    /// Version 7 only: per draw, its edge cells.
    edges: Option<Vec<WireEdges>>,
}

/// Immutable content-addressed image payload; placement keys are independent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageResource {
    pub id: String,
    pub payload: ImagePayload,
}

// Frozen envelope schema. Metadata is a positional BrowserFrame with an
// empty grid/image scene and zeroed identity, preserving ALL other fields.
#[derive(Serialize, Deserialize)]
struct Message {
    generation: String,
    revision: u64,
    base: Option<(String, u64)>,
    area: Rect,
    styles: Vec<Style>,
    glyphs: Vec<Symbol>,
    rows: Vec<Row>,
    metadata: Option<Blob>,
    images: Option<Vec<Placement>>,
    resources: Vec<WireResource>,
}

/// Description used to fetch opaque resource bytes without a JavaScript parser.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceRequirement {
    pub id: String,
    pub mime_type: String,
    pub width: u32,
    pub height: u32,
    pub format: Option<bmux_tui::image::ImagePixelFormat>,
}

#[derive(Serialize, Deserialize)]
struct Blob(#[serde(with = "bmux_codec::serde_bytes_vec")] Vec<u8>);
#[derive(Serialize, Deserialize)]
struct WireResource {
    description: ResourceRequirement,
    bytes: Blob,
}

#[derive(Serialize)]
struct Symbol(String);
impl<'de> Deserialize<'de> for Symbol {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SymbolVisitor;
        impl serde::de::Visitor<'_> for SymbolVisitor {
            type Value = Symbol;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a symbol of at most 128 UTF-8 bytes")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Symbol, E> {
                if value.len() > Limits::default().symbol_bytes {
                    return Err(E::custom("symbol byte limit"));
                }
                Ok(Symbol(value.to_owned()))
            }
        }
        deserializer.deserialize_str(SymbolVisitor)
    }
}
#[derive(Serialize, Deserialize)]
struct Row {
    index: u16,
    spans: Vec<Span>,
}
#[derive(Serialize, Deserialize)]
enum Span {
    Fill {
        style: u32,
        glyph: u32,
        width: u8,
        continuation: bool,
        count: u16,
    },
    Ascii {
        style: u32,
        #[serde(with = "bmux_codec::serde_bytes_vec")]
        bytes: Vec<u8>,
    },
    Glyphs {
        style: u32,
        cells: Vec<(u32, u8, bool)>,
    },
    /// Copy physical cells from the validated delta base; never legal in snapshots.
    Retain { count: u16 },
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Placement {
    key: ImageKey,
    resource: ResourceRequirement,
    destination: Rect,
    #[serde(default)]
    fit: bmux_tui::image::ImageFit,
    #[serde(default)]
    allocation: Option<bmux_tui::image::ImageBounds>,
    clip: Rect,
    lifecycle: ImageLifecycle,
}
fn codec_error(_: bmux_codec::Error) -> DecodeError {
    DecodeError::Invalid("binary encoding")
}
fn pack<T: Serialize>(value: &T) -> Result<Vec<u8>, DecodeError> {
    to_positional_vec(value).map_err(codec_error)
}
fn unpack<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, DecodeError> {
    from_positional_bytes_bounded(
        bytes,
        DecodeLimits {
            max_input_bytes: MAX_BYTES,
            max_blob_bytes: 8 * 1024 * 1024,
            max_container_entries: Limits::default().cells,
            max_total_entries: 2 * 1024 * 1024,
        },
    )
    .map_err(codec_error)
}
fn resource_id(payload: &ImagePayload) -> String {
    let bytes = match payload {
        ImagePayload::Png { bytes, .. } | ImagePayload::Pixels { bytes, .. } => bytes,
    };
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut id = String::with_capacity(64);
    for byte in switchy_digest::sha256(bytes) {
        id.push(char::from(HEX[usize::from(byte >> 4)]));
        id.push(char::from(HEX[usize::from(byte & 15)]));
    }
    id
}

/// Extract deduplicated immutable payloads for a resource transport/cache.
pub fn extract_resources(frame: &BrowserFrame) -> Result<Vec<ImageResource>, DecodeError> {
    frame.validate(Limits::default())?;
    let mut resources = BTreeMap::new();
    for placement in frame.image_scene().placements() {
        let id = resource_id(&placement.payload);
        resources
            .entry(id.clone())
            .or_insert_with(|| ImageResource {
                id,
                payload: placement.payload.clone(),
            });
    }
    Ok(resources.into_values().collect())
}
fn requirement(payload: &ImagePayload) -> ResourceRequirement {
    let (width, height, format) = match payload {
        ImagePayload::Png { width, height, .. } => (*width, *height, None),
        ImagePayload::Pixels {
            width,
            height,
            format,
            ..
        } => (*width, *height, Some(*format)),
    };
    ResourceRequirement {
        id: resource_id(payload),
        width,
        height,
        format,
        mime_type: if format.is_none() {
            "image/png"
        } else {
            "application/octet-stream"
        }
        .to_owned(),
    }
}
impl ResourceRequirement {
    fn validate(&self) -> Result<(), DecodeError> {
        if self.id.len() != 64
            || !self
                .id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(DecodeError::Invalid("resource ID"));
        }
        if self.mime_type
            != if self.format.is_none() {
                "image/png"
            } else {
                "application/octet-stream"
            }
        {
            return Err(DecodeError::Invalid("resource MIME"));
        }
        if self.width == 0
            || self.height == 0
            || u64::from(self.width) * u64::from(self.height)
                > Limits::default().image_pixels as u64
        {
            return Err(DecodeError::Limit("resource pixels"));
        }
        Ok(())
    }
    /// Combine fetched bytes with the frozen positional resource description.
    pub fn with_bytes(&self, bytes: Vec<u8>) -> Result<ImageResource, DecodeError> {
        self.validate()?;
        if bytes.len() > Limits::default().image_bytes {
            return Err(DecodeError::Limit("resource bytes"));
        }
        let payload = match self.format {
            None => ImagePayload::Png {
                bytes: bytes.into(),
                width: self.width,
                height: self.height,
            },
            Some(format) => ImagePayload::Pixels {
                bytes: bytes.into(),
                width: self.width,
                height: self.height,
                format,
            },
        };
        if resource_id(&payload) != self.id {
            return Err(DecodeError::Invalid("resource digest"));
        }
        Ok(ImageResource {
            id: self.id.clone(),
            payload,
        })
    }
}
impl ImageResource {
    pub fn bytes(&self) -> &[u8] {
        match &self.payload {
            ImagePayload::Png { bytes, .. } | ImagePayload::Pixels { bytes, .. } => bytes,
        }
    }
    pub fn mime_type(&self) -> &'static str {
        match self.payload {
            ImagePayload::Png { .. } => "image/png",
            ImagePayload::Pixels { .. } => "application/octet-stream",
        }
    }
}
/// Inspect bounded resource descriptions in native/WASM code, never JavaScript.
/// A delta with unchanged placements inherits the base frame's resources.
pub fn resource_requirements(bytes: &[u8]) -> Result<Vec<ResourceRequirement>, DecodeError> {
    let (message, _) = read_message(bytes)?;
    let images = message.images.unwrap_or_default();
    if images.len() > Limits::default().images {
        return Err(DecodeError::Limit("images"));
    }
    let mut requirements = Vec::new();
    for image in images {
        image.resource.validate()?;
        if message
            .resources
            .iter()
            .any(|resource| resource.description.id == image.resource.id)
        {
            continue;
        }
        if !requirements.contains(&image.resource) {
            requirements.push(image.resource);
        }
    }
    Ok(requirements)
}
fn placements(frame: &BrowserFrame) -> Vec<Placement> {
    frame
        .image_scene()
        .placements()
        .map(|image| Placement {
            key: image.key.clone(),
            resource: requirement(&image.payload),
            destination: image.destination,
            fit: image.fit,
            allocation: image.allocation,
            clip: image.clip,
            lifecycle: image.lifecycle,
        })
        .collect()
}

pub fn encode_binary(frame: &BrowserFrame) -> Result<Vec<u8>, DecodeError> {
    encode(frame, None, true)
}
pub fn encode_delta(frame: &BrowserFrame, base: &BrowserFrame) -> Result<Vec<u8>, DecodeError> {
    encode(frame, Some(base), true)
}
/// Encode `frame` with its native picture draws (`BMWP\x06`), images inline.
/// Only for a viewer that negotiated native pictures; [`encode_binary`] stays cells only.
pub fn encode_picture_binary(frame: &BrowserFrame) -> Result<Vec<u8>, DecodeError> {
    encode_pictures(frame, None, true)
}
/// [`encode_picture_binary`] as a delta: pictures the base's draws hold are not resent.
pub fn encode_picture_delta(
    frame: &BrowserFrame,
    base: &BrowserFrame,
) -> Result<Vec<u8>, DecodeError> {
    encode_pictures(frame, Some(base), true)
}
/// [`encode_picture_binary`] with image resources sent separately.
pub fn encode_picture_binary_with_resources(frame: &BrowserFrame) -> Result<Vec<u8>, DecodeError> {
    encode_pictures(frame, None, false)
}
/// [`encode_picture_delta`] with image resources sent separately.
pub fn encode_picture_delta_with_resources(
    frame: &BrowserFrame,
    base: &BrowserFrame,
) -> Result<Vec<u8>, DecodeError> {
    encode_pictures(frame, Some(base), false)
}
/// Encode `frame` with its native picture draws and their edge cells (`BMWP\x07`), images
/// inline. Only for a viewer that negotiated edges; [`encode_picture_binary`] carries none.
pub fn encode_edge_binary(frame: &BrowserFrame) -> Result<Vec<u8>, DecodeError> {
    encode_edges(frame, None, true)
}
/// [`encode_edge_binary`] as a delta: pictures the base's draws hold are not resent.
pub fn encode_edge_delta(
    frame: &BrowserFrame,
    base: &BrowserFrame,
) -> Result<Vec<u8>, DecodeError> {
    encode_edges(frame, Some(base), true)
}
/// [`encode_edge_binary`] with image resources sent separately.
pub fn encode_edge_binary_with_resources(frame: &BrowserFrame) -> Result<Vec<u8>, DecodeError> {
    encode_edges(frame, None, false)
}
/// [`encode_edge_delta`] with image resources sent separately.
pub fn encode_edge_delta_with_resources(
    frame: &BrowserFrame,
    base: &BrowserFrame,
) -> Result<Vec<u8>, DecodeError> {
    encode_edges(frame, Some(base), false)
}
/// Encode placements/resource IDs only; send `extract_resources` separately.
pub fn encode_binary_with_resources(frame: &BrowserFrame) -> Result<Vec<u8>, DecodeError> {
    encode(frame, None, false)
}
pub fn encode_delta_with_resources(
    frame: &BrowserFrame,
    base: &BrowserFrame,
) -> Result<Vec<u8>, DecodeError> {
    encode(frame, Some(base), false)
}
fn encode(
    frame: &BrowserFrame,
    base: Option<&BrowserFrame>,
    inline: bool,
) -> Result<Vec<u8>, DecodeError> {
    let message = frame_message(frame, base, inline)?;
    let mut bytes = MAGIC.to_vec();
    bytes.extend(pack(&message)?);
    if bytes.len() > MAX_BYTES {
        return Err(DecodeError::Limit("binary bytes"));
    }
    Ok(bytes)
}

/// The frame section shared by both binary versions: identity, cells, metadata and images.
fn frame_message(
    frame: &BrowserFrame,
    base: Option<&BrowserFrame>,
    inline: bool,
) -> Result<Message, DecodeError> {
    frame.validate(Limits::default())?;
    if let Some(base) = base {
        base.validate(Limits::default())?;
        if base.generation() != frame.generation()
            || base.revision() >= frame.revision()
            || base.buffer().area() != frame.buffer().area()
        {
            return Err(DecodeError::Invalid("delta base"));
        }
    }
    let mut message = Message {
        generation: frame.generation().to_owned(),
        revision: frame.revision(),
        base: base.map(|base| (base.generation().to_owned(), base.revision())),
        area: frame.buffer().area(),
        styles: Vec::new(),
        glyphs: Vec::new(),
        rows: Vec::new(),
        metadata: None,
        images: None,
        resources: if inline {
            let inherited = base.map(extract_resources).transpose()?.unwrap_or_default();
            extract_resources(frame)?
                .into_iter()
                .filter(|resource| !inherited.iter().any(|old| old.id == resource.id))
                .map(|resource| WireResource {
                    description: requirement(&resource.payload),
                    bytes: Blob(resource.bytes().to_vec()),
                })
                .collect()
        } else {
            Vec::new()
        },
    };
    let metadata = pack(&frame.wire_metadata())?;
    if base
        .map(|base| pack(&base.wire_metadata()))
        .transpose()?
        .as_ref()
        != Some(&metadata)
    {
        message.metadata = Some(Blob(metadata));
    }
    let images = placements(frame);
    if base.map(placements).as_ref() != Some(&images) {
        message.images = Some(images);
    } else {
        message.resources.clear();
    }
    let mut tables = Tables::default();
    message.rows = encode_rows(frame.buffer(), base.map(BrowserFrame::buffer), &mut tables)?;
    message.styles = tables.styles;
    message.glyphs = tables.glyphs;
    Ok(message)
}
fn encode_pictures(
    frame: &BrowserFrame,
    base: Option<&BrowserFrame>,
    inline: bool,
) -> Result<Vec<u8>, DecodeError> {
    let mut bytes = PICTURE_MAGIC.to_vec();
    bytes.extend(pack(&picture_message(frame, base, inline)?)?);
    if bytes.len() > MAX_BYTES {
        return Err(DecodeError::Limit("binary bytes"));
    }
    Ok(bytes)
}

fn encode_edges(
    frame: &BrowserFrame,
    base: Option<&BrowserFrame>,
    inline: bool,
) -> Result<Vec<u8>, DecodeError> {
    let pictures = picture_message(frame, base, inline)?;
    let edges = match pictures.draws {
        None => None,
        Some(_) => Some(
            frame
                .native_pictures()
                .iter()
                .map(wire_edges)
                .collect::<Result<Vec<_>, _>>()?,
        ),
    };
    let mut bytes = EDGE_MAGIC.to_vec();
    bytes.extend(pack(&EdgeMessage { pictures, edges })?);
    if bytes.len() > MAX_BYTES {
        return Err(DecodeError::Limit("binary bytes"));
    }
    Ok(bytes)
}

/// A draw's edge cells as version 7 carries them.
fn wire_edges(draw: &BrowserNativeDraw) -> Result<WireEdges, DecodeError> {
    let mut tables = Tables::default();
    let rows = match draw.under() {
        Some(under) if !draw.underlays().is_empty() => {
            encode_rows(under, Some(&Buffer::empty(under.area())), &mut tables)?
        }
        _ => Vec::new(),
    };
    Ok(WireEdges {
        runs: draw
            .underlays()
            .iter()
            .map(|run| (run.y, run.x, run.width))
            .collect(),
        styles: tables.styles,
        glyphs: tables.glyphs,
        rows,
    })
}

/// The version-6 message of `frame` (over `base` for a delta).
fn picture_message(
    frame: &BrowserFrame,
    base: Option<&BrowserFrame>,
    inline: bool,
) -> Result<PictureMessage, DecodeError> {
    let message = frame_message(frame, base, inline)?;
    let draws = frame.native_pictures();
    let base_draws = base.map(BrowserFrame::native_pictures);
    let unchanged = base_draws == Some(draws);
    let mut pictures: Vec<Blob> = Vec::new();
    let mut sent: Vec<&str> = Vec::new();
    if !unchanged {
        for draw in draws {
            let picture = draw.picture();
            let held = base_draws
                .is_some_and(|base| base.iter().any(|old| old.picture().id() == picture.id()));
            if !held && !sent.contains(&picture.id()) {
                sent.push(picture.id());
                pictures.push(Blob(picture.bytes().to_vec()));
            }
        }
    }
    let layers = frame.image_layers();
    let message = PictureMessage {
        frame: message,
        pictures,
        draws: (!unchanged).then(|| {
            draws
                .iter()
                .map(|draw| WireDraw {
                    picture: Blob(switchy_digest::sha256(draw.picture().bytes()).to_vec()),
                    matrix: draw.matrix(),
                    path: draw.path(),
                    visible: draw.visible(),
                    hidden: draw
                        .hidden()
                        .iter()
                        .map(|run| (run.y, run.x, run.width))
                        .collect(),
                })
                .collect()
        }),
        layers: (base.map(BrowserFrame::image_layers) != Some(layers)).then(|| layers.to_vec()),
    };
    Ok(message)
}

/// The native layer a version-6 section describes over `base` (a delta's validated base).
fn decode_native(
    section: NativeSection,
    base: Option<&BrowserFrame>,
) -> Result<NativeLayer, DecodeError> {
    if section.pictures.len() > MAX_NATIVE_DRAWS {
        return Err(DecodeError::Limit("pictures"));
    }
    let mut available: BTreeMap<String, Arc<BrowserPicture>> = BTreeMap::new();
    if let Some(base) = base {
        for draw in base.native_pictures() {
            available.insert(draw.picture().id().to_owned(), Arc::clone(draw.picture()));
        }
    }
    let mut inline = Vec::new();
    for blob in &section.pictures {
        let picture = decode_picture(&blob.0)?;
        if available.contains_key(picture.id()) {
            return Err(DecodeError::Invalid("duplicate picture"));
        }
        inline.push(picture.id().to_owned());
        available.insert(picture.id().to_owned(), Arc::new(picture));
    }
    let draws = match section.draws {
        None => {
            if !inline.is_empty() {
                return Err(DecodeError::Invalid("unreferenced picture"));
            }
            if section.edges.is_some() {
                return Err(DecodeError::Invalid("edges without draws"));
            }
            base.ok_or(DecodeError::Invalid("missing native draws"))?
                .native_pictures()
                .to_vec()
        }
        Some(draws) => {
            if draws.len() > MAX_NATIVE_DRAWS {
                return Err(DecodeError::Limit("native draws"));
            }
            let mut decoded = Vec::with_capacity(draws.len());
            for draw in draws {
                if draw.picture.0.len() != 32 {
                    return Err(DecodeError::Invalid("picture digest"));
                }
                let id: String = draw
                    .picture
                    .0
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                let picture = available
                    .get(&id)
                    .ok_or(DecodeError::Invalid("missing picture"))?;
                inline.retain(|sent| sent != &id);
                let hidden = draw
                    .hidden
                    .into_iter()
                    .map(|(y, x, width)| Rect::new(x, y, width, 1))
                    .collect();
                decoded.push(BrowserNativeDraw::new(
                    Arc::clone(picture),
                    draw.matrix,
                    draw.path,
                    draw.visible,
                    hidden,
                )?);
            }
            if !inline.is_empty() {
                return Err(DecodeError::Invalid("unreferenced picture"));
            }
            if let Some(edges) = section.edges {
                if edges.len() != decoded.len() {
                    return Err(DecodeError::Invalid("edges per draw"));
                }
                for (draw, edges) in decoded.iter_mut().zip(edges) {
                    decode_edges(draw, edges)?;
                }
            }
            decoded
        }
    };
    let image_layers = match section.layers {
        Some(layers) => layers,
        None => base
            .ok_or(DecodeError::Invalid("missing image layers"))?
            .image_layers()
            .to_vec(),
    };
    Ok(NativeLayer {
        draws,
        image_layers,
    })
}

/// Give `draw` the edge cells version 7 carries for it.
fn decode_edges(draw: &mut BrowserNativeDraw, edges: WireEdges) -> Result<(), DecodeError> {
    if edges.runs.is_empty() {
        if !edges.rows.is_empty() {
            return Err(DecodeError::Invalid("edge cells without runs"));
        }
        return Ok(());
    }
    let visible = draw.visible();
    let count = usize::from(visible.width) * usize::from(visible.height);
    if edges.runs.len() > count
        || edges.styles.len() > count
        || edges.glyphs.len() > count
        || edges.rows.len() > usize::from(visible.height)
    {
        return Err(DecodeError::Limit("edge cells"));
    }
    if edges
        .glyphs
        .iter()
        .any(|symbol| symbol.0.len() > Limits::default().symbol_bytes)
    {
        return Err(DecodeError::Limit("symbol"));
    }
    let mut under = Buffer::empty(visible);
    decode_rows(
        edges.rows,
        visible,
        &edges.styles,
        &edges.glyphs,
        &mut under,
        true,
    )?;
    crate::contract::validate_cells(&under, Limits::default())?;
    let runs = edges
        .runs
        .into_iter()
        .map(|(y, x, width)| Rect::new(x, y, width, 1))
        .collect();
    draw.set_underlays(runs, under)
}

/// A picture's frozen encoding: its cells as rows over its bounds, and its coverage runs.
pub(crate) fn encode_picture(
    buffer: &Buffer,
    runs: &[PictureCellRun],
) -> Result<Vec<u8>, DecodeError> {
    let mut tables = Tables::default();
    let rows = encode_rows(buffer, None, &mut tables)?;
    pack(&PictureContent {
        bounds: buffer.area(),
        styles: tables.styles,
        glyphs: tables.glyphs,
        rows,
        runs: runs.to_vec(),
    })
}

/// Decode and validate a picture encoding.
fn decode_picture(bytes: &[u8]) -> Result<BrowserPicture, DecodeError> {
    let content: PictureContent = unpack(bytes)?;
    let bounds = content.bounds;
    let count = usize::from(bounds.width) * usize::from(bounds.height);
    if count > MAX_PICTURE_CELLS
        || bounds.x.checked_add(bounds.width).is_none()
        || bounds.y.checked_add(bounds.height).is_none()
    {
        return Err(DecodeError::Limit("picture cells"));
    }
    if content.styles.len() > count
        || content.glyphs.len() > count
        || content.rows.len() > usize::from(bounds.height)
    {
        return Err(DecodeError::Limit("picture tables"));
    }
    if content
        .glyphs
        .iter()
        .any(|symbol| symbol.0.len() > Limits::default().symbol_bytes)
    {
        return Err(DecodeError::Limit("symbol"));
    }
    let mut buffer = Buffer::empty(bounds);
    decode_rows(
        content.rows,
        bounds,
        &content.styles,
        &content.glyphs,
        &mut buffer,
        false,
    )?;
    crate::contract::validate_cells(&buffer, Limits::default())?;
    BrowserPicture::validate_runs(bounds, &content.runs)?;
    Ok(BrowserPicture::decoded(bytes, buffer, content.runs))
}

/// Style and glyph tables shared by the rows of one message (or one picture).
#[derive(Default)]
struct Tables {
    styles: Vec<Style>,
    glyphs: Vec<Symbol>,
    style_index: BTreeMap<Vec<u8>, u32>,
    glyph_index: BTreeMap<String, u32>,
}

impl Tables {
    fn style(&mut self, style: Style) -> Result<u32, DecodeError> {
        let key = pack(&style)?;
        Ok(*self.style_index.entry(key).or_insert_with(|| {
            let index = self.styles.len() as u32;
            self.styles.push(style);
            index
        }))
    }
    fn glyph(&mut self, symbol: &str) -> u32 {
        *self
            .glyph_index
            .entry(symbol.to_owned())
            .or_insert_with(|| {
                let index = self.glyphs.len() as u32;
                self.glyphs.push(Symbol(symbol.to_owned()));
                index
            })
    }
}

/// The rows of `buffer` that differ from `base` (every row without one), as spans.
fn encode_rows(
    buffer: &Buffer,
    base: Option<&Buffer>,
    tables: &mut Tables,
) -> Result<Vec<Row>, DecodeError> {
    let area = buffer.area();
    let width = usize::from(area.width);
    let mut rows = Vec::new();
    for row in 0..area.height {
        let start = usize::from(row) * width;
        let Some(cells) = buffer.cells().slice(start..start + width) else {
            continue;
        };
        if base.is_some_and(|base| base.cells().slice(start..start + width) == Some(cells)) {
            continue;
        }
        let mut spans = Vec::new();
        let mut x = 0;
        while x < cells.len() {
            let unchanged = |index: usize| {
                base.is_some_and(|base| base.cells().get(start + index) == cells.get(index))
            };
            if unchanged(x) {
                let mut end = x + 1;
                while end < cells.len() && unchanged(end) {
                    end += 1;
                }
                spans.push(Span::Retain {
                    count: (end - x) as u16,
                });
                x = end;
                continue;
            }
            let cell = cells.at(x);
            let style = tables.style(cell.style)?;
            let mut end = x + 1;
            while end < cells.len() && !unchanged(end) && cells.at(end) == cell {
                end += 1;
            }
            if end - x >= 3 {
                spans.push(Span::Fill {
                    style,
                    glyph: tables.glyph(cell.symbol.as_str()),
                    width: cell.width(),
                    continuation: cell.is_wide_continuation(),
                    count: (end - x) as u16,
                });
            } else if ascii(cell) {
                end = x + 1;
                while end < cells.len()
                    && !unchanged(end)
                    && cells.at(end).style == cell.style
                    && ascii(cells.at(end))
                {
                    end += 1;
                }
                spans.push(Span::Ascii {
                    style,
                    bytes: (x..end)
                        .map(|index| cells.at(index).symbol.as_bytes()[0])
                        .collect(),
                });
            } else {
                end = x + 1;
                while end < cells.len()
                    && cells.at(end).style == cell.style
                    && !ascii(cells.at(end))
                {
                    end += 1;
                }
                spans.push(Span::Glyphs {
                    style,
                    cells: (x..end)
                        .map(|index| cells.at(index))
                        .map(|cell| {
                            (
                                tables.glyph(cell.symbol.as_str()),
                                cell.width(),
                                cell.is_wide_continuation(),
                            )
                        })
                        .collect(),
                });
            }
            x = end;
        }
        rows.push(Row { index: row, spans });
    }
    Ok(rows)
}

/// Install `rows` into `buffer` (whose area is `area`). Without a base (`delta` false) every
/// row must be present, in order.
fn decode_rows(
    rows: Vec<Row>,
    area: Rect,
    styles: &[Style],
    glyphs: &[Symbol],
    buffer: &mut Buffer,
    delta: bool,
) -> Result<(), DecodeError> {
    let mut previous = None;
    for row in rows {
        if row.index >= area.height || previous.is_some_and(|previous| row.index <= previous) {
            return Err(DecodeError::Invalid("row index"));
        }
        if !delta && row.index != previous.map_or(0, |index| index + 1) {
            return Err(DecodeError::Invalid("missing snapshot row"));
        }
        previous = Some(row.index);
        let mut x = 0_u16;
        for span in row.spans {
            if let Span::Retain { count } = span {
                if !delta || count == 0 {
                    return Err(DecodeError::Invalid("retain span"));
                }
                x = x
                    .checked_add(count)
                    .filter(|end| *end <= area.width)
                    .ok_or(DecodeError::Invalid("retain span"))?;
                continue;
            }
            let mut emit = |style: u32,
                            symbol: &str,
                            width: u8,
                            continuation: bool|
             -> Result<(), DecodeError> {
                if x >= area.width
                    || width > 2
                    || (continuation && (width != 0 || !symbol.is_empty()))
                    || (!continuation && (width == 0 || symbol.is_empty()))
                {
                    return Err(DecodeError::Invalid("cell width"));
                }
                let style = *styles
                    .get(style as usize)
                    .ok_or(DecodeError::Invalid("style index"))?;
                let point = Point::new(area.x + x, area.y + row.index);
                if buffer.get(point).is_none() {
                    return Err(DecodeError::Invalid("cell"));
                }
                // The exact topology the wire states; the frame is validated as a whole after.
                buffer.set_cell_verbatim(point, symbol, style, width, continuation);
                x += 1;
                Ok(())
            };
            match span {
                Span::Retain { .. } => return Err(DecodeError::Invalid("retain span")),
                Span::Fill {
                    style,
                    glyph,
                    width,
                    continuation,
                    count,
                } => {
                    if count == 0 {
                        return Err(DecodeError::Invalid("empty span"));
                    }
                    let symbol = glyphs
                        .get(glyph as usize)
                        .ok_or(DecodeError::Invalid("glyph index"))?;
                    for _ in 0..count {
                        emit(style, &symbol.0, width, continuation)?;
                    }
                }
                Span::Ascii { style, bytes } => {
                    if bytes.is_empty() {
                        return Err(DecodeError::Invalid("empty span"));
                    }
                    for byte in bytes {
                        if !(b' '..=b'~').contains(&byte) {
                            return Err(DecodeError::Invalid("ASCII"));
                        }
                        let byte = [byte];
                        emit(
                            style,
                            std::str::from_utf8(&byte)
                                .map_err(|_| DecodeError::Invalid("ASCII"))?,
                            1,
                            false,
                        )?;
                    }
                }
                Span::Glyphs { style, cells } => {
                    if cells.is_empty() {
                        return Err(DecodeError::Invalid("empty span"));
                    }
                    for (glyph, width, continuation) in cells {
                        let symbol = glyphs
                            .get(glyph as usize)
                            .ok_or(DecodeError::Invalid("glyph index"))?;
                        emit(style, &symbol.0, width, continuation)?;
                    }
                }
            }
        }
        if x != area.width {
            return Err(DecodeError::Invalid("row width"));
        }
    }
    if !delta && area.height != 0 && previous != Some(area.height - 1) {
        return Err(DecodeError::Invalid("missing snapshot row"));
    }
    Ok(())
}

fn existing_bytes(payload: &ImagePayload) -> &[u8] {
    match payload {
        ImagePayload::Png { bytes, .. } | ImagePayload::Pixels { bytes, .. } => bytes,
    }
}
fn ascii(cell: CellRef<'_>) -> bool {
    cell.width() == 1
        && !cell.is_wide_continuation()
        && cell.symbol.len() == 1
        && (b' '..=b'~').contains(&cell.symbol.as_bytes()[0])
}

pub fn decode_binary(
    bytes: &[u8],
    base: Option<&BrowserFrame>,
) -> Result<BrowserFrame, DecodeError> {
    decode_binary_with_resources(bytes, base, &[])
}
/// Decode a snapshot/delta with inline or separately supplied immutable resources.
///
/// Accepts every binary version: `BMWP\x05` (cells only; the frame has no native draws),
/// `BMWP\x06` (with native picture draws, see [`encode_picture_binary`]) and `BMWP\x07`
/// (with their edge cells too, see [`encode_edge_binary`]).
pub fn decode_binary_with_resources(
    bytes: &[u8],
    base: Option<&BrowserFrame>,
    resources: &[ImageResource],
) -> Result<BrowserFrame, DecodeError> {
    match read_message(bytes)? {
        (message, None) => decode_message(message, base, resources),
        (message, Some(native)) => {
            // A snapshot ignores the caller's base: its native section stands alone, so
            // pictures the base holds are neither available nor duplicates there.
            let delta_base = if message.base.is_some() { base } else { None };
            let frame = decode_message(message, base, resources)?;
            let layer = decode_native(native, delta_base)?;
            frame.with_native_layer(layer)
        }
    }
}

/// The frame message of any binary version, and the native section of versions 6 and 7.
fn read_message(bytes: &[u8]) -> Result<(Message, Option<NativeSection>), DecodeError> {
    if bytes.len() > MAX_BYTES {
        return Err(DecodeError::Limit("binary bytes"));
    }
    if bytes.starts_with(MAGIC) {
        return Ok((unpack(&bytes[MAGIC.len()..])?, None));
    }
    if bytes.starts_with(PICTURE_MAGIC) {
        let message: PictureMessage = unpack(&bytes[PICTURE_MAGIC.len()..])?;
        return Ok((
            message.frame,
            Some(NativeSection {
                pictures: message.pictures,
                draws: message.draws,
                layers: message.layers,
                edges: None,
            }),
        ));
    }
    if bytes.starts_with(EDGE_MAGIC) {
        let message: EdgeMessage = unpack(&bytes[EDGE_MAGIC.len()..])?;
        if message.pictures.draws.is_some() != message.edges.is_some() {
            return Err(DecodeError::Invalid("edges per draw"));
        }
        return Ok((
            message.pictures.frame,
            Some(NativeSection {
                pictures: message.pictures.pictures,
                draws: message.pictures.draws,
                layers: message.pictures.layers,
                edges: message.edges,
            }),
        ));
    }
    Err(DecodeError::Version)
}

fn decode_message(
    message: Message,
    base: Option<&BrowserFrame>,
    resources: &[ImageResource],
) -> Result<BrowserFrame, DecodeError> {
    let area = message.area;
    let count = usize::from(area.width) * usize::from(area.height);
    if count > Limits::default().cells
        || area.x.checked_add(area.width).is_none()
        || area.y.checked_add(area.height).is_none()
    {
        return Err(DecodeError::Limit("grid"));
    }
    let base = match &message.base {
        Some((generation, revision)) => {
            let base = base.ok_or(DecodeError::Invalid("missing delta base"))?;
            base.validate(Limits::default())?;
            if base.generation() != generation
                || base.revision() != *revision
                || message.generation != *generation
                || message.revision <= *revision
                || base.buffer().area() != area
            {
                return Err(DecodeError::Invalid("delta base"));
            }
            Some(base)
        }
        None => None,
    };
    if message.styles.len() > count
        || message.glyphs.len() > count
        || message.rows.len() > usize::from(area.height)
    {
        return Err(DecodeError::Limit("tables"));
    }
    for symbol in &message.glyphs {
        if symbol.0.len() > Limits::default().symbol_bytes {
            return Err(DecodeError::Limit("symbol"));
        }
    }
    let mut buffer = base.map_or_else(|| Buffer::empty(area), |base| base.buffer().clone());
    decode_rows(
        message.rows,
        area,
        &message.styles,
        &message.glyphs,
        &mut buffer,
        base.is_some(),
    )?;
    let metadata: BrowserFrame = match message.metadata {
        Some(bytes) => unpack(&bytes.0)?,
        None => base
            .ok_or(DecodeError::Invalid("missing metadata"))?
            .wire_metadata(),
    };
    if metadata != metadata.wire_metadata() {
        return Err(DecodeError::Invalid("metadata projection"));
    }
    let mut available = BTreeMap::new();
    // Immutable resources from a validated base remain available even when only
    // placements change. Full repairs remain self-contained.
    if let Some(base) = base {
        for placement in base.image_scene().placements() {
            available.insert(resource_id(&placement.payload), &placement.payload);
        }
    }
    if resources.len() + message.resources.len() > Limits::default().images * 2 {
        return Err(DecodeError::Limit("resources"));
    }
    let mut resource_bytes = 0_usize;
    for resource in &message.resources {
        resource_bytes = resource_bytes
            .checked_add(resource.bytes.0.len())
            .ok_or(DecodeError::Limit("resources"))?;
        if resource_bytes > Limits::default().image_bytes {
            return Err(DecodeError::Limit("resources"));
        }
    }
    let inline_resources = message
        .resources
        .iter()
        .map(|resource| resource.description.with_bytes(resource.bytes.0.clone()))
        .collect::<Result<Vec<_>, _>>()?;
    resource_bytes = 0;
    for resource in resources.iter().chain(&inline_resources) {
        let bytes = match &resource.payload {
            ImagePayload::Png { bytes, .. } | ImagePayload::Pixels { bytes, .. } => bytes,
        };
        resource_bytes = resource_bytes
            .checked_add(bytes.len())
            .ok_or(DecodeError::Limit("resources"))?;
        if resource_bytes > Limits::default().image_bytes {
            return Err(DecodeError::Limit("resources"));
        }
        if resource.id.len() != 64 {
            return Err(DecodeError::Invalid("resource ID"));
        }
        if resource.id != resource_id(&resource.payload) {
            return Err(DecodeError::Invalid("resource digest"));
        }
        if let Some(existing) = available.insert(resource.id.clone(), &resource.payload)
            && existing_bytes(existing) != resource.bytes()
        {
            return Err(DecodeError::Invalid("resource collision"));
        }
    }
    let images = match message.images {
        None => base
            .ok_or(DecodeError::Invalid("missing images"))?
            .image_scene()
            .clone(),
        Some(placements) => {
            if placements.len() > Limits::default().images {
                return Err(DecodeError::Limit("images"));
            }
            let mut scene = ImageScene::default();
            let mut contributions = Vec::new();
            let mut placement_bytes = 0_usize;
            let mut placement_pixels = 0_u64;
            let mut keys = std::collections::BTreeSet::new();
            for image in placements {
                if !keys.insert(image.key.clone()) {
                    return Err(DecodeError::Invalid("duplicate image key"));
                }
                image.resource.validate()?;
                let payload = available
                    .get(&image.resource.id)
                    .ok_or(DecodeError::Invalid("missing resource"))?;
                placement_bytes = placement_bytes
                    .checked_add(existing_bytes(payload).len())
                    .ok_or(DecodeError::Limit("image bytes"))?;
                placement_pixels +=
                    u64::from(image.resource.width) * u64::from(image.resource.height);
                if placement_bytes > Limits::default().image_bytes
                    || placement_pixels > Limits::default().image_pixels as u64
                {
                    return Err(DecodeError::Limit("image resources"));
                }
                let bytes = match payload {
                    ImagePayload::Png { bytes, .. } | ImagePayload::Pixels { bytes, .. } => {
                        bytes.clone()
                    }
                };
                let payload = image.resource.with_bytes(bytes.to_vec())?.payload;
                // Reconcile in one batch: frame-scoped images must not expire
                // while reconstructing other placements in the same snapshot.
                let placement = ImagePlacement {
                    fit: image.fit,
                    allocation: image.allocation,
                    key: image.key,
                    payload,
                    destination: image.destination,
                    clip: image.clip,
                    lifecycle: image.lifecycle,
                    z: 0,
                };
                contributions.push(ImageContribution::Present(placement));
            }
            scene.reconcile(&contributions);
            scene
        }
    };
    // Validate complete topology and every metadata field before returning.
    let frame = metadata.wire_restore(message.generation, message.revision, buffer, images);
    frame.validate(Limits::default())?;
    Ok(frame)
}
