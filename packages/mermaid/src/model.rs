//! Semantic vocabulary without coordinates.
//!
//! Shared by the typed ASTs, the [`crate::graph`] model, themes and (with the `layout`
//! feature) scenes: graph direction, node shapes, line kinds, arrowheads, roles and task
//! states.

/// Rank direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Direction {
    /// Top to bottom (`TB` / `TD`).
    #[default]
    TopBottom,
    /// Bottom to top (`BT`).
    BottomTop,
    /// Left to right (`LR`).
    LeftRight,
    /// Right to left (`RL`).
    RightLeft,
}

impl Direction {
    /// Parse `TB`, `TD`, `BT`, `LR`, `RL` (and `>`, `<`, `^`, `v`).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        Some(match text.trim() {
            "TB" | "TD" | "v" => Self::TopBottom,
            "BT" | "^" => Self::BottomTop,
            "LR" | ">" => Self::LeftRight,
            "RL" | "<" => Self::RightLeft,
            _ => return None,
        })
    }

    /// Whether ranks run horizontally.
    #[must_use]
    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::LeftRight | Self::RightLeft)
    }
}

/// Node outlines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum NodeShape {
    /// `[text]`, `rect`, `proc`.
    #[default]
    Rect,
    /// `(text)`, `rounded`, `event`.
    RoundRect,
    /// `([text])`, `stadium`, `pill`, `terminal`.
    Stadium,
    /// `[[text]]`, `subproc`, `fr-rect`.
    Subroutine,
    /// `[(text)]`, `cyl`, `db`, `database`.
    Cylinder,
    /// `h-cyl`, `das`: horizontal cylinder (direct access storage).
    HorizontalCylinder,
    /// `lin-cyl`, `disk`: lined cylinder.
    LinedCylinder,
    /// `((text))`, `circle`.
    Circle,
    /// `(((text)))`, `dbl-circ`.
    DoubleCircle,
    /// `{text}`, `diam`, `decision`.
    Diamond,
    /// `{{text}}`, `hex`, `prepare`.
    Hexagon,
    /// `[/text/]`, `lean-r`, `in-out`.
    LeanRight,
    /// `[\text\]`, `lean-l`, `out-in`.
    LeanLeft,
    /// `[/text\]`, `trap-b`, `priority`.
    Trapezoid,
    /// `[\text/]`, `trap-t`, `manual`.
    TrapezoidTop,
    /// `>text]`, `odd`.
    Asymmetric,
    /// `doc`, `document`.
    Document,
    /// `lin-doc`.
    LinedDocument,
    /// `docs`, `st-doc`: stacked documents.
    MultiDocument,
    /// `tag-doc`.
    TaggedDocument,
    /// `notch-rect`, `card`.
    Card,
    /// `lin-rect`, `lined-proc`.
    LinedRect,
    /// `div-rect`, `div-proc`.
    DividedRect,
    /// `st-rect`, `procs`, `processes`.
    StackedRect,
    /// `tag-rect`, `tag-proc`.
    TaggedRect,
    /// `win-pane`, `internal-storage`.
    WindowPane,
    /// `sl-rect`, `manual-input`.
    SlopedRect,
    /// `bow-rect`, `stored-data`.
    BowTieRect,
    /// `curv-trap`, `display`.
    Display,
    /// `delay`, `half-rounded-rect`.
    Delay,
    /// `flag`, `paper-tape`.
    Flag,
    /// `notch-pent`, `loop-limit`.
    LoopLimit,
    /// `tri`, `extract`.
    Triangle,
    /// `flip-tri`, `manual-file`.
    FlippedTriangle,
    /// `hourglass`, `collate`.
    Hourglass,
    /// `bolt`, `com-link`.
    Bolt,
    /// `cloud`.
    Cloud,
    /// `bang`.
    Bang,
    /// `brace`, `comment`: left curly brace.
    BraceLeft,
    /// `brace-r`.
    BraceRight,
    /// `braces`.
    Braces,
    /// `sm-circ`, `start`: small filled circle.
    SmallCircle,
    /// `fr-circ`, `stop`: framed (bullseye) circle.
    FramedCircle,
    /// `f-circ`, `junction`: filled circle.
    FilledCircle,
    /// `cross-circ`, `summary`.
    CrossCircle,
    /// `fork`, `join`: a thick bar.
    ForkBar,
    /// `text`: no outline.
    Text,
    /// A folded-corner note (sequence / state notes).
    Note,
}

impl NodeShape {
    /// Parse a v11 `@{ shape: ... }` name (short names and aliases).
    #[must_use]
    pub fn from_v11_name(name: &str) -> Option<Self> {
        Some(match name.trim() {
            "rect" | "proc" | "process" | "rectangle" | "square" => Self::Rect,
            "rounded" | "event" => Self::RoundRect,
            "stadium" | "pill" | "terminal" => Self::Stadium,
            "subproc" | "fr-rect" | "subprocess" | "subroutine" | "framed-rectangle" => {
                Self::Subroutine
            }
            "cyl" | "db" | "database" | "cylinder" => Self::Cylinder,
            "h-cyl" | "das" | "horizontal-cylinder" => Self::HorizontalCylinder,
            "lin-cyl" | "disk" | "lined-cylinder" => Self::LinedCylinder,
            "circle" | "circ" => Self::Circle,
            "dbl-circ" | "double-circle" => Self::DoubleCircle,
            "diam" | "decision" | "diamond" | "question" => Self::Diamond,
            "hex" | "hexagon" | "prepare" => Self::Hexagon,
            "lean-r" | "lean-right" | "in-out" => Self::LeanRight,
            "lean-l" | "lean-left" | "out-in" => Self::LeanLeft,
            "trap-b" | "priority" | "trapezoid-bottom" | "trapezoid" => Self::Trapezoid,
            "trap-t" | "manual" | "trapezoid-top" | "inv-trapezoid" => Self::TrapezoidTop,
            "odd" => Self::Asymmetric,
            "doc" | "document" => Self::Document,
            "lin-doc" | "lined-document" => Self::LinedDocument,
            "docs" | "documents" | "st-doc" | "stacked-document" => Self::MultiDocument,
            "tag-doc" | "tagged-document" => Self::TaggedDocument,
            "notch-rect" | "card" | "notched-rectangle" => Self::Card,
            "lin-rect" | "lined-rectangle" | "lin-proc" | "lined-process" | "shaded-process" => {
                Self::LinedRect
            }
            "div-rect" | "div-proc" | "divided-rectangle" | "divided-process" => Self::DividedRect,
            "st-rect" | "procs" | "processes" | "stacked-rectangle" => Self::StackedRect,
            "tag-rect" | "tag-proc" | "tagged-rectangle" | "tagged-process" => Self::TaggedRect,
            "win-pane" | "internal-storage" | "window-pane" => Self::WindowPane,
            "sl-rect" | "manual-input" | "sloped-rectangle" => Self::SlopedRect,
            "bow-rect" | "stored-data" | "bow-tie-rectangle" => Self::BowTieRect,
            "curv-trap" | "display" | "curved-trapezoid" => Self::Display,
            "delay" | "half-rounded-rectangle" => Self::Delay,
            "flag" | "paper-tape" => Self::Flag,
            "notch-pent" | "loop-limit" | "notched-pentagon" => Self::LoopLimit,
            "tri" | "extract" | "triangle" => Self::Triangle,
            "flip-tri" | "manual-file" | "flipped-triangle" => Self::FlippedTriangle,
            "hourglass" | "collate" => Self::Hourglass,
            "bolt" | "com-link" | "lightning-bolt" => Self::Bolt,
            "cloud" => Self::Cloud,
            "bang" => Self::Bang,
            "brace" | "comment" | "brace-l" => Self::BraceLeft,
            "brace-r" => Self::BraceRight,
            "braces" => Self::Braces,
            "sm-circ" | "start" | "small-circle" => Self::SmallCircle,
            "fr-circ" | "stop" | "framed-circle" => Self::FramedCircle,
            "f-circ" | "junction" | "filled-circle" => Self::FilledCircle,
            "cross-circ" | "summary" | "crossed-circle" => Self::CrossCircle,
            "fork" | "join" => Self::ForkBar,
            "text" => Self::Text,
            _ => return None,
        })
    }

    /// Whether the outline is round (circle-like).
    #[must_use]
    pub const fn is_round(self) -> bool {
        matches!(
            self,
            Self::Circle
                | Self::DoubleCircle
                | Self::SmallCircle
                | Self::FramedCircle
                | Self::FilledCircle
                | Self::CrossCircle
        )
    }
}

/// Edge line styles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum LineKind {
    /// Solid.
    #[default]
    Solid,
    /// Dotted / dashed (`-.-`, sequence `-->>`).
    Dotted,
    /// Thick (`===`).
    Thick,
    /// Not drawn (`~~~`).
    Invisible,
}

/// Edge end decorations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Marker {
    /// Nothing.
    #[default]
    None,
    /// Filled triangle arrowhead.
    Arrow,
    /// Open "V" arrowhead (sequence async, class association).
    OpenArrow,
    /// Circle (`--o`).
    Circle,
    /// Cross (`--x`).
    Cross,
    /// Hollow triangle (class inheritance / realization).
    Triangle,
    /// Filled diamond (composition).
    Diamond,
    /// Hollow diamond (aggregation).
    DiamondOpen,
    /// Lollipop interface (class `()--`).
    Lollipop,
    /// ER: zero or one (`|o` / `o|`).
    ZeroOrOne,
    /// ER: exactly one (`||`).
    ExactlyOne,
    /// ER: zero or more (`}o` / `o{`).
    ZeroOrMore,
    /// ER: one or more (`}|` / `|{`).
    OneOrMore,
    /// Half arrowhead, top barb (sequence `-|\`).
    HalfArrowTop,
    /// Half arrowhead, bottom barb (sequence `-|/`).
    HalfArrowBottom,
}

/// Semantic roles; themes map them to colours.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Role {
    /// A graph node.
    #[default]
    Node,
    /// A subgraph / composite cluster.
    Cluster,
    /// An edge.
    Edge,
    /// An edge label.
    EdgeLabel,
    /// A note.
    Note,
    /// A sequence actor / participant box.
    Actor,
    /// A sequence lifeline.
    Lifeline,
    /// A sequence activation bar.
    Activation,
    /// A loop / alt / opt frame.
    Frame,
    /// A frame's label tab.
    FrameLabel,
    /// An autonumber badge.
    SequenceNumber,
    /// A diagram title.
    Title,
    /// Ordinary text.
    Text,
    /// Secondary text (axis ticks, descriptions).
    MutedText,
    /// Grid lines.
    Grid,
    /// Axis lines.
    Axis,
    /// A start / end state or terminal marker.
    Terminal,
    /// A filled shape in a palette series (pie slices, gantt sections, branches).
    Series(u8),
    /// A background band for a palette series (gantt sections, quadrants).
    SeriesBackground(u8),
    /// A gantt task bar in a state.
    Task(TaskState),
    /// A highlighted marker line (gantt "today").
    Highlight,
}

/// Gantt task state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum TaskState {
    /// Not started.
    #[default]
    Normal,
    /// `active`.
    Active,
    /// `done`.
    Done,
    /// `crit`.
    Critical,
    /// `crit` and `active`.
    CriticalActive,
    /// `crit` and `done`.
    CriticalDone,
}
