//! The resolved render tree: what [`crate::render`] draws.
//!
//! Conversion resolves the cascade, units, `<use>`, `<switch>`, nested viewports, markers
//! and text into groups, paths and images. Paint servers, clip paths, masks and filters are
//! shared through `Arc`s. Coordinates are in user units; each [`Group`] carries the
//! transform from its children's space to its parent's.

use std::sync::Arc;

use bmux_raster::path::{FillRule, LineCap, LineJoin, Path, Transform};

pub use crate::values::{AspectRatio, Color, Rect};

/// A size in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Size {
    width: f32,
    height: f32,
}

impl Size {
    /// A size (both sides must be positive and finite).
    #[must_use]
    pub fn from_wh(width: f32, height: f32) -> Option<Self> {
        (width > 0.0 && height > 0.0 && width.is_finite() && height.is_finite())
            .then_some(Self { width, height })
    }

    /// The width.
    #[must_use]
    pub const fn width(&self) -> f32 {
        self.width
    }

    /// The height.
    #[must_use]
    pub const fn height(&self) -> f32 {
        self.height
    }
}

/// A node of the render tree.
#[derive(Debug, Clone)]
pub enum Node {
    /// A group (with optional compositing effects).
    Group(Box<Group>),
    /// A filled and / or stroked path.
    Path(Box<PathNode>),
    /// A raster or SVG image.
    Image(Box<Image>),
}

impl Node {
    /// The element id the node came from (may be empty).
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Group(g) => &g.id,
            Self::Path(p) => &p.id,
            Self::Image(i) => &i.id,
        }
    }

    /// The bounding box of the node's geometry in its parent's coordinates (fill
    /// geometry, strokes excluded), if it has any.
    #[must_use]
    pub fn bbox(&self) -> Option<Rect> {
        match self {
            Self::Group(g) if g.bbox_exempt => None,
            Self::Group(g) => g.bbox().map(|b| b.transform(&g.transform)),
            Self::Path(p) => p.bbox,
            Self::Image(i) => Some(i.view_rect),
        }
    }
}

/// `mix-blend-mode` and `feBlend` modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BlendMode {
    /// Source over.
    #[default]
    Normal,
    /// Multiply.
    Multiply,
    /// Screen.
    Screen,
    /// Overlay.
    Overlay,
    /// Darken.
    Darken,
    /// Lighten.
    Lighten,
    /// Colour dodge.
    ColorDodge,
    /// Colour burn.
    ColorBurn,
    /// Hard light.
    HardLight,
    /// Soft light.
    SoftLight,
    /// Difference.
    Difference,
    /// Exclusion.
    Exclusion,
    /// Hue.
    Hue,
    /// Saturation.
    Saturation,
    /// Colour.
    Color,
    /// Luminosity.
    Luminosity,
}

/// A group.
#[derive(Debug, Clone)]
pub struct Group {
    /// Element id.
    pub id: String,
    /// Children space to parent space.
    pub transform: Transform,
    /// Group opacity.
    pub opacity: f32,
    /// Blend mode used when compositing the group.
    pub blend_mode: BlendMode,
    /// `isolation: isolate`.
    pub isolate: bool,
    /// Clip path.
    pub clip_path: Option<Arc<ClipPath>>,
    /// Mask.
    pub mask: Option<Arc<Mask>>,
    /// Filters, applied in order.
    pub filters: Vec<Arc<Filter>>,
    /// Children in paint order.
    pub children: Vec<Node>,
    /// Excluded from bounding boxes (marker instances).
    pub bbox_exempt: bool,
}

impl Default for Group {
    fn default() -> Self {
        Self {
            id: String::new(),
            transform: Transform::IDENTITY,
            opacity: 1.0,
            blend_mode: BlendMode::Normal,
            isolate: false,
            clip_path: None,
            mask: None,
            filters: Vec::new(),
            children: Vec::new(),
            bbox_exempt: false,
        }
    }
}

impl Group {
    /// Whether drawing the group needs an offscreen layer.
    #[must_use]
    pub fn needs_layer(&self) -> bool {
        self.opacity < 1.0
            || self.clip_path.is_some()
            || self.mask.is_some()
            || !self.filters.is_empty()
            || self.blend_mode != BlendMode::Normal
            || self.isolate
    }

    /// The union of the children's bounding boxes in the group's own coordinates.
    #[must_use]
    pub fn bbox(&self) -> Option<Rect> {
        self.children
            .iter()
            .filter_map(Node::bbox)
            .reduce(|a, b| a.union(&b))
    }
}

/// Coordinate system units for paint servers, clips, masks and filters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Units {
    /// The user space of the referencing element.
    UserSpaceOnUse,
    /// Fractions of the referencing element's bounding box.
    ObjectBoundingBox,
}

/// `spreadMethod`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpreadMethod {
    /// Extend the end colours.
    #[default]
    Pad,
    /// Mirror the gradient.
    Reflect,
    /// Repeat the gradient.
    Repeat,
}

/// A gradient stop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stop {
    /// Offset in 0..=1.
    pub offset: f32,
    /// Colour with `stop-opacity` folded into its alpha.
    pub color: Color,
}

/// Properties shared by gradients.
#[derive(Debug, Clone)]
pub struct BaseGradient {
    /// Element id.
    pub id: String,
    /// `gradientUnits`.
    pub units: Units,
    /// `gradientTransform`.
    pub transform: Transform,
    /// `spreadMethod`.
    pub spread: SpreadMethod,
    /// `color-interpolation` for the stops.
    pub color_space: ColorSpace,
    /// At least two stops.
    pub stops: Vec<Stop>,
}

/// A linear gradient.
#[derive(Debug, Clone)]
pub struct LinearGradient {
    /// Shared properties.
    pub base: BaseGradient,
    /// Start x.
    pub x1: f32,
    /// Start y.
    pub y1: f32,
    /// End x.
    pub x2: f32,
    /// End y.
    pub y2: f32,
}

/// A radial gradient.
#[derive(Debug, Clone)]
pub struct RadialGradient {
    /// Shared properties.
    pub base: BaseGradient,
    /// End circle centre x.
    pub cx: f32,
    /// End circle centre y.
    pub cy: f32,
    /// End circle radius.
    pub r: f32,
    /// Focal circle centre x.
    pub fx: f32,
    /// Focal circle centre y.
    pub fy: f32,
    /// Focal circle radius.
    pub fr: f32,
}

/// A pattern.
#[derive(Debug, Clone)]
pub struct Pattern {
    /// Element id.
    pub id: String,
    /// `patternUnits` (for the tile rectangle).
    pub units: Units,
    /// `patternContentUnits`.
    pub content_units: Units,
    /// `patternTransform`.
    pub transform: Transform,
    /// The tile rectangle.
    pub rect: Rect,
    /// `viewBox` and `preserveAspectRatio`.
    pub view_box: Option<(Rect, AspectRatio)>,
    /// The tile content.
    pub root: Group,
}

/// What a fill or stroke paints with.
#[derive(Debug, Clone)]
pub enum Paint {
    /// A solid colour.
    Color(Color),
    /// A linear gradient.
    LinearGradient(Arc<LinearGradient>),
    /// A radial gradient.
    RadialGradient(Arc<RadialGradient>),
    /// A pattern.
    Pattern(Arc<Pattern>),
}

/// A fill.
#[derive(Debug, Clone)]
pub struct Fill {
    /// The paint.
    pub paint: Paint,
    /// `fill-opacity`.
    pub opacity: f32,
    /// `fill-rule`.
    pub rule: FillRule,
}

/// A stroke.
#[derive(Debug, Clone)]
pub struct Stroke {
    /// The paint.
    pub paint: Paint,
    /// `stroke-opacity`.
    pub opacity: f32,
    /// `stroke-width` (positive).
    pub width: f32,
    /// `stroke-linecap`.
    pub cap: LineCap,
    /// `stroke-linejoin`.
    pub join: LineJoin,
    /// `stroke-miterlimit` (at least 1).
    pub miter_limit: f32,
    /// `stroke-dasharray` (even length, all non-negative, positive sum) or empty.
    pub dasharray: Vec<f32>,
    /// `stroke-dashoffset`.
    pub dashoffset: f32,
}

/// `paint-order` for fill and stroke.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PaintOrder {
    /// Fill, then stroke.
    #[default]
    FillAndStroke,
    /// Stroke, then fill.
    StrokeAndFill,
}

/// A path to fill and / or stroke.
#[derive(Debug, Clone)]
pub struct PathNode {
    /// Element id.
    pub id: String,
    /// `visibility`.
    pub visible: bool,
    /// The fill.
    pub fill: Option<Fill>,
    /// The stroke.
    pub stroke: Option<Stroke>,
    /// `paint-order`.
    pub paint_order: PaintOrder,
    /// Whether edges are anti-aliased (`shape-rendering` other than `crispEdges`).
    pub anti_alias: bool,
    /// The geometry in user units.
    pub data: Path,
    /// The tight bounding box of `data`.
    pub bbox: Option<Rect>,
    /// The bounding box `objectBoundingBox` paint units refer to (the whole text element
    /// for glyph runs); `bbox` when `None`.
    pub paint_bbox: Option<Rect>,
}

/// `image-rendering`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageRendering {
    /// Smooth (bilinear) sampling.
    #[default]
    Smooth,
    /// Nearest-neighbour sampling (`pixelated`, `optimizeSpeed`, `crisp-edges`).
    Pixelated,
}

/// Decoded raster pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RasterImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Premultiplied RGBA8.
    pub data: Vec<u8>,
}

/// An image's content.
#[derive(Debug, Clone)]
pub enum ImageKind {
    /// Raster pixels.
    Raster(Arc<RasterImage>),
    /// A nested SVG document.
    Svg(Arc<crate::Tree>),
}

/// An image placed in a viewport.
#[derive(Debug, Clone)]
pub struct Image {
    /// Element id.
    pub id: String,
    /// `visibility`.
    pub visible: bool,
    /// The viewport (`x`, `y`, `width`, `height`).
    pub view_rect: Rect,
    /// `preserveAspectRatio`.
    pub aspect: AspectRatio,
    /// `image-rendering`.
    pub rendering: ImageRendering,
    /// The content.
    pub kind: ImageKind,
}

/// A clip path.
#[derive(Debug, Clone)]
pub struct ClipPath {
    /// Element id.
    pub id: String,
    /// `clipPathUnits`.
    pub units: Units,
    /// The clipPath element's `transform`.
    pub transform: Transform,
    /// A clip path on the clipPath element itself (intersected).
    pub clip_path: Option<Arc<Self>>,
    /// The clipping geometry: paths (filled with their `clip-rule`) and groups (which may
    /// carry their own clip path).
    pub root: Group,
}

/// `mask-type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MaskType {
    /// Luminance times alpha.
    #[default]
    Luminance,
    /// Alpha only.
    Alpha,
}

/// A mask.
#[derive(Debug, Clone)]
pub struct Mask {
    /// Element id.
    pub id: String,
    /// `maskUnits` (for `rect`).
    pub units: Units,
    /// `maskContentUnits`.
    pub content_units: Units,
    /// The mask region.
    pub rect: Rect,
    /// `mask-type` (or the masked element's `mask-mode`).
    pub kind: MaskType,
    /// `color-interpolation`: luminance is computed in linear RGB when `LinearRgb`.
    pub color_space: ColorSpace,
    /// A mask on the mask element itself.
    pub mask: Option<Arc<Self>>,
    /// The mask content.
    pub root: Group,
}

/// A filter.
#[derive(Debug, Clone)]
pub struct Filter {
    /// Element id.
    pub id: String,
    /// `filterUnits`.
    pub units: Units,
    /// `primitiveUnits`.
    pub primitive_units: Units,
    /// The filter region.
    pub rect: Rect,
    /// The primitives in order.
    pub primitives: Vec<Primitive>,
}

/// `color-interpolation-filters`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorSpace {
    /// sRGB.
    Srgb,
    /// Linear RGB (the default).
    #[default]
    LinearRgb,
}

/// A filter primitive input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// The element's rendering.
    SourceGraphic,
    /// The element's alpha.
    SourceAlpha,
    /// A named result (or the previous result when empty).
    Reference(String),
}

/// `feComposite` operators.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CompositeOperator {
    /// Over.
    Over,
    /// In.
    In,
    /// Out.
    Out,
    /// Atop.
    Atop,
    /// Xor.
    Xor,
    /// `k1*i1*i2 + k2*i1 + k3*i2 + k4`.
    Arithmetic(f32, f32, f32, f32),
}

/// `feColorMatrix` kinds.
#[derive(Debug, Clone, PartialEq)]
pub enum ColorMatrixKind {
    /// A 4x5 matrix (20 values).
    Matrix(Vec<f32>),
    /// Saturation.
    Saturate(f32),
    /// Hue rotation in degrees.
    HueRotate(f32),
    /// Luminance to alpha.
    LuminanceToAlpha,
}

/// One `feComponentTransfer` function.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum TransferFunction {
    /// Identity.
    #[default]
    Identity,
    /// Table lookup.
    Table(Vec<f32>),
    /// Discrete steps.
    Discrete(Vec<f32>),
    /// `slope * c + intercept`.
    Linear(f32, f32),
    /// `amplitude * c^exponent + offset`.
    Gamma(f32, f32, f32),
}

/// `feMorphology` operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MorphologyOperator {
    /// Shrink.
    Erode,
    /// Grow.
    Dilate,
}

/// A filter primitive's operation.
#[derive(Debug, Clone)]
pub enum PrimitiveKind {
    /// `feGaussianBlur`.
    GaussianBlur {
        /// Input.
        input: Input,
        /// Standard deviation in x (primitive units).
        std_dev_x: f32,
        /// Standard deviation in y.
        std_dev_y: f32,
    },
    /// `feOffset`.
    Offset {
        /// Input.
        input: Input,
        /// Shift in x.
        dx: f32,
        /// Shift in y.
        dy: f32,
    },
    /// `feFlood`.
    Flood {
        /// `flood-color` with `flood-opacity` folded in.
        color: Color,
    },
    /// `feComposite`.
    Composite {
        /// First input.
        input1: Input,
        /// Second input.
        input2: Input,
        /// Operator.
        operator: CompositeOperator,
    },
    /// `feMerge`.
    Merge {
        /// Inputs, bottom first.
        inputs: Vec<Input>,
    },
    /// `feColorMatrix`.
    ColorMatrix {
        /// Input.
        input: Input,
        /// Matrix.
        kind: ColorMatrixKind,
    },
    /// `feBlend`.
    Blend {
        /// Top input.
        input1: Input,
        /// Bottom input.
        input2: Input,
        /// Mode.
        mode: BlendMode,
    },
    /// `feDropShadow`.
    DropShadow {
        /// Input.
        input: Input,
        /// Shift in x.
        dx: f32,
        /// Shift in y.
        dy: f32,
        /// Standard deviation in x.
        std_dev_x: f32,
        /// Standard deviation in y.
        std_dev_y: f32,
        /// Shadow colour with opacity folded in.
        color: Color,
    },
    /// `feComponentTransfer`.
    ComponentTransfer {
        /// Input.
        input: Input,
        /// Functions for R, G, B and A.
        functions: [TransferFunction; 4],
    },
    /// `feMorphology`.
    Morphology {
        /// Input.
        input: Input,
        /// Operator.
        operator: MorphologyOperator,
        /// Radius in x.
        radius_x: f32,
        /// Radius in y.
        radius_y: f32,
    },
    /// `feTile`.
    Tile {
        /// Input.
        input: Input,
    },
    /// `feImage` referencing an element: rendered like `use`, offset to the subregion
    /// origin (as browsers do).
    ImageElement {
        /// The element, in the user space of the filtered element.
        root: Group,
    },
    /// `feImage` referencing an image: fitted into the subregion.
    Image {
        /// The image (its `view_rect` is replaced by the subregion).
        image: Box<Image>,
    },
    /// An unsupported primitive: produces transparent black.
    Unsupported,
}

impl PrimitiveKind {
    /// The inputs the primitive reads.
    #[must_use]
    pub fn inputs(&self) -> Vec<&Input> {
        match self {
            Self::GaussianBlur { input, .. }
            | Self::Offset { input, .. }
            | Self::ColorMatrix { input, .. }
            | Self::DropShadow { input, .. }
            | Self::ComponentTransfer { input, .. }
            | Self::Morphology { input, .. }
            | Self::Tile { input } => vec![input],
            Self::Composite { input1, input2, .. } | Self::Blend { input1, input2, .. } => {
                vec![input1, input2]
            }
            Self::Merge { inputs } => inputs.iter().collect(),
            Self::Flood { .. }
            | Self::ImageElement { .. }
            | Self::Image { .. }
            | Self::Unsupported => Vec::new(),
        }
    }
}

/// A filter primitive.
#[derive(Debug, Clone)]
pub struct Primitive {
    /// The subregion `x` (primitive units), `None` for the default.
    pub x: Option<f32>,
    /// The subregion `y`.
    pub y: Option<f32>,
    /// The subregion width.
    pub width: Option<f32>,
    /// The subregion height.
    pub height: Option<f32>,
    /// `color-interpolation-filters`.
    pub color_space: ColorSpace,
    /// The result name.
    pub result: String,
    /// The operation.
    pub kind: PrimitiveKind,
}
