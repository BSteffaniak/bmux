use std::collections::BTreeMap;

use bmux_tui::{
    buffer::Buffer,
    damage::Damage,
    focus::{FocusScopeId, FocusTrap},
    frame::Cursor,
    geometry::Rect,
    hit::HitMap,
    image::{ImagePayload, ImagePixelFormat},
    image_scene::ImageScene,
    presentation::PreparedPresentation,
    selection::{SelectionContentId, SelectionScene},
    semantic::SemanticScene,
};
use serde::{Deserialize, Serialize};

use crate::native::{BrowserNativeDraw, NativeLayer};

/// Full-snapshot wire version. Unknown versions are never guessed.
pub const WIRE_VERSION: u32 = 3;

/// Producer metadata that is not supplied by this output projection.
/// An empty scene alone never establishes availability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataKind {
    Selection,
    Semantics,
}

/// Hard bounds checked before a backend sees output.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub json_bytes: usize,
    pub cells: usize,
    pub regions: usize,
    pub images: usize,
    pub image_bytes: usize,
    pub image_pixels: usize,
    pub symbol_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            json_bytes: 16 * 1024 * 1024,
            cells: 262_144,
            regions: 4096,
            images: 128,
            image_bytes: 8 * 1024 * 1024,
            image_pixels: 16 * 1024 * 1024,
            symbol_bytes: 128,
        }
    }
}

/// Descriptive projection of a retained compositor surface, never a second scene.
/// The producer owns identity, ordering, geometry, revision and lifetime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SurfaceProvenance {
    /// Opaque UUID text copied from the native retained surface identity.
    pub retained_id: String,
    pub owner_plugin_id: Option<String>,
    pub owner_local_id: Option<String>,
    pub revision: Option<u64>,
    /// Exact native continuation watermark; absence does not imply completeness.
    pub stream_end: Option<u64>,
    /// Original allocation, which may extend outside the viewport.
    pub rect: Rect,
    /// Native compositor clip, preserved independently from the allocation.
    pub clip: Rect,
    pub layer: i16,
    pub z: i32,
    /// Opaque UUID text copied from the native content identity, if present.
    pub content_id: Option<String>,
    /// Producer supplies logical selection metadata for this surface.
    /// False remains explicit even when another surface supplies selection.
    pub selection_available: bool,
    /// Producer supplies semantic metadata for this surface.
    pub semantics_available: bool,
}

/// Clipped compositor declaration of regional metadata availability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetadataAvailability {
    pub area: Rect,
    pub selection: bool,
    pub semantics: bool,
}

/// A directional snapshot of shared TUI output, not a second compositor.
/// Full cells and reconciled images allow repair after any dropped frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserFrame {
    version: u32,
    revision: u64,
    generation: String,
    // Required in v3: v1 cannot establish producer metadata availability.
    unsupported_metadata: Vec<MetadataKind>,
    metadata_availability: Vec<MetadataAvailability>,
    #[serde(default)]
    surfaces: Vec<SurfaceProvenance>,
    buffer: Buffer,
    cursor: Option<Cursor>,
    hits: HitMap,
    focus_scope: Option<FocusScopeId>,
    focus: FocusTrap,
    selection: SelectionScene,
    selection_text_available: bool,
    #[serde(deserialize_with = "selection_text_map")]
    selection_text: BTreeMap<SelectionContentId, String>,
    semantics: SemanticScene,
    image_scene: ImageScene,
    damage: Damage,
    // Native picture draws travel only in binary version 6, never in JSON or the positional
    // metadata projection, so viewers that did not negotiate them see the cells alone.
    #[serde(skip)]
    native: NativeLayer,
}
impl BrowserFrame {
    // Binary metadata uses this exact positional v1 projection. Identity, grid
    // and image resources are carried in dedicated wire sections.
    pub(crate) fn wire_metadata(&self) -> Self {
        let mut metadata = self.clone();
        metadata.revision = 0;
        metadata.generation.clear();
        metadata.buffer = Buffer::empty(Rect::new(0, 0, 0, 0));
        metadata.image_scene = ImageScene::default();
        metadata.native = NativeLayer::default();
        metadata
    }

    /// Install a decoded native layer, validating the frame with it.
    pub(crate) fn with_native_layer(mut self, native: NativeLayer) -> Result<Self, DecodeError> {
        self.native = native;
        self.validate(Limits::default())?;
        Ok(self)
    }

    /// The native picture draws, in paint order: each drawn over the cells (which hold its
    /// fallback) by a viewer that can draw it.
    #[must_use]
    pub fn native_pictures(&self) -> &[BrowserNativeDraw] {
        &self.native.draws
    }

    /// Per image placement (in [`ImageScene::placements`] order), how many native draws lie
    /// below it: an image above none stays with the cells. Empty without native draws.
    #[must_use]
    pub fn image_layers(&self) -> &[u16] {
        &self.native.image_layers
    }

    /// This frame without its native draws: what a cells-only viewer is shown.
    #[must_use]
    pub fn without_native_pictures(mut self) -> Self {
        self.native = NativeLayer::default();
        self
    }

    /// This frame as the version-6 picture wire (`BMWP\x06`) carries it: its native draws
    /// without the cells under their pictures along their edges
    /// ([`crate::native::BrowserNativeDraw::underlays`]), which frames presented in process
    /// (a local surface) and the version-7 wire (`BMWP\x07`) hold. A version-6 viewer draws
    /// those edge cells over their fallback.
    #[must_use]
    pub fn without_native_underlays(mut self) -> Self {
        for draw in &mut self.native.draws {
            draw.drop_underlays();
        }
        self
    }

    pub(crate) fn wire_restore(
        mut self,
        generation: String,
        revision: u64,
        buffer: Buffer,
        images: ImageScene,
    ) -> Self {
        self.generation = generation;
        self.revision = revision;
        self.buffer = buffer;
        self.image_scene = images;
        self
    }

    pub fn from_prepared(
        revision: u64,
        prepared: &PreparedPresentation,
    ) -> Result<Self, DecodeError> {
        Self::from_prepared_in_generation("standalone", revision, prepared)
    }
    pub fn from_prepared_in_generation(
        generation: &str,
        revision: u64,
        prepared: &PreparedPresentation,
    ) -> Result<Self, DecodeError> {
        let selection_text: BTreeMap<_, _> = prepared
            .selection_text()
            .iter()
            .filter(|(id, _)| {
                prepared
                    .selection()
                    .fragments()
                    .iter()
                    .any(|fragment| &fragment.content_id == *id)
            })
            .map(|(id, text)| (id.clone(), text.clone()))
            .collect();
        let selection_text_available = prepared
            .selection()
            .fragments()
            .iter()
            .all(|fragment| selection_text.contains_key(&fragment.content_id));
        let frame = Self {
            version: WIRE_VERSION,
            revision,
            generation: generation.to_owned(),
            unsupported_metadata: Vec::new(),
            metadata_availability: prepared
                .metadata_availability()
                .iter()
                .map(|region| MetadataAvailability {
                    area: region.area,
                    selection: region.selection,
                    semantics: region.semantics,
                })
                .collect(),
            surfaces: Vec::new(),
            buffer: prepared.buffer().clone(),
            cursor: prepared.cursor(),
            hits: prepared.hits().clone(),
            focus_scope: prepared.focus_scope().cloned(),
            focus: prepared.focus().clone(),
            selection: prepared.selection().clone(),
            selection_text_available,
            selection_text: if selection_text_available {
                selection_text
            } else {
                BTreeMap::new()
            },
            semantics: prepared.semantics().clone(),
            image_scene: prepared.image_scene().clone(),
            damage: prepared.damage().clone(),
            native: NativeLayer::from_prepared(prepared),
        };
        frame.validate(Limits::default())?;
        Ok(frame)
    }
    pub fn with_surfaces(mut self, surfaces: Vec<SurfaceProvenance>) -> Result<Self, DecodeError> {
        self.surfaces = surfaces;
        self.validate(Limits::default())?;
        Ok(self)
    }
    pub fn with_unsupported_metadata(
        mut self,
        kinds: &[MetadataKind],
    ) -> Result<Self, DecodeError> {
        if kinds.len() > 2 {
            return Err(DecodeError::Limit("metadata availability"));
        }
        self.unsupported_metadata = kinds.to_vec();
        self.validate(Limits::default())?;
        Ok(self)
    }
    pub fn unsupported_metadata(&self) -> &[MetadataKind] {
        &self.unsupported_metadata
    }
    /// Categories supplied by some producers but not every retained surface.
    /// No surfaces is the standalone prepared-presentation contract.
    pub fn with_selection_text(
        mut self,
        text: &BTreeMap<SelectionContentId, String>,
    ) -> Result<Self, DecodeError> {
        validate_text_bounds(text)?;
        self.selection_text = text.clone();
        self.selection_text_available = true;
        self.validate(Limits::default())?;
        Ok(self)
    }
    pub const fn selection_text_available(&self) -> bool {
        self.selection_text_available
    }
    pub const fn selection_text(&self) -> &BTreeMap<SelectionContentId, String> {
        &self.selection_text
    }
    pub fn partial_metadata(&self) -> Vec<MetadataKind> {
        let mut partial = Vec::new();
        if !self.unsupported_metadata.contains(&MetadataKind::Selection)
            && (self
                .surfaces
                .iter()
                .any(|surface| !surface.selection_available)
                || self
                    .metadata_availability
                    .iter()
                    .any(|region| !region.selection))
        {
            partial.push(MetadataKind::Selection);
        }
        if !self.unsupported_metadata.contains(&MetadataKind::Semantics)
            && (self
                .surfaces
                .iter()
                .any(|surface| !surface.semantics_available)
                || self
                    .metadata_availability
                    .iter()
                    .any(|region| !region.semantics))
        {
            partial.push(MetadataKind::Semantics);
        }
        partial
    }
    pub fn metadata_availability(&self) -> &[MetadataAvailability] {
        &self.metadata_availability
    }
    pub fn surfaces(&self) -> &[SurfaceProvenance] {
        &self.surfaces
    }
    pub fn generation(&self) -> &str {
        &self.generation
    }
    pub const fn revision(&self) -> u64 {
        self.revision
    }
    pub const fn buffer(&self) -> &Buffer {
        &self.buffer
    }
    pub const fn cursor(&self) -> Option<Cursor> {
        self.cursor
    }
    pub const fn hits(&self) -> &HitMap {
        &self.hits
    }
    pub const fn focus(&self) -> &FocusTrap {
        &self.focus
    }
    pub const fn focus_scope(&self) -> Option<&FocusScopeId> {
        self.focus_scope.as_ref()
    }
    pub const fn selection(&self) -> &SelectionScene {
        &self.selection
    }
    pub const fn semantics(&self) -> &SemanticScene {
        &self.semantics
    }
    pub const fn image_scene(&self) -> &ImageScene {
        &self.image_scene
    }
    pub const fn damage(&self) -> &Damage {
        &self.damage
    }

    pub fn validate(&self, limits: Limits) -> Result<(), DecodeError> {
        if self.version != WIRE_VERSION {
            return Err(DecodeError::Version);
        }
        if self.generation.is_empty()
            || self.generation.len() > 128
            || self.generation.chars().any(char::is_control)
        {
            return Err(DecodeError::Invalid("generation"));
        }
        if self.unsupported_metadata.len() > 2 {
            return Err(DecodeError::Limit("metadata availability"));
        }
        if self.unsupported_metadata.len() == 2
            && self.unsupported_metadata[0] == self.unsupported_metadata[1]
        {
            return Err(DecodeError::Invalid("duplicate metadata availability"));
        }
        if (self.unsupported_metadata.contains(&MetadataKind::Selection)
            && (!self.selection.scopes().is_empty() || !self.selection.fragments().is_empty()))
            || (self.unsupported_metadata.contains(&MetadataKind::Semantics)
                && !self.semantics.regions().is_empty())
        {
            return Err(DecodeError::Invalid("unavailable metadata has content"));
        }
        validate_text_bounds(&self.selection_text)?;
        if !self.selection_text_available && !self.selection_text.is_empty() {
            return Err(DecodeError::Invalid(
                "unavailable selection text has content",
            ));
        }
        if self.unsupported_metadata.contains(&MetadataKind::Selection)
            && !self.selection_text.is_empty()
        {
            return Err(DecodeError::Invalid("unsupported selection has text"));
        }
        if self.revision == 0 {
            return Err(DecodeError::Invalid("zero revision"));
        }
        let area = self.buffer.area();
        valid_rect(area)?;
        let count = usize::from(area.width) * usize::from(area.height);
        if self.metadata_availability.len() > limits.regions {
            return Err(DecodeError::Limit("metadata availability"));
        }
        for region in &self.metadata_availability {
            valid_rect(region.area)?;
            within(region.area, area)?;
        }
        if self.surfaces.len() > limits.regions {
            return Err(DecodeError::Limit("surface provenance"));
        }
        let mut ids = std::collections::BTreeSet::new();
        for surface in &self.surfaces {
            if (surface.selection_available
                && self.unsupported_metadata.contains(&MetadataKind::Selection))
                || (surface.semantics_available
                    && self.unsupported_metadata.contains(&MetadataKind::Semantics))
            {
                return Err(DecodeError::Invalid(
                    "surface availability contradicts global unsupported metadata",
                ));
            }
            bounded_identity(&surface.retained_id, 128)?;
            if !ids.insert(surface.retained_id.as_str()) {
                return Err(DecodeError::Invalid("duplicate retained surface identity"));
            }
            if let Some(owner) = &surface.owner_plugin_id {
                bounded_identity(owner, 1024)?;
            }
            if let Some(local) = &surface.owner_local_id {
                bounded_identity(local, 1024)?;
            }
            if let Some(content) = &surface.content_id {
                bounded_identity(content, 128)?;
            }
            // Preserve original allocation and clip, even for offscreen retained
            // surfaces. Only the visible intersection is bounded by the viewport;
            // it is not written back into descriptive producer metadata.
            valid_rect(surface.rect)?;
            valid_rect(surface.clip)?;
            within(
                surface.rect.intersection(surface.clip).intersection(area),
                area,
            )?;
        }
        // Empty grids represent a committed hidden/zero-sized viewport. They
        // carry no cells or visible interaction, rather than inventing a cell.
        if count > limits.cells || self.buffer.cells().len() != count {
            return Err(DecodeError::Invalid("cell dimensions"));
        }
        validate_cells(&self.buffer, limits)?;
        if self
            .cursor
            .is_some_and(|cursor| !area.contains(cursor.position))
        {
            return Err(DecodeError::Invalid("cursor geometry"));
        }
        let regions = self.hits.regions().len()
            + self.semantics.regions().len()
            + self.selection.scopes().len()
            + self.selection.fragments().len();
        if regions > limits.regions || self.focus.targets().len() > limits.regions {
            return Err(DecodeError::Limit("metadata"));
        }
        for region in self.hits.regions() {
            within(region.area, area)?;
        }
        for region in self.semantics.regions() {
            within(region.area, area)?;
        }
        for scope in self.selection.scopes() {
            bounded_identity(scope.id.as_str(), 1024)?;
            if let Some(parent) = &scope.parent {
                bounded_identity(parent.as_str(), 1024)?;
            }
            within(scope.area, area)?;
            within(scope.initiation_area, area)?;
        }
        for fragment in self.selection.fragments() {
            bounded_identity(fragment.content_id.as_str(), 1024)?;
            bounded_identity(fragment.scope_id.as_str(), 1024)?;
            bounded_identity(fragment.id.as_str(), 1024)?;
            if self.selection_text_available {
                let text = self
                    .selection_text
                    .get(&fragment.content_id)
                    .ok_or(DecodeError::Invalid("missing selection source text"))?;
                for range in std::iter::once(&fragment.source_range)
                    .chain(fragment.word_range.iter())
                    .chain(fragment.line_range.iter())
                {
                    if range.start > range.end
                        || range.end > text.len()
                        || !text.is_char_boundary(range.start)
                        || !text.is_char_boundary(range.end)
                    {
                        return Err(DecodeError::Invalid("selection source range"));
                    }
                }
            }
            within(fragment.area, area)?;
        }
        self.selection
            .validate()
            .map_err(|_| DecodeError::Invalid("selection scene"))?;
        let mut expected_focus =
            FocusTrap::from_hits(&self.hits, self.focus_scope.as_ref(), self.focus.active());
        if self.focus.active().is_none() {
            expected_focus.clear_active();
        }
        if expected_focus != self.focus {
            return Err(DecodeError::Invalid("focus scene"));
        }
        if let Damage::Regions(regions) = &self.damage {
            if regions.len() > limits.regions {
                return Err(DecodeError::Limit("damage"));
            }
            for region in regions {
                within(*region, area)?;
            }
        }
        if self.image_scene.placements().len() > limits.images {
            return Err(DecodeError::Limit("images"));
        }
        let mut bytes_total = 0_usize;
        let mut pixels_total = 0_usize;
        for placement in self.image_scene.placements() {
            if placement.key.as_str().is_empty()
                || placement.key.as_str().len() > 1024
                || self.image_scene.get(&placement.key) != Some(placement)
            {
                return Err(DecodeError::Invalid("image identity"));
            }
            valid_rect(placement.destination)?;
            if placement
                .allocation
                .is_some_and(|bounds| !bounds.covers(placement.destination))
            {
                return Err(DecodeError::Invalid("image allocation"));
            }
            within(placement.clip, area)?;
            let (bytes, width, height, channels) = match &placement.payload {
                ImagePayload::Png {
                    bytes,
                    width,
                    height,
                } => {
                    // IHDR fixes decoded allocation before the browser image decoder runs.
                    if bytes.len() < 33
                        || &bytes[..8] != b"\x89PNG\r\n\x1a\n"
                        || bytes[8..12] != 13_u32.to_be_bytes()
                        || &bytes[12..16] != b"IHDR"
                        || bytes[16..20] != width.to_be_bytes()
                        || bytes[20..24] != height.to_be_bytes()
                    {
                        return Err(DecodeError::Unsupported("PNG header/dimensions"));
                    }
                    (bytes, *width, *height, None)
                }
                ImagePayload::Pixels {
                    bytes,
                    width,
                    height,
                    format,
                } => (
                    bytes,
                    *width,
                    *height,
                    Some(match format {
                        ImagePixelFormat::Rgb8 => 3,
                        ImagePixelFormat::Rgba8 | ImagePixelFormat::Rgba8Opaque => 4,
                    }),
                ),
            };
            let pixels = usize::try_from(width)
                .ok()
                .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
                .ok_or(DecodeError::Limit("image dimensions"))?;
            if pixels == 0 || pixels > limits.image_pixels {
                return Err(DecodeError::Limit("image pixels"));
            }
            if channels.is_some_and(|channels| pixels.checked_mul(channels) != Some(bytes.len())) {
                return Err(DecodeError::Invalid("pixel payload length"));
            }
            bytes_total = bytes_total
                .checked_add(bytes.len())
                .ok_or(DecodeError::Limit("image bytes"))?;
            pixels_total = pixels_total
                .checked_add(pixels)
                .ok_or(DecodeError::Limit("image pixels"))?;
            if bytes_total > limits.image_bytes || pixels_total > limits.image_pixels {
                return Err(DecodeError::Limit("image resources"));
            }
        }
        self.native
            .validate(area, self.image_scene.placements().len())?;
        // Native output admission uses the shared positional representation,
        // not expanded JSON cell objects. JSON input/output still enforces its
        // independent byte budget in decode_json/encode_json.
        let bytes = bmux_codec::to_positional_vec(self)
            .map_err(|_| DecodeError::Invalid("snapshot encoding"))?;
        if bytes.len() > limits.json_bytes {
            return Err(DecodeError::Limit("snapshot bytes"));
        }
        Ok(())
    }
}
/// Every cell's style, symbol and wide-glyph topology.
pub(crate) fn validate_cells(buffer: &Buffer, limits: Limits) -> Result<(), DecodeError> {
    let area = buffer.area();
    for (index, cell) in buffer.cells().iter().enumerate() {
        let known = bmux_tui::style::Modifier::BOLD
            | bmux_tui::style::Modifier::DIM
            | bmux_tui::style::Modifier::ITALIC
            | bmux_tui::style::Modifier::UNDERLINE
            | bmux_tui::style::Modifier::SLOW_BLINK
            | bmux_tui::style::Modifier::REVERSED
            | bmux_tui::style::Modifier::HIDDEN
            | bmux_tui::style::Modifier::CROSSED_OUT
            | bmux_tui::style::Modifier::UNDERLINE_STYLES;
        if !cell.style.modifiers.difference(known).is_empty() {
            return Err(DecodeError::Unsupported("style modifier"));
        }
        let x = index % usize::from(area.width);
        if cell.symbol.len() > limits.symbol_bytes || cell.symbol.chars().any(char::is_control) {
            return Err(DecodeError::Invalid("cell symbol"));
        }
        if cell.is_wide_continuation() {
            if x == 0
                || cell.width() != 0
                || !cell.symbol.is_empty()
                || !buffer.cells().at(index - 1).is_wide_leader()
                || buffer.cells().at(index - 1).style != cell.style
            {
                return Err(DecodeError::Invalid("wide continuation"));
            }
        } else {
            let width = bmux_cell_geometry::display_width(cell.symbol.as_str()).clamp(1, 2);
            if usize::from(cell.width()) != width {
                return Err(DecodeError::Invalid("cell width"));
            }
            if width == 2
                && (x + 1 >= usize::from(area.width)
                    || !buffer.cells().at(index + 1).is_wide_continuation())
            {
                return Err(DecodeError::Invalid("wide leader"));
            }
        }
    }
    Ok(())
}
fn bounded_identity(id: &str, limit: usize) -> Result<(), DecodeError> {
    if id.is_empty() || id.len() > limit || id.chars().any(char::is_control) {
        return Err(DecodeError::Invalid("surface identity"));
    }
    Ok(())
}
fn valid_rect(area: Rect) -> Result<(), DecodeError> {
    if area.x.checked_add(area.width).is_none() || area.y.checked_add(area.height).is_none() {
        return Err(DecodeError::Invalid("overflowing rectangle"));
    }
    Ok(())
}
fn validate_text_bounds(text: &BTreeMap<SelectionContentId, String>) -> Result<(), DecodeError> {
    if text.len() > 4096 {
        return Err(DecodeError::Limit("selection text entries"));
    }
    let mut total = 0_usize;
    for (id, value) in text {
        bounded_identity(id.as_str(), 1024)?;
        if value.len() > 64 * 1024 {
            return Err(DecodeError::Limit("selection text value"));
        }
        total = total
            .checked_add(value.len())
            .ok_or(DecodeError::Limit("selection text bytes"))?;
        if total > 1024 * 1024 {
            return Err(DecodeError::Limit("selection text bytes"));
        }
    }
    Ok(())
}

fn selection_text_map<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<SelectionContentId, String>, D::Error> {
    struct TextVisitor;
    impl<'de> serde::de::Visitor<'de> for TextVisitor {
        type Value = BTreeMap<SelectionContentId, String>;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a bounded selection source-text map with unique IDs")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut access: M,
        ) -> Result<Self::Value, M::Error> {
            let mut map = BTreeMap::new();
            let mut total = 0_usize;
            while let Some((id, value)) = access.next_entry::<SelectionContentId, String>()? {
                if map.len() >= 4096 || value.len() > 64 * 1024 {
                    return Err(serde::de::Error::custom("selection text limit"));
                }
                bounded_identity(id.as_str(), 1024).map_err(serde::de::Error::custom)?;
                total = total
                    .checked_add(value.len())
                    .ok_or_else(|| serde::de::Error::custom("selection text bytes"))?;
                if total > 1024 * 1024 {
                    return Err(serde::de::Error::custom("selection text bytes"));
                }
                if map.insert(id, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate selection source ID"));
                }
            }
            Ok(map)
        }
    }
    deserializer.deserialize_map(TextVisitor)
}

fn within(rect: Rect, area: Rect) -> Result<(), DecodeError> {
    valid_rect(rect)?;
    if rect.intersection(area) != rect {
        return Err(DecodeError::Invalid("unclipped geometry"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    Version,
    Limit(&'static str),
    Invalid(&'static str),
    Unsupported(&'static str),
    Json(String),
}
impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for DecodeError {}

pub fn decode_json(json: &str, limits: Limits) -> Result<BrowserFrame, DecodeError> {
    if json.len() > limits.json_bytes {
        return Err(DecodeError::Limit("JSON bytes"));
    }
    // Inspect compatibility before decoding any shared primitive. Serde recursion
    // limits and the byte bound also bound malformed/unknown resource input.
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|error| DecodeError::Json(error.to_string()))?;
    if value.get("version").and_then(serde_json::Value::as_u64) != Some(u64::from(WIRE_VERSION)) {
        return Err(DecodeError::Version);
    }
    // Parse the original text, preserving duplicate-field rejection.
    let frame: BrowserFrame =
        serde_json::from_str(json).map_err(|error| DecodeError::Json(error.to_string()))?;
    frame.validate(limits)?;
    Ok(frame)
}
pub fn encode_json(frame: &BrowserFrame) -> Result<String, DecodeError> {
    frame.validate(Limits::default())?;
    let json =
        serde_json::to_string(frame).map_err(|error| DecodeError::Json(error.to_string()))?;
    if json.len() > Limits::default().json_bytes {
        return Err(DecodeError::Limit("JSON bytes"));
    }
    Ok(json)
}

#[cfg(test)]
mod metadata_availability_tests {
    use super::{
        BrowserFrame, Limits, MetadataAvailability, MetadataKind, decode_json, encode_json,
    };
    use bmux_tui::{
        damage::Damage, geometry::Rect, paint::LocalRect, presentation::PresentationState,
    };

    #[test]
    fn unavailable_regions_preserve_outer_metadata_and_only_public_source_text() {
        use bmux_tui::selection::{SelectionContentId, SelectionScope, plain_text_fragments};
        use bmux_tui::semantic::SemanticRegion;
        let state = PresentationState::new(Rect::new(0, 0, 8, 4));
        let prepare = |unavailable| {
            let mut prepared = state
                .prepare(Damage::Full, |cx| {
                    cx.push_selection_scope(SelectionScope::new("text", Rect::new(0, 0, 2, 1)));
                    for fragment in
                        plain_text_fragments("text", "source", Rect::new(0, 0, 2, 1), 0, "hi", 0, 1)
                    {
                        cx.push_selection_fragment(fragment);
                    }
                    cx.push_semantic(SemanticRegion::new("text", Rect::new(0, 0, 2, 1), "label"));
                    if unavailable {
                        cx.declare_metadata_availability(LocalRect::new(2, 1, 3, 2), false, false);
                    }
                })
                .unwrap();
            prepared
                .set_selection_text(
                    [
                        ("source".into(), "hi".to_owned()),
                        ("private".into(), "PRIVATE-NOTES-NEVER-PUBLISH".to_owned()),
                    ]
                    .into(),
                )
                .unwrap();
            prepared
        };
        let complete = prepare(false);
        let base = BrowserFrame::from_prepared(1, &complete).unwrap();
        let partial = prepare(true);
        let frame = BrowserFrame::from_prepared(2, &partial).unwrap();
        assert!(frame.unsupported_metadata().is_empty());
        assert_eq!(
            frame.partial_metadata(),
            vec![MetadataKind::Selection, MetadataKind::Semantics]
        );
        assert_eq!(frame.selection(), partial.selection());
        assert_eq!(frame.semantics(), partial.semantics());
        assert_eq!(frame.selection_text().len(), 1);
        assert_eq!(
            frame.selection_text()[&SelectionContentId::new("source")],
            "hi"
        );
        assert!(frame.selection_text_available());
        assert_eq!(
            frame.metadata_availability(),
            &[MetadataAvailability {
                area: Rect::new(2, 1, 3, 2),
                selection: false,
                semantics: false,
            }]
        );
        let json = encode_json(&frame).unwrap();
        assert!(!json.contains("PRIVATE-NOTES-NEVER-PUBLISH"));
        assert!(!json.contains("private"));
        assert_eq!(decode_json(&json, Limits::default()).unwrap(), frame);
        let encoded = crate::encode_binary(&frame).unwrap();
        assert_eq!(crate::decode_binary(&encoded, None).unwrap(), frame);
        assert!(
            !encoded
                .windows(b"PRIVATE-NOTES-NEVER-PUBLISH".len())
                .any(|bytes| bytes == b"PRIVATE-NOTES-NEVER-PUBLISH")
        );
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("metadata_availability");
        assert!(decode_json(&value.to_string(), Limits::default()).is_err());
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["metadata_availability"] = serde_json::json!(vec![
            MetadataAvailability {
                area: Rect::new(2, 1, 3, 2),
                selection: false,
                semantics: false,
            };
            Limits::default().regions + 1
        ]);
        assert!(decode_json(&value.to_string(), Limits::default()).is_err());
        for invalid in [
            serde_json::json!([{ "area": {"x": 8, "y": 0, "width": 1, "height": 1}, "selection": false, "semantics": false }]),
            serde_json::json!([{ "area": {"x": 2, "y": 1, "width": 3, "height": 2}, "selection": false }]),
        ] {
            let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
            value["metadata_availability"] = invalid;
            assert!(decode_json(&value.to_string(), Limits::default()).is_err());
        }
        let delta = crate::encode_delta(&frame, &base).unwrap();
        assert_eq!(crate::decode_binary(&delta, Some(&base)).unwrap(), frame);
        let restored = BrowserFrame::from_prepared(3, &complete).unwrap();
        let delta = crate::encode_delta(&restored, &frame).unwrap();
        assert_eq!(
            crate::decode_binary(&delta, Some(&frame)).unwrap(),
            restored
        );
    }

    #[test]
    fn regional_unavailability_projects_through_full_wire_contract() {
        let mut state = PresentationState::new(Rect::new(0, 0, 8, 4));
        let prepared = state
            .prepare(Damage::Full, |cx| {
                cx.declare_metadata_availability(LocalRect::new(2, 1, 3, 2), false, false);
            })
            .unwrap();
        let frame = BrowserFrame::from_prepared(1, &prepared).unwrap();
        assert!(frame.unsupported_metadata().is_empty());
        assert_eq!(
            frame.partial_metadata(),
            vec![MetadataKind::Selection, MetadataKind::Semantics]
        );
        assert_eq!(frame.metadata_availability().len(), 1);
        let encoded = crate::encode_binary(&frame).unwrap();
        assert_eq!(crate::decode_binary(&encoded, None).unwrap(), frame);
        assert_eq!(
            state.present_prepared(Some(prepared), |_, _| Err::<(), _>("failed")),
            Err("failed")
        );
        assert!(state.metadata_availability().is_empty());
        let hidden = state
            .prepare(Damage::Full, |cx| {
                cx.declare_metadata_availability(LocalRect::new(2, 1, 3, 2), false, false);
                cx.occlude(LocalRect::new(2, 1, 3, 2));
            })
            .unwrap();
        let hidden = BrowserFrame::from_prepared(2, &hidden).unwrap();
        assert!(hidden.unsupported_metadata().is_empty());
        assert!(hidden.metadata_availability().is_empty());
        assert!(hidden.partial_metadata().is_empty());
        let encoded = crate::encode_binary(&hidden).unwrap();
        assert_eq!(crate::decode_binary(&encoded, None).unwrap(), hidden);
    }
}
