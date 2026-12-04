# bmux_plugin_ui

Declarative UI for bmux plugins. A plugin implements `PluginUi` (a `view` of its
state and an `update` for its messages); the runtime publishes only what changed,
routes input to the element it lands on, has the host paint hover, press and focus
styles and tooltips, and makes every piece of text copyable.

```rust
use bmux_plugin::RenderStyle;
use bmux_plugin_ui::{Effects, Element, PluginUi, ViewCx};

struct Counter(u32);

#[derive(Clone)]
enum Msg {
    Increment,
}

impl PluginUi for Counter {
    type Msg = Msg;

    fn view(&self, _cx: &ViewCx) -> Element<Msg> {
        Element::text(format!(" clicked {} times ", self.0), RenderStyle::new())
            .on_click(Msg::Increment)
    }

    fn update(&mut self, msg: Msg, _fx: &mut Effects) {
        match msg {
            Msg::Increment => self.0 += 1,
        }
    }
}
```

`MountedUi::mount` shows a UI in an attach client's presentation (in process);
`PublishedUi` publishes it from a plugin outside the attach client; `UiRuntime`
returns the change sets to publish for any other transport. The author guide is
[`docs/plugin-ui.md`](../../docs/plugin-ui.md).
