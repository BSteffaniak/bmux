//! Parent-owned bounded readers for retained attach output.
//! Managed output is a same-view repair, not a second attach or input endpoint.
//! No pane reconstruction, stdout capture, terminal input, or ANSI decoding.
use bmux_tui::embedded_surface::{RetainedSurface, SurfaceIdentity, SurfaceLimits};
use std::sync::Arc;
#[cfg(test)]
use switchy_async::{
    io::{AsyncRead, AsyncReadExt},
    sync::watch,
};

#[cfg(test)]
#[derive(Debug)]
pub enum CaptureError {
    Closed,
    Truncated(&'static str),
    Failure(String),
}
#[cfg(test)]
impl From<String> for CaptureError {
    fn from(message: String) -> Self {
        Self::Failure(message)
    }
}
#[cfg(test)]
impl From<&str> for CaptureError {
    fn from(message: &str) -> Self {
        Self::Failure(message.into())
    }
}
#[cfg(test)]
impl std::fmt::Display for CaptureError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Closed => formatter.write_str("observer connection closed between frames"),
            Self::Truncated(stage) => write!(formatter, "observer connection truncated {stage}"),
            Self::Failure(message) => formatter.write_str(message),
        }
    }
}

#[cfg(test)]
async fn read_part<R: AsyncRead + Unpin>(
    reader: &mut R,
    bytes: &mut [u8],
    stage: &'static str,
) -> Result<(), CaptureError> {
    bmux_plugin_sdk::rt::time::timeout(std::time::Duration::from_secs(5), reader.read_exact(bytes))
        .await
        .map_err(|_| CaptureError::Failure(format!("observer {stage} timed out")))?
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                CaptureError::Truncated(stage)
            } else {
                CaptureError::Failure(format!("observer {stage}: {error}"))
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use switchy_async::io::AsyncWriteExt;

    async fn closed_stream(tail: &[u8]) -> CaptureError {
        let session = switchy_uuid::Uuid::new_v4();
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(switchy_uuid::Uuid::new_v4().as_bytes());
        bytes.extend_from_slice(session.as_bytes());
        bytes.extend_from_slice(tail);
        let (sender, _) = watch::channel(None);
        read_capture(bytes.as_slice(), "owner".into(), 1, session, sender)
            .await
            .unwrap_err()
    }

    #[switchy_async::test]
    async fn eof_distinguishes_boundaries_and_truncation() {
        assert!(matches!(closed_stream(&[]).await, CaptureError::Closed));
        assert!(matches!(
            closed_stream(&[0]).await,
            CaptureError::Truncated("frame length")
        ));
        assert!(matches!(
            closed_stream(&[0, 0, 0, 2, 1]).await,
            CaptureError::Truncated("frame payload")
        ));
        let (sender, _) = watch::channel(None);
        assert!(matches!(
            read_capture(
                &b"BMA"[..],
                "owner".into(),
                1,
                switchy_uuid::Uuid::new_v4(),
                sender
            )
            .await,
            Err(CaptureError::Truncated("header"))
        ));
    }

    #[switchy_async::test]
    async fn truncated_update_retains_last_complete_frame() {
        let session = switchy_uuid::Uuid::new_v4();
        let epoch = switchy_uuid::Uuid::new_v4();
        let prepared = bmux_tui::presentation::PresentationState::new(
            bmux_tui::geometry::Rect::new(0, 0, 2, 1),
        )
        .prepare(bmux_tui::damage::Damage::Full, |_| {})
        .unwrap();
        let frame = bmux_web_renderer::BrowserFrame::from_prepared_in_generation(
            &format!("{epoch}:{session}"),
            1,
            &prepared,
        )
        .unwrap();
        let encoded = bmux_web_renderer::encode_binary(&frame).unwrap();
        let mut bytes = MAGIC.to_vec();
        bytes.extend_from_slice(epoch.as_bytes());
        bytes.extend_from_slice(session.as_bytes());
        bytes.extend_from_slice(&u32::try_from(encoded.len()).unwrap().to_be_bytes());
        bytes.extend_from_slice(&encoded);
        bytes.extend_from_slice(&[0, 0, 0, 2, 1]);
        let (sender, receiver) = watch::channel(None);
        assert!(matches!(
            read_capture(bytes.as_slice(), "owner".into(), 9, session, sender).await,
            Err(CaptureError::Truncated("frame payload"))
        ));
        let retained = receiver.borrow().clone().unwrap();
        assert_eq!(retained.attempt_generation, 9);
        assert_eq!(retained.frame.revision(), 1);
        assert_eq!(retained.session, session);
    }

    #[switchy_async::test(start_paused = true)]
    async fn partial_length_has_a_deadline() {
        let session = switchy_uuid::Uuid::new_v4();
        let (mut writer, reader) = switchy_async::io::duplex(128);
        writer.write_all(MAGIC).await.unwrap();
        writer
            .write_all(switchy_uuid::Uuid::new_v4().as_bytes())
            .await
            .unwrap();
        writer.write_all(session.as_bytes()).await.unwrap();
        writer.write_all(&[0]).await.unwrap();
        let (sender, _) = watch::channel(None);
        let task =
            switchy_async::task::spawn(read_capture(reader, "owner".into(), 1, session, sender));
        switchy_async::task::yield_now().await;
        switchy_async::time::advance(std::time::Duration::from_secs(6)).await;
        assert!(
            matches!(task.await.unwrap(), Err(CaptureError::Failure(message)) if message.contains("frame length timed out"))
        );
    }

    #[switchy_async::test(start_paused = true)]
    async fn paused_connection_has_no_idle_deadline() {
        let session = switchy_uuid::Uuid::new_v4();
        let (mut writer, reader) = switchy_async::io::duplex(128);
        writer.write_all(MAGIC).await.unwrap();
        writer
            .write_all(switchy_uuid::Uuid::new_v4().as_bytes())
            .await
            .unwrap();
        writer.write_all(session.as_bytes()).await.unwrap();
        let (sender, _) = watch::channel(None);
        let task =
            switchy_async::task::spawn(read_capture(reader, "owner".into(), 1, session, sender));
        switchy_async::task::yield_now().await;
        switchy_async::time::advance(std::time::Duration::from_secs(60)).await;
        switchy_async::task::yield_now().await;
        assert!(!task.is_finished());
        drop(writer);
        assert!(matches!(task.await.unwrap(), Err(CaptureError::Closed)));
    }
}

#[cfg(test)]
const MAGIC: &[u8; 5] = b"BMAO\x01";
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub struct ManagedCaptureCursor {
    epoch: Option<switchy_uuid::Uuid>,
    generation: Option<u64>,
    revision: u64,
}

impl ManagedCaptureCursor {
    pub fn admit(
        &mut self,
        packet: bmux_playbook::managed_display::DisplayPacket,
        owner: &str,
    ) -> Result<Option<CaptureSnapshot>, String> {
        if self.epoch.is_some_and(|epoch| epoch != packet.epoch)
            || self
                .generation
                .is_some_and(|generation| generation != packet.generation)
        {
            return Err("managed attach lifetime changed without owner admission".into());
        }
        let frame = bmux_web_renderer::decode_binary(&packet.frame, None)
            .map_err(|error| format!("{error:?}"))?;
        if frame.generation() != format!("{}:{}", packet.epoch, packet.session) {
            return Err("managed attach frame identity mismatch".into());
        }
        if frame.revision() < self.revision || frame.revision() == 0 {
            return Err("stale managed attach revision".into());
        }
        if frame.revision() == self.revision {
            return Ok(None);
        }
        let surface = RetainedSurface::new(
            SurfaceIdentity {
                owner: owner.into(),
                generation: packet.generation,
                revision: frame.revision(),
            },
            Arc::new(frame.buffer().clone()),
            Arc::new(frame.image_scene().clone()),
            SurfaceLimits {
                max_cells: 262_144,
                max_bytes: MAX_FRAME_BYTES,
            },
        )
        .map_err(|error| format!("{error:?}"))?;
        self.epoch = Some(packet.epoch);
        self.generation = Some(packet.generation);
        self.revision = frame.revision();
        Ok(Some(CaptureSnapshot {
            attempt_generation: packet.generation,
            epoch: packet.epoch,
            session: packet.session,
            frame: Arc::new(frame),
            surface: Arc::new(surface),
        }))
    }
}

#[cfg(test)]
mod managed_tests {
    use super::*;

    fn packet(
        epoch: switchy_uuid::Uuid,
        session: switchy_uuid::Uuid,
        revision: u64,
    ) -> bmux_playbook::managed_display::DisplayPacket {
        let prepared = bmux_tui::presentation::PresentationState::new(
            bmux_tui::geometry::Rect::new(0, 0, 2, 1),
        )
        .prepare(bmux_tui::damage::Damage::Full, |_| {})
        .unwrap();
        let frame = bmux_web_renderer::BrowserFrame::from_prepared_in_generation(
            &format!("{epoch}:{session}"),
            revision,
            &prepared,
        )
        .unwrap();
        bmux_playbook::managed_display::DisplayPacket {
            generation: 7,
            epoch,
            session,
            frame: bmux_web_renderer::encode_binary(&frame).unwrap(),
        }
    }

    #[test]
    fn same_attach_retarget_keeps_epoch_and_rejects_stale_or_foreign_repairs() {
        let epoch = switchy_uuid::Uuid::new_v4();
        let first = switchy_uuid::Uuid::new_v4();
        let second = switchy_uuid::Uuid::new_v4();
        let mut cursor = ManagedCaptureCursor::default();
        let retained = cursor
            .admit(packet(epoch, first, 1), "owner")
            .unwrap()
            .unwrap();
        assert!(
            cursor
                .admit(packet(epoch, first, 1), "owner")
                .unwrap()
                .is_none()
        );
        assert!(
            cursor
                .admit(packet(switchy_uuid::Uuid::new_v4(), second, 2), "owner")
                .is_err()
        );
        assert_eq!(retained.session, first);
        let next = cursor
            .admit(packet(epoch, second, 2), "owner")
            .unwrap()
            .unwrap();
        assert_eq!(next.session, second);
        assert!(cursor.admit(packet(epoch, first, 1), "owner").is_err());
        let mut foreign = packet(epoch, second, 3);
        foreign.generation = 8;
        assert!(cursor.admit(foreign, "owner").is_err());
        let mut mismatch = packet(epoch, second, 3);
        mismatch.session = first;
        assert!(cursor.admit(mismatch, "owner").is_err());
        assert_eq!(cursor.revision, 2);
    }
}

#[derive(Clone, Debug)]
pub struct CaptureSnapshot {
    pub attempt_generation: u64,
    pub epoch: switchy_uuid::Uuid,
    pub session: switchy_uuid::Uuid,
    pub frame: Arc<bmux_web_renderer::BrowserFrame>,
    pub surface: Arc<RetainedSurface>,
}

/// Reads only an explicitly admitted owned connection. A complete valid header
/// establishes this observer's epoch; subsequent frames cannot change it.
/// EOF/rejection leaves the receiver's last complete accepted snapshot intact.
#[cfg(test)]
pub async fn read_capture<R: AsyncRead + Unpin>(
    mut reader: R,
    owner: String,
    attempt_generation: u64,
    expected_session: switchy_uuid::Uuid,
    sender: watch::Sender<Option<Arc<CaptureSnapshot>>>,
) -> Result<(), CaptureError> {
    let mut header = [0u8; 37];
    read_part(&mut reader, &mut header, "header").await?;
    if &header[..5] != MAGIC {
        return Err("unsupported retained observer protocol".into());
    }
    let epoch =
        switchy_uuid::Uuid::from_slice(&header[5..21]).map_err(|error| error.to_string())?;
    let session =
        switchy_uuid::Uuid::from_slice(&header[21..37]).map_err(|error| error.to_string())?;
    if epoch.is_nil() || session != expected_session || session.is_nil() {
        return Err("observer identity does not match owned attempt".into());
    }
    let generation = format!("{epoch}:{session}");
    let mut revision = 0;
    loop {
        // Waiting for the first byte has no deadline: paused views may be idle.
        let mut prefix = [0u8; 4];
        if reader
            .read(&mut prefix[..1])
            .await
            .map_err(|error| error.to_string())?
            == 0
        {
            return Err(CaptureError::Closed);
        }
        read_part(&mut reader, &mut prefix[1..], "frame length").await?;
        let length = u32::from_be_bytes(prefix) as usize;
        if length == 0 || length > MAX_FRAME_BYTES {
            return Err("retained frame exceeds bounds".into());
        }
        let mut bytes = vec![0; length];
        read_part(&mut reader, &mut bytes, "frame payload").await?;
        let frame =
            bmux_web_renderer::decode_binary(&bytes, None).map_err(|error| format!("{error:?}"))?;
        if frame.generation() != generation || frame.revision() <= revision {
            return Err("stale or foreign retained observer frame".into());
        }
        let surface = RetainedSurface::new(
            SurfaceIdentity {
                owner: owner.clone(),
                generation: attempt_generation,
                revision: frame.revision(),
            },
            Arc::new(frame.buffer().clone()),
            Arc::new(frame.image_scene().clone()),
            SurfaceLimits {
                max_cells: 262_144,
                max_bytes: MAX_FRAME_BYTES,
            },
        )
        .map_err(|error| format!("{error:?}"))?;
        revision = frame.revision();
        // One in-flight bounded repair plus one latest complete snapshot. Readers
        // clone Arcs only; no repeated JSON/grid copies in paint or polling.
        sender.send_replace(Some(Arc::new(CaptureSnapshot {
            attempt_generation,
            epoch,
            session,
            frame: Arc::new(frame),
            surface: Arc::new(surface),
        })));
    }
}
