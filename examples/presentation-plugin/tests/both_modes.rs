//! The presentation example's input path, in both packaging modes.
//!
//! Input on the published panel reaches the plugin as `handle-input` on its
//! provider of the `@provider-scoped` attach input contract, under the
//! capability its world names: the test calls it through the generated client
//! at that capability, as an attach client does, bundled and as a dynamic
//! library.

use bmux_attach_input_protocol::attach_input;
use bmux_example_presentation_plugin::declaration::capabilities::PRESENTATION_INPUT;
use bmux_plugin::{AttachInputEvent, AttachInputResult, AttachInputTarget, ExtensionRect};
use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};

fn press(region: &str) -> AttachInputEvent {
    AttachInputEvent {
        event_kind: "pointer".into(),
        phase: "down".into(),
        button: Some("left".into()),
        target: Some(AttachInputTarget {
            surface: "panel".into(),
            region: region.into(),
            revision: 0,
            key: None,
        }),
        ..AttachInputEvent::default()
    }
}

async fn input(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_example_presentation_plugin::plugin_crate())
        .await?;
    // The endpoint the published presentation names for its input.
    let endpoint = bmux_example_presentation_plugin::presentation()
        .input
        .expect("the panel takes input");
    assert_eq!(
        endpoint,
        bmux_attach_input_protocol::endpoint(PRESENTATION_INPUT.as_str())
    );
    let panel = attach_input::v1::Client::remote(host.services(), PRESENTATION_INPUT);

    // A click on the button is the UI's.
    let clicked = AttachInputResult::from(panel.handle_input((&press("button")).into()).await?);
    assert!(clicked.consumed, "{mode:?}: the button takes the click");

    // The space an attach client allocates the panel is accepted.
    let allocation = AttachInputEvent::of(bmux_plugin::AttachInput::Allocation(
        ExtensionRect::new(62, 0, 18, 24),
    ));
    panel.handle_input((&allocation).into()).await?;

    // The provider is reachable only at the capability the world names.
    let other = attach_input::v1::Client::remote(
        host.services(),
        bmux_plugin_sdk::CapabilityId::from_static("example.other.input"),
    );
    assert!(
        other.handle_input((&press("button")).into()).await.is_err(),
        "{mode:?}: no provider at another capability"
    );
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_panel_takes_input_through_the_generated_contract() {
    both_modes(input).await.unwrap();
}
