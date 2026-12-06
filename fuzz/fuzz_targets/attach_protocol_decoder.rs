//! Attach layout and image types in the encodings production decodes them
//! from: JSON scenes and image deltas from the pane runtime, and stable-codec
//! pane layout trees from cluster logical tabs.
#![no_main]

use bmux_attach_image_protocol::AttachPaneImageDelta;
use bmux_attach_layout_protocol::{AttachScene, PaneLayoutNode};
use libfuzzer_sys::fuzz_target;

fn json_round_trip<T>(data: &[u8])
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    if let Ok(value) = serde_json::from_slice::<T>(data) {
        let encoded = serde_json::to_vec(&value).expect("decoded value re-encodes");
        assert_eq!(serde_json::from_slice::<T>(&encoded).ok(), Some(value));
    }
}

fuzz_target!(|data: &[u8]| {
    json_round_trip::<AttachScene>(data);
    json_round_trip::<Vec<AttachPaneImageDelta>>(data);
    if let Ok(layout) = bmux_codec::from_bytes::<PaneLayoutNode>(data) {
        let encoded = bmux_codec::to_vec(&layout).expect("decoded layout re-encodes");
        assert_eq!(
            bmux_codec::from_bytes::<PaneLayoutNode>(&encoded).ok(),
            Some(layout)
        );
    }
});
