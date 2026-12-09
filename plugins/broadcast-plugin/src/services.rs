//! The five broadcast interfaces as generated providers.
//!
//! Every scoped operation names its authenticated caller (a connected client
//! that proved local authority, see [`crate::authorization`]); rejections
//! carry their closed reason code as the error message.
use crate::declaration::provides::{
    broadcast_control_v1, broadcast_diagnostics_v1, broadcast_output_v1, broadcast_presentation_v1,
    broadcast_turnkey_v1,
};
use crate::{BroadcastPlugin, controller::Control, error, guided, profiles, relay};
use bmux_broadcast_plugin_api::{
    broadcast_control_v1::Status, broadcast_diagnostics_v1 as diagnostics,
    broadcast_output_v1::SourceState, broadcast_presentation_v1::Indicator,
    broadcast_turnkey_v1 as turnkey,
};
use bmux_plugin_sdk::author::{self, Call};
use std::path::Path;

impl BroadcastPlugin {
    /// A relay for a saved profile, and its public viewer URL.
    fn profile_relay(&self, profile: Option<&str>) -> author::Result<(relay::Relay, String)> {
        let connection = self.connection()?;
        let profile =
            profiles::selected(Path::new(&connection.config_dir), profile).map_err(error)?;
        let relay = relay::Relay::new(
            &profile.endpoint,
            &profile.channel,
            &profile.credential_file,
        )
        .map_err(error)?;
        let url = guided::viewer_url(&profile.endpoint, &profile.channel).map_err(error)?;
        Ok((relay, url))
    }

    fn explicit_relay(
        endpoint: &str,
        channel: &str,
        credential_file: &str,
    ) -> author::Result<relay::Relay> {
        relay::Relay::new(endpoint, channel, Path::new(credential_file)).map_err(error)
    }
}

impl broadcast_presentation_v1::v1::BroadcastPresentationV1 for BroadcastPlugin {
    async fn status(&self, _cx: &Call) -> author::Result<Indicator> {
        Ok(self.indicator.status())
    }
}

impl broadcast_diagnostics_v1::v1::BroadcastDiagnosticsV1 for BroadcastPlugin {
    async fn status(&self, cx: &Call) -> author::Result<diagnostics::Snapshot> {
        self.authenticated(cx)?;
        self.controller()?.diagnostics().map_err(error)
    }

    async fn events(&self, cx: &Call, last: u32) -> author::Result<Vec<diagnostics::Event>> {
        self.authenticated(cx)?;
        self.controller()?.events(last).map_err(error)
    }
}

impl broadcast_turnkey_v1::v1::BroadcastTurnkeyV1 for BroadcastPlugin {
    async fn register(
        &self,
        cx: &Call,
        source_id: String,
        label: String,
    ) -> author::Result<turnkey::SourceDescriptor> {
        let owner = self.authenticated(cx)?;
        self.controller()?
            .register_label(owner, &source_id, &label)
            .map_err(error)
    }

    async fn sources(&self, cx: &Call) -> author::Result<Vec<turnkey::SourceDescriptor>> {
        self.authenticated(cx)?;
        self.controller()?.sources().map_err(error)
    }

    async fn status(&self, cx: &Call) -> author::Result<turnkey::BroadcastStatus> {
        self.authenticated(cx)?;
        self.controller()?.turnkey_status().map_err(error)
    }

    async fn start_profile(
        &self,
        cx: &Call,
        profile: Option<String>,
        source_id: String,
    ) -> author::Result<turnkey::Publication> {
        let owner = self.authenticated(cx)?;
        let (relay, url) = self.profile_relay(profile.as_deref())?;
        let state_dir = self.connection()?.state_dir;
        self.controller()?
            .start_owned(
                owner,
                &source_id,
                profile,
                relay,
                url,
                Path::new(&state_dir),
            )
            .await
            .map_err(error)
    }

    async fn start_profile_publication(
        &self,
        cx: &Call,
        profile: Option<String>,
        source_id: String,
    ) -> author::Result<turnkey::BroadcastStatus> {
        self.authenticated(cx)?;
        let (relay, url) = self.profile_relay(profile.as_deref())?;
        let state_dir = self.connection()?.state_dir;
        self.controller()?
            .start_profile_publication(&source_id, relay, url, Path::new(&state_dir))
            .await
            .map_err(error)
    }

    async fn stop_owned(&self, cx: &Call, token: String) -> author::Result<bool> {
        let owner = self.authenticated(cx)?;
        self.controller()?
            .stop_owned(owner, &token)
            .await
            .map_err(error)
    }
}

impl broadcast_control_v1::v1::BroadcastControlV1 for BroadcastPlugin {
    async fn prepare_local(&self, cx: &Call) -> author::Result<bool> {
        if cx.caller_client_id().is_none() {
            return Err(error("authentication_required"));
        }
        self.enabled()?;
        let runtime_dir = self.connection()?.runtime_dir;
        self.authorization
            .initialize(Path::new(&runtime_dir))
            .map_err(error)?;
        Ok(true)
    }

    async fn authorize(&self, cx: &Call, local_proof: Vec<u8>) -> author::Result<bool> {
        let caller = cx
            .caller_client_id()
            .ok_or_else(|| error("authentication_required"))?;
        self.enabled()?;
        self.authorization
            .authorize(caller, &local_proof)
            .map_err(error)
    }

    async fn start_publication(
        &self,
        cx: &Call,
        endpoint: String,
        channel: String,
        credential_file: String,
        source_id: String,
    ) -> author::Result<Status> {
        self.authenticated(cx)?;
        let relay = Self::explicit_relay(&endpoint, &channel, &credential_file)?;
        self.controller()?
            .control_publication(Control::Start(Box::new(relay), source_id))
            .await
            .map_err(error)
    }

    async fn pause_publication(&self, cx: &Call) -> author::Result<Status> {
        self.authenticated(cx)?;
        self.controller()?
            .control_publication(Control::Pause)
            .await
            .map_err(error)
    }

    async fn resume_publication(&self, cx: &Call) -> author::Result<Status> {
        self.authenticated(cx)?;
        self.controller()?
            .control_publication(Control::Resume)
            .await
            .map_err(error)
    }

    async fn stop_publication(&self, cx: &Call) -> author::Result<Status> {
        self.authenticated(cx)?;
        self.controller()?
            .control_publication(Control::Stop)
            .await
            .map_err(error)
    }

    async fn source_publication(&self, cx: &Call, source_id: String) -> author::Result<Status> {
        self.authenticated(cx)?;
        self.controller()?
            .control_publication(Control::Source(source_id))
            .await
            .map_err(error)
    }

    async fn start(
        &self,
        cx: &Call,
        endpoint: String,
        channel: String,
        credential_file: String,
        source_id: String,
    ) -> author::Result<Status> {
        let owner = self.authenticated(cx)?;
        let relay = Self::explicit_relay(&endpoint, &channel, &credential_file)?;
        self.controller()?
            .control_owned(owner, Control::Start(Box::new(relay), source_id))
            .await
            .map_err(error)
    }

    async fn pause(&self, cx: &Call) -> author::Result<Status> {
        let owner = self.authenticated(cx)?;
        self.controller()?
            .control_owned(owner, Control::Pause)
            .await
            .map_err(error)
    }

    async fn resume(&self, cx: &Call) -> author::Result<Status> {
        let owner = self.authenticated(cx)?;
        self.controller()?
            .control_owned(owner, Control::Resume)
            .await
            .map_err(error)
    }

    async fn stop(&self, cx: &Call) -> author::Result<Status> {
        let owner = self.authenticated(cx)?;
        self.controller()?
            .control_owned(owner, Control::Stop)
            .await
            .map_err(error)
    }

    async fn status(&self, cx: &Call) -> author::Result<Status> {
        self.authenticated(cx)?;
        self.controller()?.status().map_err(error)
    }

    #[allow(clippy::too_many_arguments)] // The BPDL command's own parameters.
    async fn terminal(
        &self,
        cx: &Call,
        source_id: String,
        session_id: String,
        executable: String,
        sha256: String,
        runtime_version: String,
        cols: u32,
        rows: u32,
    ) -> author::Result<Status> {
        let owner = self.authenticated(cx)?;
        let target =
            switchy_uuid::Uuid::parse_str(&session_id).map_err(|_| error("invalid_target"))?;
        let cols = u16::try_from(cols).map_err(|_| error("viewport_bound"))?;
        let rows = u16::try_from(rows).map_err(|_| error("viewport_bound"))?;
        let connection = self.connection()?;
        let selection = crate::terminal::RuntimeSelection {
            executable: executable.into(),
            sha256,
            version: runtime_version,
            paths: bmux_config::ConfigPaths::new(
                connection.config_dir.into(),
                connection.runtime_dir.into(),
                connection.data_dir.into(),
                connection.state_dir.into(),
            ),
        };
        self.controller()?
            .terminal(
                owner,
                source_id,
                selection,
                target,
                (cols, rows),
                cx.cancellation().cloned(),
            )
            .await
            .map_err(error)
    }

    async fn source(&self, cx: &Call, source_id: String) -> author::Result<Status> {
        let owner = self.authenticated(cx)?;
        self.controller()?
            .control_owned(owner, Control::Source(source_id))
            .await
            .map_err(error)
    }
}

impl broadcast_output_v1::v1::BroadcastOutputV1 for BroadcastPlugin {
    async fn register(&self, cx: &Call, source_id: String) -> author::Result<SourceState> {
        let owner = self.authenticated(cx)?;
        self.controller()?
            .source(owner, &source_id, true)
            .map_err(error)
    }

    async fn poll(&self, cx: &Call, source_id: String) -> author::Result<SourceState> {
        let owner = self.authenticated(cx)?;
        self.controller()?
            .source(owner, &source_id, false)
            .map_err(error)
    }

    async fn publish(
        &self,
        cx: &Call,
        source_id: String,
        refresh: u64,
        frame: Vec<u8>,
    ) -> author::Result<bool> {
        let owner = self.authenticated(cx)?;
        self.controller()?
            .publish(owner, &source_id, refresh, frame)
            .map_err(error)
    }

    async fn unregister(&self, cx: &Call, source_id: String) -> author::Result<bool> {
        let owner = self.authenticated(cx)?;
        self.controller()?
            .unregister(owner, &source_id)
            .map_err(error)
    }
}
