//! Stock elements built from the primitives: what most plugin UIs need, with
//! the interaction the host already paints.

use bmux_plugin::{BorderGlyphs, ExtensionRect, RenderOp, RenderStyle};
use bmux_presentation_scene::StateStyle;

use crate::element::{Element, Insets, Length};

/// How a [`menu`] looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuStyle {
    /// The border.
    pub frame: RenderStyle,
    /// An item, and the space around the items.
    pub item: RenderStyle,
    /// The focused item, and an item under the pointer (painted by the host).
    pub focused: RenderStyle,
}

/// What a key does in a menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKey {
    Up,
    Down,
    First,
    Last,
    Activate,
    Cancel,
}

impl MenuKey {
    /// The menu meaning of a key, as the host names keys.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        Some(match key {
            "up" | "k" | "shift+tab" | "backtab" => Self::Up,
            "down" | "j" | "tab" => Self::Down,
            "home" | "pageup" => Self::First,
            "end" | "pagedown" => Self::Last,
            "enter" | "space" | " " => Self::Activate,
            "esc" | "escape" | "q" => Self::Cancel,
            _ => return None,
        })
    }

    /// The item focused after this key, from `focused` among `len` items.
    /// Moving wraps around.
    #[must_use]
    pub const fn step(self, focused: usize, len: usize) -> usize {
        if len == 0 {
            return 0;
        }
        match self {
            Self::Up => (focused + len - 1) % len,
            Self::Down => (focused + 1) % len,
            Self::First => 0,
            Self::Last => len - 1,
            Self::Activate | Self::Cancel => focused,
        }
    }
}

/// A bordered list of `items`, `width` cells wide, the `focused` one marked.
///
/// Releasing a press on an item sends `activate(index)` (a press dragged off
/// it does nothing); the host highlights the item under the pointer. Regions
/// are named `{id}.{index}`.
pub fn menu<Msg: Clone>(
    id: &str,
    items: &[String],
    focused: usize,
    width: u16,
    style: MenuStyle,
    activate: impl Fn(usize) -> Msg,
) -> Element<Msg> {
    let height = u16::try_from(items.len().saturating_add(2)).unwrap_or(u16::MAX);
    let rows = items
        .iter()
        .enumerate()
        .map(|(index, label)| {
            let (marker, row_style) = if index == focused {
                ("> ", style.focused)
            } else {
                ("  ", style.item)
            };
            Element::text(format!("{marker}{label}"), row_style)
                .key(index.to_string())
                .width(Length::Fill)
                .background(row_style)
                .id(format!("{id}.{index}"))
                .on_activate(activate(index))
                .hover(StateStyle::swap(style.item, style.focused))
        })
        .collect();
    Element::stack(vec![
        Element::canvas(vec![
            RenderOp::ClearRect {
                rect: ExtensionRect::new(0, 0, width, height),
                style: style.item,
            },
            RenderOp::border(
                ExtensionRect::new(0, 0, width, height),
                BorderGlyphs::rounded(),
                style.frame,
            ),
        ]),
        Element::column(rows).padding(Insets::uniform(1)),
    ])
    .width(Length::Cells(width))
    .height(Length::Cells(height))
}
