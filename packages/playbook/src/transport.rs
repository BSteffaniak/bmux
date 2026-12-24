//! The engine's connection, with the execution workflows of its host.
use bmux_client::BmuxClient;
use bmux_ipc::InvokeServiceKind;
use bmux_plugin_sdk::{TypedDispatchClient, TypedDispatchClientResult};
use std::sync::Arc;

/// A client with caller-supplied execution workflows; not a second kernel client.
pub struct ExecutionClient {
    inner: BmuxClient,
    host: Arc<dyn crate::host::HostAdapter>,
}
impl ExecutionClient {
    pub fn new(inner: BmuxClient, host: Arc<dyn crate::host::HostAdapter>) -> Self {
        Self { inner, host }
    }
    pub fn host(&self) -> &Arc<dyn crate::host::HostAdapter> {
        &self.host
    }
    pub fn into_inner(self) -> BmuxClient {
        self.inner
    }
    pub fn inner_mut(&mut self) -> &mut BmuxClient {
        &mut self.inner
    }
}
impl std::ops::Deref for ExecutionClient {
    type Target = BmuxClient;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl std::ops::DerefMut for ExecutionClient {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}
impl TypedDispatchClient for ExecutionClient {
    fn invoke_service_raw(
        &mut self,
        capability: &str,
        kind: InvokeServiceKind,
        interface_id: &str,
        operation: &str,
        payload: Vec<u8>,
    ) -> impl Future<Output = TypedDispatchClientResult<Vec<u8>>> + Send {
        // Select the typed implementation explicitly: the inherent method returns
        // ClientError, while this trait preserves typed-dispatch error mapping.
        TypedDispatchClient::invoke_service_raw(
            &mut self.inner,
            capability,
            kind,
            interface_id,
            operation,
            payload,
        )
    }
}
