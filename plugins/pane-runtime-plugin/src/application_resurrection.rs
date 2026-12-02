//! Invocation-specific client of the optional application-resurrection plugin.
use bmux_application_resurrection_plugin_api::resurrection_launch_v1::client;
use bmux_plugin::{ServiceCallerDispatchClient, TypedServiceCaller, block_on_typed_dispatch};
use switchy_thread::sync::{Arc, RwLock};

/// One activation's client of the optional application-resurrection plugin.
#[derive(Default)]
pub(crate) struct ResurrectionClient(RwLock<Option<Arc<TypedServiceCaller>>>);

pub(crate) fn activate(
    host: &crate::runtime::PaneRuntimeHost,
    context: &bmux_plugin_sdk::NativeLifecycleContext,
) {
    if let Ok(mut caller) = host.resurrection().0.write() {
        *caller = context
            .enabled_plugins
            .iter()
            .any(|id| id == "bmux.application_resurrection")
            .then(|| Arc::new(TypedServiceCaller::from_lifecycle_context(context)));
    }
}

#[derive(Clone)]
pub struct Launch {
    caller: Arc<TypedServiceCaller>,
    key: String,
    pub endpoint: String,
    pub invocation: String,
}

pub(crate) fn prepare(
    host: &crate::runtime::PaneRuntimeHost,
    key: String,
    restored: bool,
    shell: bool,
    replay: bool,
    expected_invocation: Option<String>,
) -> Result<Option<Launch>, String> {
    let Some(caller) = host
        .resurrection()
        .0
        .read()
        .map_err(|e| e.to_string())?
        .clone()
    else {
        return Ok(None);
    };
    let mut dispatch = ServiceCallerDispatchClient::new(caller.as_ref());
    let prepared = block_on_typed_dispatch(
        bmux_application_resurrection_plugin_api::resurrection_launch_v2::client::prepare(
            &mut dispatch,
            key.clone(),
            restored,
            shell,
            replay,
            expected_invocation,
        ),
    )
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:?}"))?;
    Ok(Some(Launch {
        caller,
        key,
        endpoint: prepared.endpoint,
        invocation: prepared.invocation,
    }))
}

impl std::fmt::Debug for Launch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Launch")
            .field("invocation", &self.invocation)
            .finish_non_exhaustive()
    }
}

impl Launch {
    pub fn bind(&self, pid: u32) -> Result<(), String> {
        let mut dispatch = ServiceCallerDispatchClient::new(self.caller.as_ref());
        block_on_typed_dispatch(client::bind(
            &mut dispatch,
            self.key.clone(),
            self.endpoint.clone(),
            pid,
        ))
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:?}"))?;
        Ok(())
    }
    pub fn boundary(&self, prompt: bool) -> Result<String, String> {
        let mut dispatch = ServiceCallerDispatchClient::new(self.caller.as_ref());
        block_on_typed_dispatch(
            bmux_application_resurrection_plugin_api::resurrection_launch_v2::client::boundary(
                &mut dispatch,
                self.key.clone(),
                self.endpoint.clone(),
                prompt,
            ),
        )
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:?}"))
    }
    pub fn take_replay(&self) -> Result<Option<String>, String> {
        let mut dispatch = ServiceCallerDispatchClient::new(self.caller.as_ref());
        block_on_typed_dispatch(
            bmux_application_resurrection_plugin_api::resurrection_launch_v2::client::take_replay(
                &mut dispatch,
                self.key.clone(),
                self.endpoint.clone(),
            ),
        )
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:?}"))
    }

    pub fn close_checked(&self) -> Result<(), String> {
        let mut dispatch = ServiceCallerDispatchClient::new(self.caller.as_ref());
        block_on_typed_dispatch(client::close(
            &mut dispatch,
            self.key.clone(),
            self.endpoint.clone(),
        ))
        .map_err(|error| error.to_string())?
        .map_err(|error| format!("{error:?}"))?;
        Ok(())
    }

    pub fn close(&self) {
        let mut dispatch = ServiceCallerDispatchClient::new(self.caller.as_ref());
        if let Err(error) = block_on_typed_dispatch(client::close(
            &mut dispatch,
            self.key.clone(),
            self.endpoint.clone(),
        )) {
            switchy_log::warn!(%error, "failed closing resurrection endpoint");
        }
    }
}
