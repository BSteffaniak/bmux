//! The real attach a playbook drives.
use crate::host::{AttachInput, HostAdapter, RealAttach};
use bmux_error::Result;
use std::time::Instant;
use switchy_uuid::Uuid;

/// Acquired application attach pipeline, consumed by execution-domain helpers.
pub struct RealAttachRuntime(pub Box<dyn RealAttach>);

impl RealAttachRuntime {
    pub(crate) async fn send_paste(&self, text: &str, deadline: Instant) -> Result<()> {
        self.wait_until_ready().await?;
        self.send_input(AttachInput::Paste(text.to_owned()), deadline)
            .await?;
        Ok(())
    }
    pub(crate) async fn send_chord(
        &self,
        host: &dyn HostAdapter,
        chord: &str,
        deadline: Instant,
    ) -> Result<Uuid> {
        self.wait_until_ready().await?;
        let strokes = host.parse_key_chord(chord)?;
        let mut target = None;
        for stroke in strokes {
            target = Some(self.send_input(AttachInput::Key(stroke), deadline).await?);
        }
        target.ok_or_else(|| bmux_error::err!("real attachment chord delivered no events"))
    }
    pub(crate) fn ensure_input_resolved(&self) -> Result<()> {
        self.0.ensure_input_resolved()
    }
    pub(crate) async fn wait_until_ready(&self) -> Result<()> {
        self.0.wait_until_ready().await
    }
    pub(crate) async fn send_input(&self, input: AttachInput, deadline: Instant) -> Result<Uuid> {
        self.0.send_input(input, deadline).await
    }
    pub(crate) async fn resize(&self, cols: u16, rows: u16, deadline: Instant) -> Result<Uuid> {
        self.wait_until_ready().await?;
        self.0.resize(cols, rows, deadline).await
    }
    pub(crate) fn record_pending_output(
        &self,
        track: &mut Option<crate::display_track::PlaybookDisplayTrackWriter>,
    ) {
        let Some(track) = track.as_mut() else {
            return;
        };
        let chunks = self.0.drain_output().unwrap_or_else(|error| {
            switchy_log::warn!(%error, "failed reading real-attach playbook output");
            Vec::new()
        });
        for bytes in chunks {
            if let Err(error) = track.record_frame_bytes(&bytes) {
                switchy_log::warn!(%error, "failed recording real-attach playbook output");
            }
        }
    }
    pub(crate) async fn detach(self) {
        if let Err(error) = self.0.detach().await {
            switchy_log::warn!(%error, "failed detaching real-attach playbook runtime");
        }
    }
}
