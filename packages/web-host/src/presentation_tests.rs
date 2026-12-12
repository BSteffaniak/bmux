use super::*;
use crate::viewport::Viewport;
use crate::{ViewportMode, snapshot_feed};
use bmux_tui::{damage::Damage, geometry::Rect, presentation::PresentationState};

fn frame(generation: &str, revision: u64, cols: u16) -> BrowserFrame {
    let state = PresentationState::new(Rect::new(0, 0, cols, 2));
    let prepared = state.prepare(Damage::Full, |_| {}).unwrap();
    BrowserFrame::from_prepared_in_generation(generation, revision, &prepared).unwrap()
}

#[test]
fn rejection_preserves_feed_generation_and_recovery_revision() {
    let small = frame("initial", 1, 4);
    let size = bmux_web_renderer::wire::encode_binary_with_resources(&small)
        .unwrap()
        .len();
    let (feed_writer, feed) = snapshot_feed(size).unwrap();
    let (viewport, _requests) = Viewport::new(ViewportMode::Resizable);
    let viewport = Arc::new(viewport);
    let control = ViewControl::new(Arc::clone(&viewport));
    let mut publisher = BrowserPublisher::new(feed_writer, control);
    assert_eq!(publisher.publish_frame(small).unwrap(), 1);
    assert!(
        publisher
            .publish_frame(frame("replacement", 2, 80))
            .is_err()
    );
    assert_eq!(feed.receiver.borrow().as_ref().unwrap().revision, 1);
    assert_eq!(publisher.previous.as_ref().unwrap().generation(), "initial");
    assert_eq!(publisher.revision, 1);
    let status: serde_json::Value = serde_json::from_slice(&viewport.claim(None).unwrap()).unwrap();
    assert_eq!(status["generation"], "initial");
    assert!(
        status["presentation_status"]
            .as_str()
            .unwrap()
            .contains("browser")
    );
    assert!(status["presentation_status"].as_str().unwrap().len() <= 1024);
    assert_eq!(publisher.publish_frame(frame("recover", 3, 4)).unwrap(), 2);
    let status: serde_json::Value = serde_json::from_slice(&viewport.claim(None).unwrap()).unwrap();
    assert!(status["presentation_status"].is_null());
    assert_eq!(feed.receiver.borrow().as_ref().unwrap().revision, 2);
    assert_eq!(publisher.previous.as_ref().unwrap().generation(), "recover");
    viewport.close();
    assert!(publisher.publish_frame(frame("closed", 4, 4)).is_err());
    assert_eq!(feed.receiver.borrow().as_ref().unwrap().revision, 2);
    assert_eq!(publisher.revision, 2);
}

#[test]
fn optional_delta_admission_failure_repairs_with_full_and_resources_are_atomic() {
    let (feed_writer, feed) = snapshot_feed(128).unwrap();
    let (viewport, _requests) = Viewport::new(ViewportMode::Resizable);
    let viewport = Arc::new(viewport);
    let publisher = BrowserPublisher::new(feed_writer, ViewControl::new(Arc::clone(&viewport)));
    let full = BinaryPresentation {
        snapshot: Arc::from([1_u8]),
        delta: None,
    };
    publisher
        .publish_encoded(
            "initial",
            1,
            None,
            full.clone(),
            (None, None),
            BTreeMap::new(),
        )
        .unwrap();
    let invalid_delta = BinaryPresentation {
        snapshot: Arc::from([2_u8]),
        delta: Some((99, Arc::from([3_u8]))),
    };
    publisher
        .publish_encoded(
            "repaired",
            2,
            None,
            invalid_delta,
            (None, None),
            BTreeMap::new(),
        )
        .unwrap();
    assert!(
        feed.receiver
            .borrow()
            .as_ref()
            .unwrap()
            .binary
            .as_ref()
            .unwrap()
            .delta
            .is_none()
    );
    let bytes = Arc::<[u8]>::from([4_u8, 5]);
    let id = switchy_digest::sha256_hex(&bytes);
    let resources = BTreeMap::from([(
        id.clone(),
        Resource {
            bytes: Arc::clone(&bytes),
            mime_type: "application/octet-stream".into(),
        },
    )]);
    publisher
        .publish_encoded("resource", 3, None, full.clone(), (None, None), resources)
        .unwrap();
    let invalid = BTreeMap::from([(
        id.clone(),
        Resource {
            bytes: Arc::from([6_u8]),
            mime_type: "application/octet-stream".into(),
        },
    )]);
    assert!(
        publisher
            .publish_encoded("rejected", 4, None, full, (None, None), invalid)
            .is_err()
    );
    let current = feed.receiver.borrow();
    assert_eq!(current.as_ref().unwrap().revision, 3);
    assert_eq!(current.as_ref().unwrap().resources[&id].bytes, bytes);
    let info: serde_json::Value = serde_json::from_slice(&viewport.claim(None).unwrap()).unwrap();
    assert_eq!(info["generation"], "resource");
    drop(current);
    assert!(
        publisher
            .publish_encoded(
                "",
                4,
                None,
                BinaryPresentation {
                    snapshot: Arc::from([1_u8]),
                    delta: None,
                },
                (None, None),
                BTreeMap::new()
            )
            .is_err()
    );
    assert_eq!(feed.receiver.borrow().as_ref().unwrap().revision, 3);
    drop(feed);
    assert!(
        publisher
            .publish_encoded(
                "disconnected",
                4,
                None,
                BinaryPresentation {
                    snapshot: Arc::from([1_u8]),
                    delta: None,
                },
                (None, None),
                BTreeMap::new()
            )
            .is_err()
    );
    let info: serde_json::Value = serde_json::from_slice(&viewport.claim(None).unwrap()).unwrap();
    assert_eq!(info["generation"], "resource");
}

#[test]
fn prepared_entry_point_keeps_explicit_caller_identity() {
    let (feed_writer, feed) = snapshot_feed(crate::Limits::default().max_snapshot_bytes).unwrap();
    let (viewport, _requests) = Viewport::new(ViewportMode::Observer);
    let mut publisher = BrowserPublisher::new(feed_writer, ViewControl::new(Arc::new(viewport)));
    let state = PresentationState::new(Rect::new(0, 0, 4, 2));
    let prepared = state.prepare(Damage::Full, |_| {}).unwrap();
    assert_eq!(
        publisher.publish_prepared("caller", 42, &prepared).unwrap(),
        1
    );
    let committed = publisher.previous.as_ref().unwrap();
    assert_eq!(committed.generation(), "caller");
    assert_eq!(committed.revision(), 42);
    assert_eq!(feed.receiver.borrow().as_ref().unwrap().revision, 1);
    assert!(publisher.publish_frame(frame("caller", 42, 4)).is_err());
    assert_eq!(publisher.revision, 1);
    assert!(publisher.publish_prepared("", 43, &prepared).is_err());
    assert_eq!(publisher.revision, 1);
}

/// The frame authority prepares for what viewers declared; cells-only viewers keep the cells.
#[test]
fn declared_pictures_reach_the_frame_authority_and_only_version_two() {
    use bmux_tui::native_picture::{NativeProjections, PictureCapabilities};
    use bmux_tui::paint::{LocalRect, PaintCx};
    use bmux_tui::picture::PictureRecording;
    use bmux_tui::projection::Projection;
    use bmux_tui::style::{Color, Style};

    const AREA: Rect = Rect::new(0, 0, 32, 10);
    let card = PictureRecording::new(Rect::new(0, 0, 8, 3))
        .record(|cx| {
            cx.fill(
                LocalRect::new(0, 0, 8, 3),
                "#",
                Style::new().bg(Color::Blue),
            );
        })
        .unwrap();
    let paint = |offset: i64| {
        let card = card.clone();
        move |cx: &mut PaintCx<'_, '_>| {
            cx.fill(LocalRect::terminal(AREA), ".", Style::new());
            let projection = Projection::scale(1.25).unwrap().offset_by(offset, 1);
            cx.draw_picture_projected(&card, &projection).unwrap();
        }
    };
    let (feed_writer, feed) = snapshot_feed(crate::Limits::default().max_snapshot_bytes).unwrap();
    let (viewport, _requests) = Viewport::new(ViewportMode::Observer);
    let viewport = Arc::new(viewport);
    let mut publisher = BrowserPublisher::new(feed_writer, ViewControl::new(Arc::clone(&viewport)));
    let mut state = PresentationState::new(AREA);

    // No viewer declared anything: cells only, and no version-2 representation.
    state.set_picture_capabilities(publisher.picture_capabilities());
    assert_eq!(
        state.picture_capabilities(),
        PictureCapabilities::CELLS_ONLY
    );
    let prepared = state.prepare(Damage::Full, paint(2)).unwrap();
    assert!(prepared.native_pictures().is_empty());
    let cells_only = prepared.buffer().clone();
    publisher.publish_prepared("source", 1, &prepared).unwrap();
    assert!(feed.receiver.borrow().as_ref().unwrap().pictures.is_none());
    state
        .present_prepared(Some(prepared), |_, _| Ok::<_, ()>(()))
        .unwrap();

    // A version-2 subscription declares projective pictures; the authority applies it.
    viewport.declare_pictures(crate::ViewerPictures::parse("projective").unwrap());
    state.set_picture_capabilities(publisher.picture_capabilities());
    assert_eq!(
        state.picture_capabilities(),
        PictureCapabilities::native(NativeProjections::Projective)
    );
    let prepared = state.prepare(Damage::Full, paint(2)).unwrap();
    assert_eq!(prepared.native_pictures().len(), 1);
    assert_eq!(
        prepared.buffer(),
        &cells_only,
        "the cells hold the fallback"
    );
    publisher.publish_prepared("source", 2, &prepared).unwrap();
    state
        .present_prepared(Some(prepared), |_, _| Ok::<_, ()>(()))
        .unwrap();
    let snapshot = feed.receiver.borrow().as_ref().unwrap().clone();
    let cells =
        bmux_web_renderer::wire::decode_binary(&snapshot.binary.as_ref().unwrap().snapshot, None)
            .unwrap();
    assert!(
        cells.native_pictures().is_empty(),
        "version 1 stays cells only"
    );
    let pictures = snapshot.pictures.as_ref().unwrap();
    assert_eq!(&pictures.snapshot[..5], b"BMWP\x06");
    let native = bmux_web_renderer::wire::decode_binary(&pictures.snapshot, None).unwrap();
    assert_eq!(native.native_pictures().len(), 1);
    assert_eq!(native.buffer(), cells.buffer());
    // Version 3 is version 2 with each draw's edge cells: without them, the same frame.
    let edges = snapshot.edges.as_ref().unwrap();
    assert_eq!(&edges.snapshot[..5], b"BMWP\x07");
    let edged = bmux_web_renderer::wire::decode_binary(&edges.snapshot, None).unwrap();
    assert!(
        edged
            .native_pictures()
            .iter()
            .any(|draw| !draw.underlays().is_empty()),
        "the scaled card's partly covered edge cells show what lies under it"
    );
    assert_eq!(edged.clone().without_native_underlays(), native);

    // Panning changes only the projection: the version-2 delta reuses the picture.
    let prepared = state.prepare(Damage::Full, paint(5)).unwrap();
    publisher.publish_prepared("source", 3, &prepared).unwrap();
    let snapshot = feed.receiver.borrow().as_ref().unwrap().clone();
    let pictures = snapshot.pictures.as_ref().unwrap();
    let (base, delta) = pictures.delta.as_ref().unwrap();
    assert_eq!(*base, 2);
    assert!(delta.len() < pictures.snapshot.len());
    let panned = bmux_web_renderer::wire::decode_binary(delta, Some(&native)).unwrap();
    assert_eq!(
        panned.native_pictures()[0].picture().id(),
        native.native_pictures()[0].picture().id()
    );
    assert_ne!(
        panned.native_pictures()[0].matrix(),
        native.native_pictures()[0].matrix()
    );
    let edges = snapshot.edges.as_ref().unwrap();
    let (base, delta) = edges.delta.as_ref().unwrap();
    assert_eq!(*base, 2);
    assert_eq!(
        bmux_web_renderer::wire::decode_binary(delta, Some(&edged)).unwrap(),
        bmux_web_renderer::wire::decode_binary(&edges.snapshot, None).unwrap()
    );

    // A viewer that skipped revision 3 still holds revision 2: the host answers its stale
    // base with the full snapshot, which it decodes over its committed frame although that
    // frame already holds the same picture.
    let prepared = state.prepare(Damage::Full, paint(7)).unwrap();
    publisher.publish_prepared("source", 4, &prepared).unwrap();
    let snapshot = feed.receiver.borrow().as_ref().unwrap().clone();
    let pictures = snapshot.pictures.as_ref().unwrap();
    assert_ne!(pictures.delta.as_ref().map(|(base, _)| *base), Some(2));
    let repaired = bmux_web_renderer::wire::decode_binary(&pictures.snapshot, Some(&native))
        .expect("a full snapshot decodes over a committed base holding its picture");
    assert_eq!(
        repaired,
        bmux_web_renderer::wire::decode_binary(&pictures.snapshot, None).unwrap()
    );
    assert_eq!(
        repaired.native_pictures()[0].picture().id(),
        native.native_pictures()[0].picture().id()
    );
}
