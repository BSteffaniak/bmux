//! The images of a session's panes for attached clients, their bytes apart from their placement
//! (`attach-image-contents-v1`).

use super::{
    CapturedPinGrid, PaneRuntimeHost, RESPONSE_OUTPUT_BUDGET, SessionRuntimeError,
    SessionRuntimeManager, anchored_pin, anchored_top, position_in_window,
};
use crate::handlers::attach_state::AnchoredHistoryImagesArgs;
use bmux_attach_image_protocol::CompressionId;
use bmux_image::content_cache::{ContentCache, ContentEncoding, ContentId};
use bmux_image::{ImageBytes, ImageProtocol as Protocol, PaneImage as RegistryImage};
use bmux_ipc::compression_policy::negotiated_payload_codec;
use bmux_pane_runtime_plugin_api::attach_captured_images_v1::{CapturedImage, CapturedImages};
use bmux_pane_runtime_plugin_api::attach_image_contents_v1::{
    ContentCompression, ContentError, ContentPart, ImageContent, ImageProtocol, PaneImage,
    PaneImageDelta, PaneImageDeltas,
};
use bmux_pane_runtime_plugin_api::attach_runtime_state::AttachStateError;
use bmux_plugin::connection_capabilities::CapabilitiesPort;
use bmux_plugin_sdk::definition::ActivationCapabilities;
use bmux_session_models::{ClientId, SessionId};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use switchy_thread::sync::atomic::Ordering;
use switchy_thread::sync::{Mutex, MutexGuard};
use switchy_uuid::Uuid;

/// Bytes the cache holds, raw and compressed together.
const CACHE_BYTES: usize = 32 << 20;

/// How long the cache keeps what no pane and no capture has any more: a program that redraws its
/// picture, or a client that attaches again, then finds it as it was sent before.
const CACHE_GRACE: Duration = Duration::from_secs(30);

/// The most bytes one part carries. A reply of a plugin in a library of its own is JSON, up to
/// 4 characters a byte, and holds 1 MiB at most.
pub(crate) const MAX_PART_BYTES: usize = 240 << 10;

/// The contents this activation gives its clients.
#[derive(Clone, Default)]
pub(crate) struct ImageContents {
    /// What the host negotiated with its clients, when it offered that.
    capabilities: Option<CapabilitiesPort>,
    shared: Arc<Shared>,
}

struct Shared {
    epoch: Uuid,
    cache: ContentCache,
    /// [`CACHE_GRACE`], but in tests.
    grace: Duration,
    /// The contents each client was last told of. It may ask for these, and for those of the
    /// captures it holds.
    announced: Mutex<BTreeMap<ClientId, Announced>>,
}

struct Announced {
    session_id: SessionId,
    contents: BTreeSet<ContentId>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            epoch: crate::ids::new_uuid(),
            cache: ContentCache::new(CACHE_BYTES),
            grace: CACHE_GRACE,
            announced: Mutex::default(),
        }
    }
}

impl ImageContents {
    pub(crate) fn take_ports(&mut self, capabilities: &ActivationCapabilities) {
        self.capabilities = CapabilitiesPort::for_activation(capabilities);
    }

    #[cfg(all(test, feature = "image-compression"))]
    pub(crate) fn set_capabilities(
        &mut self,
        lookup: bmux_plugin::connection_capabilities::CapabilitiesLookup,
    ) {
        self.capabilities = Some(CapabilitiesPort::local(lookup));
    }

    /// The codec for contents both this end and `client` have.
    fn payload_codec(&self, client: ClientId) -> CompressionId {
        let held = self
            .capabilities
            .as_ref()
            .and_then(|port| port.capabilities(client.0));
        held.map_or(CompressionId::None, |held| negotiated_payload_codec(&held))
    }

    fn announced(&self) -> MutexGuard<'_, BTreeMap<ClientId, Announced>> {
        self.shared
            .announced
            .lock()
            .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner)
    }

    /// The id of `raw`, whose bytes the cache keeps from now on: until [`CACHE_GRACE`] after the
    /// last pane or capture with them. Then one task wakes to drop them; none waits meanwhile.
    fn intern(&self, raw: &ImageBytes) -> ContentId {
        let cache = &self.shared.cache;
        if let Some(runtime) = bmux_plugin_sdk::rt::RuntimeContext::capture() {
            let (shared, grace) = (Arc::downgrade(&self.shared), self.shared.grace);
            cache.when_unused(move || {
                let shared = shared.clone();
                drop(super::spawn_on(&runtime, async move {
                    let mut wait = Some(grace);
                    while let Some(left) = wait {
                        bmux_plugin_sdk::rt::time::sleep(left).await;
                        let now = switchy_time::instant_now();
                        wait = shared
                            .upgrade()
                            .and_then(|shared| shared.cache.drop_unused(now, grace));
                    }
                }));
            });
        }
        cache.intern(raw)
    }

    #[cfg(test)]
    pub(crate) fn with_grace(grace: Duration) -> Self {
        let shared = Arc::new(Shared {
            grace,
            ..Shared::default()
        });
        Self {
            shared,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub(crate) fn kept_bytes(&self) -> usize {
        self.shared.cache.cost()
    }

    pub(crate) fn forget_client(&self, client: ClientId) {
        self.announced().remove(&client);
    }
}

enum Refused {
    NoRuntime,
    NoSession,
    NotAttached,
}

/// Run `read` on the manager, for a client attached to `session_id`.
fn with_attached<T>(
    host: &PaneRuntimeHost,
    session_id: SessionId,
    client: ClientId,
    read: impl FnOnce(&SessionRuntimeManager) -> T,
) -> Result<T, Refused> {
    let handle = host.pane_padding_handle().ok_or(Refused::NoRuntime)?;
    let manager = handle.0.lock().map_err(|_| Refused::NoRuntime)?;
    let runtime = manager
        .runtimes
        .get(&session_id)
        .ok_or(Refused::NoSession)?;
    if !runtime.attached_clients.contains(&client) {
        return Err(Refused::NotAttached);
    }
    Ok(read(&manager))
}

/// What changed in the images of `pane_ids` since the sequences the client names.
pub(crate) fn deltas(
    host: &PaneRuntimeHost,
    session_id: SessionId,
    pane_ids: &[Uuid],
    since_sequences: &[u64],
    client: ClientId,
) -> Result<PaneImageDeltas, AttachStateError> {
    let panes = with_attached(host, session_id, client, |manager| {
        manager.pane_data_refs_for_images(session_id, pane_ids)
    })
    .map_err(|refused| match refused {
        Refused::NotAttached => AttachStateError::NotAttached,
        Refused::NoSession => AttachStateError::SessionNotFound,
        Refused::NoRuntime => AttachStateError::Failed {
            reason: "the pane runtime is not running".to_owned(),
        },
    })?;
    let contents = &host.image_contents;
    let mut announced = BTreeSet::new();
    let mut deltas = Vec::with_capacity(panes.len());
    for (index, pane_id) in pane_ids.iter().enumerate() {
        let Some(pane) = panes.iter().find(|pane| pane.pane_id == *pane_id) else {
            continue;
        };
        pane.image_dirty.store(false, Ordering::SeqCst);
        let since = since_sequences.get(index).copied().unwrap_or(0);
        // Only pointers to the images' bytes are taken under the lock the pane's output needs.
        let Ok(delta) = pane.image_registry.lock().map(|it| it.delta_since(since)) else {
            continue;
        };
        deltas.push(PaneImageDelta {
            pane_id: *pane_id,
            added: delta
                .added
                .iter()
                .map(|image| {
                    let raw = image.payload.raw.clone().unwrap_or_default();
                    let id = contents.intern(&raw);
                    announced.insert(id);
                    placed(image, id, &raw)
                })
                .collect(),
            removed: delta.removed,
            sequence: delta.sequence,
        });
    }
    contents.announced().insert(
        client,
        Announced {
            session_id,
            contents: announced,
        },
    );
    Ok(PaneImageDeltas {
        epoch: contents.shared.epoch,
        deltas,
    })
}

fn placed(image: &RegistryImage, id: ContentId, raw: &ImageBytes) -> PaneImage {
    PaneImage {
        id: image.id,
        protocol: match image.protocol {
            Protocol::Sixel => ImageProtocol::Sixel,
            Protocol::KittyGraphics => ImageProtocol::KittyGraphics,
            Protocol::ITerm2 => ImageProtocol::Iterm2,
        },
        content: ImageContent {
            id: id.0,
            length: raw.len() as u64,
            checksum: raw.checksum(),
        },
        position_row: image.position.row,
        position_col: image.position.col,
        cell_rows: image.cell_size.rows,
        cell_cols: image.cell_size.cols,
        pixel_width: image.pixel_size.width,
        pixel_height: image.pixel_size.height,
    }
}

/// Where the images of a frozen window are, and what their bytes are called.
pub(crate) fn captured(
    host: &PaneRuntimeHost,
    request: &AnchoredHistoryImagesArgs,
    client: ClientId,
) -> Result<CapturedImages, AttachStateError> {
    let failed = |reason: String| AttachStateError::Failed { reason };
    let pin = anchored_pin(host, request, client).map_err(|error| failed(error.to_string()))?;
    let mut budget = RESPONSE_OUTPUT_BUDGET;
    let top =
        anchored_top(&pin, request, &mut budget).map_err(|error| failed(error.to_string()))?;
    let snapshot = pin
        .images
        .as_ref()
        .ok_or_else(|| failed(SessionRuntimeError::NotFound.to_string()))?;
    let contents = &host.image_contents;
    let images = snapshot
        .placed_in_window(request.width, request.rows, |row, column| {
            position_in_window(&pin, (request.width, top), (row, column), &mut budget)
        })
        .map_err(|error| failed(error.to_string()))?
        .into_iter()
        .map(|(image, hidden_rows)| {
            let raw = image.payload.raw.clone().unwrap_or_default();
            CapturedImage {
                image: placed(&image, contents.intern(&raw), &raw),
                hidden_rows,
            }
        })
        .collect();
    Ok(CapturedImages {
        epoch: contents.shared.epoch,
        images,
    })
}

/// Up to `max_bytes` from `offset` of the content of this session, epoch and id.
pub(crate) fn part(
    host: &PaneRuntimeHost,
    (session_id, epoch, id): (SessionId, Uuid, u64),
    offset: u64,
    max_bytes: u32,
    client: ClientId,
) -> Result<ContentPart, ContentError> {
    let id = ContentId(id);
    let level = with_attached(host, session_id, client, |manager| {
        manager.image_settings.compression_level
    })
    .map_err(|refused| match refused {
        Refused::NotAttached => ContentError::NotAttached,
        Refused::NoSession => ContentError::SessionNotFound,
        Refused::NoRuntime => ContentError::Failed {
            reason: "the pane runtime is not running".to_owned(),
        },
    })?;
    let contents = &host.image_contents;
    let known = contents
        .announced()
        .get(&client)
        .is_some_and(|told| told.session_id == session_id && told.contents.contains(&id));
    let captured = || captured_content(host, session_id, client, id);
    if epoch != contents.shared.epoch || !(known || captured().is_some()) {
        return Err(ContentError::Gone);
    }
    let compressed = match contents.payload_codec(client) {
        CompressionId::None => None,
        CompressionId::Lz4 => Some(ContentEncoding::Lz4),
        CompressionId::Zstd => Some(ContentEncoding::Zstd(level)),
    };
    let shown = || shown_content(host, session_id, client, id).or_else(captured);
    let content = compressed
        .and_then(|encoding| {
            // What the cache cannot keep would be compressed again for every part.
            let supply = || shown().filter(|raw| raw.len() <= CACHE_BYTES);
            contents.shared.cache.get(id, encoding, supply)
        })
        .or_else(|| contents.shared.cache.get(id, ContentEncoding::Raw, shown))
        .ok_or(ContentError::Gone)?;
    let bytes = &content.bytes;
    let start = usize::try_from(offset).map_or(bytes.len(), |it| it.min(bytes.len()));
    let length = usize::try_from(max_bytes)
        .unwrap_or(MAX_PART_BYTES)
        .clamp(1, MAX_PART_BYTES)
        .min(bytes.len() - start);
    Ok(ContentPart {
        compression: match content.compression {
            CompressionId::None => ContentCompression::None,
            CompressionId::Lz4 => ContentCompression::Lz4,
            CompressionId::Zstd => ContentCompression::Zstd,
        },
        sent_length: bytes.len() as u64,
        data: bytes[start..start + length].to_vec(),
    })
}

/// The bytes of content `id`, if a pane of the session still shows it.
fn shown_content(
    host: &PaneRuntimeHost,
    session_id: SessionId,
    client: ClientId,
    id: ContentId,
) -> Option<ImageBytes> {
    let panes = with_attached(host, session_id, client, |manager| {
        let panes = manager.runtimes.get(&session_id)?.panes.keys().copied();
        Some(manager.pane_data_refs_for_images(session_id, &panes.collect::<Vec<_>>()))
    })
    .ok()??;
    panes.iter().find_map(|pane| {
        let registry = pane.image_registry.lock().ok()?;
        let mut shown = registry
            .images()
            .iter()
            .filter_map(|it| it.payload.raw.as_ref());
        shown.find(|raw| raw.content_id() == Some(id)).cloned()
    })
}

/// The bytes of content `id`, if a capture `client` holds in the session has them.
fn captured_content(
    host: &PaneRuntimeHost,
    session_id: SessionId,
    client: ClientId,
    id: ContentId,
) -> Option<ImageBytes> {
    let pins: Vec<Arc<CapturedPinGrid>> = with_attached(host, session_id, client, |manager| {
        let runtime = manager.runtimes.get(&session_id)?;
        let held = runtime.scrollback_pins.iter();
        let held = held.filter(|((holder, _), _)| *holder == client);
        Some(held.map(|(_, pin)| Arc::clone(&pin.grid)).collect())
    })
    .ok()??;
    pins.iter().find_map(|pin| {
        let mut contents = pin.images.as_ref()?.contents();
        contents.find(|raw| raw.content_id() == Some(id)).cloned()
    })
}
