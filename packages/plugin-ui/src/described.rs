//! UIs described as data.
//!
//! A plugin that does not link this crate (one
//! written in Python, say) describes its view as a [`Node`] tree, and an
//! attach client runs it as a [`DescribedUi`] — laid out, painted, diffed and
//! hit-tested by the same runtime as every Rust UI. The element set is this
//! crate's; a description only names elements, so a language's SDK builds
//! nodes and handles the [`DescribedInput`] that comes back, nothing more.
//!
//! The plugin publishes [`Description`]s on its `<plugin id>/ui` stream
//! ([`ui_description_kind`]); handlers fire as [`DescribedInput`] frames on
//! `<plugin id>/ui/input`, and a client that starts following asks for the
//! description on `<plugin id>/ui/resync`.

use bmux_plugin::layout::PluginLayoutRequest;
use bmux_plugin::{AttachInputModifiers, EmbedSource, RenderStyle, RenderTextSpan};
use serde::{Deserialize, Serialize};

use crate::element::{Element, Insets, Length};
use crate::runtime::{Effects, PluginUi, ViewCx};

/// The stream a plugin publishes its described UI on.
#[must_use]
pub fn ui_description_kind(plugin_id: &str) -> String {
    format!("{plugin_id}/ui")
}

/// A whole described UI: where it goes and what it shows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Description {
    /// The space the UI asks for; its surface is placed in that layout.
    pub layout: PluginLayoutRequest,
    pub root: Node,
    /// Keys no focused element takes are sent as [`DescribedInput::Key`]
    /// without an element.
    #[serde(default)]
    pub keys: bool,
}

/// One element of a described view: [`Element`]'s constructors and builders
/// as data. `id` names it to its handlers; an element with handlers needs
/// one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub kind: NodeKind,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub width: Option<Size>,
    #[serde(default)]
    pub height: Option<Size>,
    #[serde(default)]
    pub padding: Option<Padding>,
    #[serde(default)]
    pub background: Option<RenderStyle>,
    /// A click sends [`DescribedInput::Click`].
    #[serde(default)]
    pub click: bool,
    /// The element takes keyboard focus on a click; keys pressed while it
    /// has it send [`DescribedInput::Key`].
    #[serde(default)]
    pub keys: bool,
    /// Wheel steps over it send [`DescribedInput::Scroll`].
    #[serde(default)]
    pub scroll: bool,
}

/// What an element is ([`Element`]'s constructors).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum NodeKind {
    Empty,
    Text {
        text: String,
        style: RenderStyle,
    },
    Spans(Vec<RenderTextSpan>),
    Row(Vec<Node>),
    Column(Vec<Node>),
    Stack(Vec<Node>),
    /// Live content: [`Element::embed`] or [`Element::terminal`].
    Embed {
        content: switchy_uuid::Uuid,
        #[serde(default)]
        interactive: bool,
        #[serde(default)]
        source: EmbedSource,
    },
}

/// A size along one axis ([`Length`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Size {
    Cells(u16),
    Fill,
}

/// Space inside an element's edges ([`Insets`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Padding {
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
    pub left: u16,
}

/// A handler of a described element firing, sent back to its plugin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DescribedInput {
    Click {
        id: String,
    },
    /// `id` is the focused element's, or none for a UI-wide key
    /// ([`Description::keys`]).
    Key {
        id: Option<String>,
        key: String,
    },
    Scroll {
        id: String,
        delta: i16,
    },
    /// Embedded content was laid out at a new size: whoever runs it sizes it
    /// to match.
    EmbedResized {
        content: switchy_uuid::Uuid,
        width: u16,
        height: u16,
    },
}

/// Where a [`DescribedUi`] sends its handler firings.
pub type FiredSink = std::sync::Arc<dyn Fn(DescribedInput) + Send + Sync>;

/// A described UI, run as any [`PluginUi`]: its messages are the handler
/// firings, sent to its sink (or kept until taken) for the host to send to
/// the plugin.
#[derive(Default)]
pub struct DescribedUi {
    description: Option<Description>,
    sink: Option<FiredSink>,
    fired: Vec<DescribedInput>,
}

impl std::fmt::Debug for DescribedUi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DescribedUi")
            .field("description", &self.description)
            .field("fired", &self.fired)
            .finish_non_exhaustive()
    }
}

impl DescribedUi {
    /// A UI whose handler firings go to `sink`.
    #[must_use]
    pub fn with_sink(sink: FiredSink) -> Self {
        Self {
            sink: Some(sink),
            ..Self::default()
        }
    }

    /// Show `description` from now on; whether it differs from the last.
    pub fn describe(&mut self, description: Description) -> bool {
        if self.description.as_ref() == Some(&description) {
            return false;
        }
        self.description = Some(description);
        true
    }

    /// The handler firings since the last take, in order.
    pub fn take_fired(&mut self) -> Vec<DescribedInput> {
        std::mem::take(&mut self.fired)
    }
}

impl PluginUi for DescribedUi {
    type Msg = DescribedInput;

    fn view(&self, _cx: &ViewCx) -> Element<DescribedInput> {
        self.description
            .as_ref()
            .map_or_else(Element::empty, |description| element(&description.root))
    }

    fn update(&mut self, msg: DescribedInput, _fx: &mut Effects) {
        match &self.sink {
            Some(sink) => sink(msg),
            None => self.fired.push(msg),
        }
    }

    fn key(&self, key: &str, _: AttachInputModifiers, _: bool) -> Option<DescribedInput> {
        self.description
            .as_ref()
            .filter(|description| description.keys)
            .map(|_| DescribedInput::Key {
                id: None,
                key: key.to_owned(),
            })
    }

    fn embed_resized(
        &self,
        content: switchy_uuid::Uuid,
        width: u16,
        height: u16,
    ) -> Option<DescribedInput> {
        Some(DescribedInput::EmbedResized {
            content,
            width,
            height,
        })
    }

    fn visible(&self) -> bool {
        self.description.is_some()
    }

    fn layout(&self, _cx: &ViewCx) -> Option<PluginLayoutRequest> {
        self.description
            .as_ref()
            .map(|description| description.layout.clone())
    }
}

/// The element `node` describes.
#[must_use]
pub fn element(node: &Node) -> Element<DescribedInput> {
    let children = |nodes: &[Node]| nodes.iter().map(element).collect::<Vec<_>>();
    let mut element = match &node.kind {
        NodeKind::Empty => Element::empty(),
        NodeKind::Text { text, style } => Element::text(text.clone(), *style),
        NodeKind::Spans(spans) => Element::spans(spans.clone()),
        NodeKind::Row(nodes) => Element::row(children(nodes)),
        NodeKind::Column(nodes) => Element::column(children(nodes)),
        NodeKind::Stack(nodes) => Element::stack(children(nodes)),
        NodeKind::Embed {
            content,
            interactive,
            source,
        } => {
            let embed = match source {
                EmbedSource::Pane => Element::embed(*content),
                EmbedSource::Output => Element::terminal(*content),
            };
            if *interactive {
                embed.interactive()
            } else {
                embed
            }
        }
    };
    let length = |size: Option<Size>| match size {
        None => Length::Auto,
        Some(Size::Cells(cells)) => Length::Cells(cells),
        Some(Size::Fill) => Length::Fill,
    };
    element = element
        .width(length(node.width))
        .height(length(node.height));
    if let Some(padding) = node.padding {
        element = element.padding(Insets {
            top: padding.top,
            right: padding.right,
            bottom: padding.bottom,
            left: padding.left,
        });
    }
    if let Some(background) = node.background {
        element = element.background(background);
    }
    let Some(id) = node.id.clone() else {
        return element;
    };
    element = element.id(id.clone()).key(id.clone());
    if node.click {
        element = element.on_click(DescribedInput::Click { id: id.clone() });
    }
    if node.keys {
        let id = id.clone();
        element = element.focusable().on_key(move |key| {
            Some(DescribedInput::Key {
                id: Some(id.clone()),
                key: key.to_owned(),
            })
        });
    }
    if node.scroll {
        element = element.on_scroll(move |delta| DescribedInput::Scroll {
            id: id.clone(),
            delta,
        });
    }
    element
}
