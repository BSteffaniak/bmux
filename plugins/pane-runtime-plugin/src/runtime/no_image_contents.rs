//! `attach-image-contents-v1` in a build whose panes keep no images.

use super::PaneRuntimeHost;
use crate::handlers::attach_state::AnchoredHistoryImagesArgs;
use bmux_pane_runtime_plugin_api::attach_captured_images_v1::CapturedImages;
use bmux_pane_runtime_plugin_api::attach_image_contents_v1::{
    ContentError, ContentPart, PaneImageDeltas,
};
use bmux_pane_runtime_plugin_api::attach_runtime_state::AttachStateError;
use bmux_plugin_sdk::definition::ActivationCapabilities;
use bmux_session_models::{ClientId, SessionId};
use switchy_uuid::Uuid;

#[derive(Clone, Default)]
pub(crate) struct ImageContents(());

impl ImageContents {
    pub(crate) fn take_ports(&mut self, _capabilities: &ActivationCapabilities) {}

    pub(crate) fn forget_client(&self, _client: ClientId) {}
}

pub(crate) fn deltas(
    _host: &PaneRuntimeHost,
    _session_id: SessionId,
    _pane_ids: &[Uuid],
    _since_sequences: &[u64],
    _client: ClientId,
) -> Result<PaneImageDeltas, AttachStateError> {
    Ok(PaneImageDeltas {
        epoch: Uuid::nil(),
        deltas: Vec::new(),
    })
}

pub(crate) fn captured(
    _host: &PaneRuntimeHost,
    _request: &AnchoredHistoryImagesArgs,
    _client: ClientId,
) -> Result<CapturedImages, AttachStateError> {
    Ok(CapturedImages {
        epoch: Uuid::nil(),
        images: Vec::new(),
    })
}

pub(crate) fn part(
    _host: &PaneRuntimeHost,
    _content: (SessionId, Uuid, u64),
    _offset: u64,
    _max_bytes: u32,
    _client: ClientId,
) -> Result<ContentPart, ContentError> {
    Err(ContentError::Gone)
}
