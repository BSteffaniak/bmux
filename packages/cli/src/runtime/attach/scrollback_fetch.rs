//! One bounded history read at a time, independent of the input loop.
use bmux_attach_pipeline::{CapturedHistoryAnchor, PaneScrollbackWindow, ScrollbackPin};
use bmux_pane_runtime_plugin_api::attach_image_contents_v1::ImageContent;
use switchy_uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    Oldest,
    Newest,
    /// A place in the capture, `below` rows above the bottom of the view.
    Row {
        line: u32,
        column: usize,
        below: usize,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub boundary: Option<Boundary>,
    pub session: Uuid,
    pub pane: Uuid,
    pub pin: Option<ScrollbackPin>,
    pub offset: usize,
    pub width: usize,
    pub rows: usize,
    pub total: Option<u64>,
    pub anchor: Option<CapturedHistoryAnchor>,
    pub delta: isize,
}

impl Request {
    /// Whether both show the same rows of one capture.
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    pub(super) fn same_window(&self, other: &Self) -> bool {
        self.session == other.session
            && self.pane == other.pane
            && self.pin == other.pin
            && (self.offset, self.width, self.rows) == (other.offset, other.width, other.rows)
    }

    pub(super) fn projection(self) -> (usize, Option<CapturedHistoryAnchor>, isize) {
        match self.boundary {
            Some(Boundary::Oldest) => (
                self.width,
                self.pin
                    .and_then(|pin| pin.capture)
                    .map(|capture| CapturedHistoryAnchor {
                        capture_id: capture.identity,
                        line_index: 0,
                        column: 0,
                    }),
                0,
            ),
            Some(Boundary::Newest) => (self.width, None, 0),
            Some(Boundary::Row {
                line,
                column,
                below,
            }) => (
                self.width,
                self.pin
                    .and_then(|pin| pin.capture)
                    .map(|capture| CapturedHistoryAnchor {
                        capture_id: capture.identity,
                        line_index: line,
                        column,
                    }),
                -isize::try_from(below).unwrap_or(isize::MAX),
            ),
            None => (self.width, self.anchor, self.delta),
        }
    }

    fn live_window_request(self) -> crate::pane_runtime_client::PaneGridWindowRequest {
        crate::pane_runtime_client::PaneGridWindowRequest {
            pane_id: self.pane,
            // A boundary names its end of history, not an offset: the oldest row is
            // the server's to find (it clamps to its deepest offset), so jumping to
            // the top works before this view has learned how deep history is.
            scrollback_offset: match self.boundary {
                Some(Boundary::Newest) => 0,
                Some(Boundary::Oldest) => usize::MAX,
                Some(Boundary::Row { .. }) | None => self.offset,
            },
            rows: self.rows,
            // Following either end is deliberately unanchored. Applying growth
            // from a historical window would land behind new output.
            anchor_total_scrolled_rows: if self.boundary.is_some() {
                None
            } else {
                self.total
            },
            pin_id: self.pin.map(|pin| pin.pin_id),
        }
    }

    pub(super) fn neighbors(self, window: &PaneScrollbackWindow) -> Vec<Self> {
        if self.pin.is_none() || self.rows == 0 {
            return Vec::new();
        }
        let Some(anchor) = window.row_anchors.last().copied() else {
            return Vec::new();
        };
        let mut requests = Vec::with_capacity(2);
        for offset in [
            window
                .scrollback_offset
                .saturating_add(self.rows)
                .min(window.max_scrollback_offset),
            window.scrollback_offset.saturating_sub(self.rows),
        ] {
            if offset == window.scrollback_offset {
                continue;
            }
            let distance =
                isize::try_from(offset.abs_diff(window.scrollback_offset)).unwrap_or(isize::MAX);
            requests.push(Self {
                boundary: None,
                offset,
                anchor: Some(anchor),
                delta: if offset > window.scrollback_offset {
                    distance
                } else {
                    -distance
                },
                ..self
            });
        }
        requests
    }

    /// Bound queued work by both screens and distance, closest first. This is
    /// speculative capture hydration, never an alternate navigation authority.
    pub(super) fn warm_range(self, window: &PaneScrollbackWindow) -> Vec<Self> {
        let mut requests = self.neighbors(window);
        let Some(anchor) = window.row_anchors.last().copied() else {
            return requests;
        };
        if self.pin.is_none() || self.rows == 0 {
            return requests;
        }
        for screens in 2_usize..=16 {
            let distance = self.rows.saturating_mul(screens);
            if distance > 2048 {
                break;
            }
            for offset in [
                window
                    .scrollback_offset
                    .saturating_add(distance)
                    .min(window.max_scrollback_offset),
                window.scrollback_offset.saturating_sub(distance),
            ] {
                if offset == window.scrollback_offset
                    || requests.iter().any(|request| request.offset == offset)
                {
                    continue;
                }
                let delta = isize::try_from(offset.abs_diff(window.scrollback_offset))
                    .unwrap_or(isize::MAX);
                requests.push(Self {
                    boundary: None,
                    offset,
                    anchor: Some(anchor),
                    delta: if offset > window.scrollback_offset {
                        delta
                    } else {
                        -delta
                    },
                    ..self
                });
            }
        }
        requests
    }

    /// Navigation may supersede presentation without invalidating immutable
    /// content. Mutable live windows cannot use this admission shortcut.
    pub(super) fn reusable_capture(
        self,
        session: Uuid,
        pin: Option<ScrollbackPin>,
        geometry: Option<(usize, usize)>,
    ) -> bool {
        self.pin.is_some()
            && self.session == session
            && self.pin == pin
            && geometry == Some((self.width, self.rows))
    }
}

pub enum FetchError {
    Unavailable,
    Failed(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => f.write_str("capture viewport unavailable"),
            Self::Failed(error) => f.write_str(error),
        }
    }
}
impl std::fmt::Debug for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}
impl std::error::Error for FetchError {}
impl From<String> for FetchError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}
impl From<&str> for FetchError {
    fn from(error: &str) -> Self {
        Self::Failed(error.into())
    }
}

/// Shown when a frozen window lacks images that will not come.
pub const HISTORY_IMAGES_MISSING: &str = "images in this part of the history could not be loaded";

/// A history window, and what it lacks.
pub struct Loaded {
    pub window: PaneScrollbackWindow,
    /// Why its images are missing if they could not be fetched.
    pub images_failed: Option<String>,
    /// The images whose bytes are not at hand.
    pub missing: Option<MissingImages>,
}

/// Images' bytes to fetch: these of the server's `epoch`.
// Without an image feature no window lacks images, and nothing fetches them.
#[cfg_attr(
    not(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    )),
    allow(dead_code)
)]
#[derive(Debug)]
pub struct MissingImages {
    pub epoch: Uuid,
    pub contents: Vec<ImageContent>,
}

impl Loaded {
    /// Whether the window has all of its images.
    pub const fn complete(&self) -> bool {
        self.images_failed.is_none() && self.missing.is_none()
    }
}

impl From<PaneScrollbackWindow> for Loaded {
    fn from(window: PaneScrollbackWindow) -> Self {
        Self {
            window,
            images_failed: None,
            missing: None,
        }
    }
}

pub(super) enum Outcome {
    Ready(Box<Loaded>),
    Unavailable,
    Failed(String),
}

pub(super) struct Fetch {
    pub prefetch: bool,
    pub request: Request,
    pub task: switchy_async::task::JoinHandle<Outcome>,
}

impl Drop for Fetch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(super) async fn fetch(
    client: bmux_plugin::AsyncServiceClient,
    request: Request,
    cache: std::sync::Arc<
        switchy_async::sync::Mutex<crate::pane_runtime_client::CapturedHistoryCache>,
    >,
) -> Outcome {
    let mut client = client.with_backpressure();
    match load(&mut client, request, cache).await {
        Ok(loaded) => Outcome::Ready(Box::new(loaded)),
        Err(FetchError::Unavailable) => Outcome::Unavailable,
        Err(FetchError::Failed(error)) => Outcome::Failed(error),
    }
}

/// The window for `request`; images that could not be fetched are left out of it.
#[cfg(test)]
pub async fn fetch_with_client(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    request: Request,
    cache: std::sync::Arc<
        switchy_async::sync::Mutex<crate::pane_runtime_client::CapturedHistoryCache>,
    >,
) -> Result<PaneScrollbackWindow, FetchError> {
    load(client, request, cache)
        .await
        .map(|loaded| loaded.window)
}

/// The window for `request`, and whether its images are missing.
pub async fn load(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    request: Request,
    cache: std::sync::Arc<
        switchy_async::sync::Mutex<crate::pane_runtime_client::CapturedHistoryCache>,
    >,
) -> Result<Loaded, FetchError> {
    let original = {
        let mut resident = cache.lock().await;
        if let Some(pin) = request.pin {
            let offset = if request.boundary == Some(Boundary::Newest) {
                0
            } else {
                request.offset
            };
            // Serve coherent resident text and images before cloning worker
            // state. A read-only hit needs neither transport nor publication.
            if let Some(window) = resident.resident_window(
                (request.session, request.pane, pin),
                offset,
                request.rows,
                request.projection(),
            ) {
                return Ok(window.into());
            }
        }
        resident.clone()
    };
    let mut working = original.clone();
    let result = fetch_owned(client, request, &mut working).await;
    if result.is_ok() {
        let mut resident = cache.lock().await;
        resident.publish_if_current(&original, working);
    }
    result
}

async fn fetch_owned(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    request: Request,
    cache: &mut crate::pane_runtime_client::CapturedHistoryCache,
) -> Result<Loaded, FetchError> {
    if let Some(pin) = request.pin {
        return fetch_captured(client, request, pin, cache).await;
    }
    fetch_live(client, request).await.map(Loaded::from)
}

async fn fetch_captured(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    request: Request,
    pin: ScrollbackPin,
    cache: &mut crate::pane_runtime_client::CapturedHistoryCache,
) -> Result<Loaded, FetchError> {
    let offset = if request.boundary == Some(Boundary::Newest) {
        0
    } else {
        request.offset
    };
    // Resolve the exact viewport. Speculative ranges have different boundary
    // semantics and must not clamp the user's navigation target.
    let result = crate::pane_runtime_client::captured_history_window_cached(
        client,
        (request.session, request.pane, pin),
        offset,
        request.rows,
        request.projection(),
        cache,
    )
    .await;
    match result {
        Ok(crate::pane_runtime_client::CapturedWindowOutcome::Window(mut window)) => {
            if let Some(origin) = window.row_anchors.last() {
                cache.prepare_resident_index(request.width, origin.line_index);
            }
            if let Some(images) = cache.cached_images(request.width, &window.row_anchors) {
                window.images = images;
                return Ok((*window).into());
            }
            let origin = *window.row_anchors.first().ok_or("missing capture origin")?;
            // The text is complete: images that cannot be had must not keep it from the reader.
            let mut loaded = Loaded::from(*window);
            match captured_images(client, request, pin, origin, &loaded.window, cache).await {
                Ok((images, missing)) => {
                    let window = &mut loaded.window;
                    window.images = images;
                    if missing.is_none() {
                        cache.retain_images(request.width, &window.row_anchors, &window.images);
                    }
                    loaded.missing = missing;
                }
                Err(error) => {
                    switchy_log::warn!(pane = %request.pane, %error, "history images not shown");
                    loaded.images_failed = Some(error);
                }
            }
            Ok(loaded)
        }
        // Never degrade a capture-bound request to a text-only live
        // snapshot, losing its graphics and logical source identity.
        Ok(crate::pane_runtime_client::CapturedWindowOutcome::Unavailable) => {
            Err(FetchError::Unavailable)
        }
        Err(error) => {
            // Failed assembly cannot publish a partial capture index.
            *cache = crate::pane_runtime_client::CapturedHistoryCache::default();
            Err(FetchError::Failed(error.to_string()))
        }
    }
}

/// The images of a captured `window`, which starts at `origin`, as far as they are at hand.
#[cfg_attr(
    not(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    )),
    allow(
        unused_variables,
        reason = "images are held only with an image protocol"
    )
)]
async fn captured_images(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    request: Request,
    pin: ScrollbackPin,
    origin: CapturedHistoryAnchor,
    window: &PaneScrollbackWindow,
    cache: &crate::pane_runtime_client::CapturedHistoryCache,
) -> Result<Images, String> {
    #[cfg(any(
        feature = "image-sixel",
        feature = "image-kitty",
        feature = "image-iterm2"
    ))]
    if let Some(held) = cache.held_images().cloned() {
        let named =
            bmux_pane_runtime_plugin_api::attach_captured_images_v1::client::captured_images(
                client,
                request.session,
                request.pane,
                pin.pin_id,
                origin.capture_id,
                u16::try_from(request.width).map_err(|error| error.to_string())?,
                origin.line_index,
                u32::try_from(origin.column).map_err(|error| error.to_string())?,
                u16::try_from(window.rows.len()).map_err(|error| error.to_string())?,
            )
            .await;
        match named {
            Ok(Ok(named)) => return at_hand(named, held, request.width, window.rows.len()).await,
            Ok(Err(error)) => return Err(format!("{error:?}")),
            // An older server sends them whole, if they fit.
            Err(error) if error.is_service_absent() => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    let images = whole_images(client, request, pin, origin, window).await?;
    Ok((images, None))
}

/// The images at hand, and what is missing of the others.
type Images = (
    Vec<bmux_attach_image_protocol::AttachPaneImage>,
    Option<MissingImages>,
);

/// The images of `named` whose bytes are `held`, cut to the window, and the others' names.
#[cfg(any(
    feature = "image-sixel",
    feature = "image-kitty",
    feature = "image-iterm2"
))]
async fn at_hand(
    named: bmux_pane_runtime_plugin_api::attach_captured_images_v1::CapturedImages,
    held: super::held_images::HeldImages,
    width: usize,
    rows: usize,
) -> Result<Images, String> {
    let mut contents = std::collections::BTreeMap::new();
    let mut whole = Vec::new();
    let mut to_cut = Vec::new();
    let ids = named.images.iter().map(|named| named.image.content.id);
    let at_hand = held.lock().get_all(named.epoch, ids);
    let stack: Vec<_> = named.images.iter().map(|named| named.image.id).collect();
    for (named, bytes) in named.images.into_iter().zip(at_hand) {
        let image = named.image;
        let Some(bytes) = bytes else {
            contents.insert(image.content.id, image.content);
            continue;
        };
        let right = usize::from(image.position_col) + usize::from(image.cell_cols);
        let bottom = usize::from(image.position_row) + usize::from(image.cell_rows);
        let placed = super::image_fetch::placed(&image, bytes);
        if named.hidden_rows == 0 && right <= width && bottom <= rows {
            whole.push(placed);
        } else {
            to_cut.push((placed, named.hidden_rows));
        }
    }
    if !to_cut.is_empty() {
        let width = u16::try_from(width).map_err(|error| error.to_string())?;
        let rows = u16::try_from(rows).map_err(|error| error.to_string())?;
        // Decodes and encodes them: not on a thread that serves the attachment.
        let cut = switchy_async::task::spawn_blocking(move || {
            let images = to_cut
                .iter()
                .map(|(image, hidden)| (bmux_image::PaneImage::from(image), *hidden))
                .collect();
            bmux_image::ImageRegistry::cut_to_window(images, width, rows).map(|images| {
                let images = images.iter();
                images
                    .map(bmux_attach_image_protocol::AttachPaneImage::from)
                    .collect::<Vec<_>>()
            })
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
        whole.extend(cut);
        super::image_fetch::sort_as(&mut whole, &stack);
    }
    let mut contents: Vec<_> = contents.into_values().collect();
    // What takes least shows first.
    contents.sort_by_key(|content| content.length);
    let missing = (!contents.is_empty()).then_some(MissingImages {
        epoch: named.epoch,
        contents,
    });
    Ok((whole, missing))
}

/// The images of a captured `window`, their bytes in one answer.
async fn whole_images(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    request: Request,
    pin: ScrollbackPin,
    origin: CapturedHistoryAnchor,
    window: &PaneScrollbackWindow,
) -> Result<Vec<bmux_attach_image_protocol::AttachPaneImage>, String> {
    let reply =
        bmux_pane_runtime_plugin_api::attach_runtime_state::client::attach_history_images_v3(
            client,
            request.session,
            request.pane,
            pin.pin_id,
            origin.capture_id,
            u16::try_from(request.width).map_err(|error| error.to_string())?,
            origin.line_index,
            u32::try_from(origin.column).map_err(|error| error.to_string())?,
            u16::try_from(window.rows.len()).map_err(|error| error.to_string())?,
        )
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:?}"))?;
    if reply.capture_id != origin.capture_id || reply.encoded.len() > 8 * 1024 * 1024 {
        return Err("invalid historical image response".into());
    }
    serde_json::from_slice(&reply.encoded).map_err(|error| error.to_string())
}

async fn fetch_live(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    request: Request,
) -> Result<PaneScrollbackWindow, FetchError> {
    live_window(client, request.session, request.live_window_request())
        .await
        .map(|live| live.window)
}

/// Rows of a pane's live history, and the screen they belong to.
pub(super) struct LiveWindow {
    pub window: PaneScrollbackWindow,
    /// The pane shows its alternate screen, which has no history.
    pub alternate: bool,
}

pub(super) async fn live_window(
    client: &mut impl bmux_plugin_sdk::TypedDispatchClient,
    session: Uuid,
    request: crate::pane_runtime_client::PaneGridWindowRequest,
) -> Result<LiveWindow, FetchError> {
    let windows = crate::pane_runtime_client::attach_pane_grid_window_state_streaming(
        client,
        session,
        vec![request],
    )
    .await
    .map_err(|error| error.to_string())?;
    let window = windows
        .into_iter()
        .find(|window| window.pane_id == request.pane_id)
        .ok_or("history window missing")?;
    let decoded: bmux_terminal_grid::GridSnapshot =
        serde_json::from_slice(&window.encoded).map_err(|error| error.to_string())?;
    let grid = bmux_terminal_grid::TerminalGrid::from_snapshot(
        &decoded,
        bmux_terminal_grid::GridLimits::default(),
    )
    .map_err(|error| error.to_string())?;
    Ok(LiveWindow {
        window: PaneScrollbackWindow {
            screen_rows: usize::from(decoded.height),
            images: Vec::new(),
            projection_width: usize::from(decoded.width),
            row_places: decoded.row_places.map_or_default(|places| {
                places
                    .into_iter()
                    .map(|(line, column)| bmux_terminal_grid::SearchPlace {
                        line,
                        column: column as usize,
                    })
                    .collect()
            }),
            row_anchors: Vec::new(),
            palette: grid.palette().clone(),
            scrollback_offset: window.scrollback_offset,
            max_scrollback_offset: window.max_scrollback_offset,
            total_scrolled_rows: window.total_scrolled_rows,
            rows: grid.display_rows(0, decoded.rows.len()),
        },
        alternate: decoded.mode != "main",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_newest_does_not_reapply_historical_anchor_growth() {
        let request = Request {
            boundary: Some(Boundary::Newest),
            session: Uuid::new_v4(),
            pane: Uuid::new_v4(),
            pin: None,
            offset: 40,
            width: 80,
            rows: 24,
            total: Some(100),
            anchor: None,
            delta: 0,
        };
        let newest = request.live_window_request();
        assert_eq!(newest.scrollback_offset, 0);
        assert_eq!(newest.anchor_total_scrolled_rows, None);
        let relative = Request {
            boundary: None,
            ..request
        }
        .live_window_request();
        assert_eq!(relative.scrollback_offset, 40);
        assert_eq!(relative.anchor_total_scrolled_rows, Some(100));
    }

    #[test]
    fn live_oldest_asks_for_the_deepest_row_not_the_requested_offset() {
        // Before the first window arrives the view knows no history depth, so the
        // requested offset is 0: the live tail. The boundary must still reach the top.
        let oldest = Request {
            boundary: Some(Boundary::Oldest),
            session: Uuid::new_v4(),
            pane: Uuid::new_v4(),
            pin: None,
            offset: 0,
            width: 80,
            rows: 24,
            total: Some(100),
            anchor: None,
            delta: 0,
        }
        .live_window_request();
        assert_eq!(oldest.scrollback_offset, usize::MAX);
        assert_eq!(oldest.anchor_total_scrolled_rows, None);
    }

    #[test]
    fn prefetch_is_bounded_bidirectional_and_capture_only() {
        let request = Request {
            boundary: None,
            session: Uuid::new_v4(),
            pane: Uuid::new_v4(),
            pin: Some(ScrollbackPin {
                capture: None,
                pin_id: 1,
                total_scrolled_rows: 100,
                max_scrollback_offset: 100,
                stream_end: 0,
                created_epoch_secs: 0,
            }),
            offset: 40,
            width: 80,
            rows: 20,
            total: None,
            anchor: None,
            delta: 0,
        };
        let window = PaneScrollbackWindow {
            screen_rows: 0,
            images: Vec::new(),
            projection_width: 80,
            row_places: Vec::new(),
            row_anchors: vec![CapturedHistoryAnchor {
                capture_id: Uuid::new_v4(),
                line_index: 50,
                column: 0,
            }],
            palette: bmux_terminal_grid::StylePalette::default(),
            scrollback_offset: 40,
            max_scrollback_offset: 100,
            total_scrolled_rows: 100,
            rows: Vec::new(),
        };
        let neighbors = request.neighbors(&window);
        assert_eq!(neighbors.len(), 2);
        assert_eq!((neighbors[0].offset, neighbors[0].delta), (60, 20));
        assert_eq!((neighbors[1].offset, neighbors[1].delta), (20, -20));
        let warm = request.warm_range(&window);
        assert!(warm.len() <= 32);
        assert_eq!(warm[0].offset, 60);
        assert!(warm.iter().all(|item| item.offset <= 100));
        let distinct = warm
            .iter()
            .map(|item| item.offset)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(distinct.len(), warm.len());
        assert_eq!(Request { rows: 0, ..request }.warm_range(&window), []);
        let unpinned = Request {
            pin: None,
            ..request
        };
        assert_eq!(unpinned.neighbors(&window), []);
    }

    #[test]
    fn superseded_navigation_reuses_only_the_same_immutable_capture() {
        let pin = ScrollbackPin {
            capture: None,
            pin_id: 1,
            total_scrolled_rows: 100,
            max_scrollback_offset: 100,
            stream_end: 100,
            created_epoch_secs: 0,
        };
        let request = Request {
            boundary: None,
            session: Uuid::new_v4(),
            pane: Uuid::new_v4(),
            pin: Some(pin),
            offset: 10,
            width: 80,
            rows: 24,
            total: None,
            anchor: None,
            delta: 0,
        };
        assert!(request.reusable_capture(request.session, Some(pin), Some((80, 24))));
        let moved = Request {
            offset: 30,
            ..request
        };
        assert!(moved.reusable_capture(request.session, Some(pin), Some((80, 24))));
        assert!(!request.reusable_capture(Uuid::new_v4(), Some(pin), Some((80, 24))));
        assert!(!request.reusable_capture(request.session, None, Some((80, 24))));
        assert!(!request.reusable_capture(
            request.session,
            Some(ScrollbackPin { pin_id: 2, ..pin }),
            Some((80, 24))
        ));
        assert!(!request.reusable_capture(request.session, Some(pin), Some((40, 24))));
        assert!(
            !Request {
                pin: None,
                ..request
            }
            .reusable_capture(request.session, None, Some((80, 24)))
        );
    }

    /// Images cut to the window lie where the server put them among the whole ones.
    #[cfg(feature = "image-kitty")]
    #[switchy_async::test]
    async fn cut_images_keep_their_place_among_whole_ones() {
        use bmux_pane_runtime_plugin_api::attach_captured_images_v1::{
            CapturedImage, CapturedImages,
        };
        use bmux_pane_runtime_plugin_api::attach_image_contents_v1::{
            ImageContent, ImageProtocol, PaneImage,
        };
        let png = bmux_raster::encode_png(8, 32, 4, &[9; 8 * 32 * 4]).unwrap();
        let epoch = Uuid::from_u128(7);
        let held = super::super::held_images::HeldImages::default();
        held.lock().enter(epoch);
        held.lock().insert(1, &png.clone().into());
        let image = |(id, hidden_rows)| CapturedImage {
            image: PaneImage {
                id,
                protocol: ImageProtocol::KittyGraphics,
                content: ImageContent {
                    id: 1,
                    length: png.len() as u64,
                    checksum: 0,
                },
                position_row: 0,
                position_col: 0,
                cell_rows: 2,
                cell_cols: 1,
                pixel_width: 8,
                pixel_height: 32,
            },
            hidden_rows,
        };
        let images = [(8, 0), (6, 1), (7, 0), (2, 1)].map(image).to_vec();
        let named = CapturedImages { epoch, images };
        let (images, missing) = at_hand(named, held, 80, 10).await.unwrap();
        assert!(missing.is_none());
        let ids: Vec<_> = images.iter().map(|image| image.id).collect();
        assert_eq!(ids, [8, 6, 7, 2]);
    }

    #[switchy_async::test]
    async fn unavailable_capture_never_falls_back_to_text_only_snapshot() {
        let (sender, mut receiver) = switchy_async::sync::mpsc::channel(1);
        let client = bmux_plugin::AsyncServiceClient::bind(1, sender).unwrap();
        let request = Request {
            boundary: None,
            session: Uuid::new_v4(),
            pane: Uuid::new_v4(),
            pin: Some(ScrollbackPin {
                capture: None,
                pin_id: 1,
                total_scrolled_rows: 100,
                max_scrollback_offset: 100,
                stream_end: 100,
                created_epoch_secs: 0,
            }),
            offset: 10,
            width: 80,
            rows: 20,
            total: Some(100),
            anchor: None,
            delta: 0,
        };
        let cache = std::sync::Arc::new(switchy_async::sync::Mutex::new(
            crate::pane_runtime_client::CapturedHistoryCache::default(),
        ));
        let original = cache.lock().await.clone();
        let charge = original.retained_charge();
        let result = switchy_async::time::timeout(
            std::time::Duration::from_secs(1),
            fetch(client, request, cache.clone()),
        )
        .await
        .expect("must reject without attempting legacy service");
        assert!(matches!(result, Outcome::Unavailable));
        assert!(receiver.try_recv().is_err());
        let mut resident = cache.lock().await;
        assert_eq!(resident.retained_charge(), charge);
        assert!(!resident.matches_capture((request.session, request.pane, request.pin.unwrap())));
        assert!(resident.publish_if_current(&original, original.clone()));
        drop(resident);
    }

    #[switchy_async::test]
    async fn slow_history_service_does_not_block_the_caller_and_drop_cancels() {
        let (sender, mut receiver) = switchy_async::sync::mpsc::channel(1);
        let client = bmux_plugin::AsyncServiceClient::bind(1, sender).unwrap();
        let request = Request {
            boundary: None,
            session: Uuid::new_v4(),
            pane: Uuid::new_v4(),
            pin: None,
            offset: 10,
            width: 80,
            rows: 20,
            total: Some(100),
            anchor: None,
            delta: 0,
        };
        let cache = std::sync::Arc::new(switchy_async::sync::Mutex::new(
            crate::pane_runtime_client::CapturedHistoryCache::default(),
        ));
        let request = Request {
            boundary: None,
            pin: Some(ScrollbackPin {
                capture: Some(bmux_attach_pipeline::ScrollbackCapture {
                    identity: Uuid::new_v4(),
                    lines: 50,
                    truncated: false,
                    width: 80,
                    height: 24,
                }),
                pin_id: 1,
                total_scrolled_rows: 50,
                max_scrollback_offset: 50,
                stream_end: 0,
                created_epoch_secs: 0,
            }),
            ..request
        };
        let original = cache.lock().await.clone();
        let charge = original.retained_charge();
        let fetch = Fetch {
            prefetch: false,
            request,
            task: switchy_async::task::spawn(fetch(client, request, cache.clone())),
        };
        let held_request = receiver.recv().await.unwrap();
        assert!(
            cache.try_lock().is_ok(),
            "resident content must remain readable during history IPC"
        );
        assert!(!fetch.task.is_finished());
        drop(fetch);
        switchy_async::task::yield_now().await;
        assert!(held_request.is_cancelled());
        let mut resident = cache.lock().await;
        assert_eq!(resident.retained_charge(), charge);
        assert!(!resident.matches_capture((request.session, request.pane, request.pin.unwrap())));
        // Publication against the original snapshot succeeds only if cancellation
        // left both source identity and publication revision unchanged.
        assert!(resident.publish_if_current(&original, original.clone()));
        drop(resident);
    }
}
