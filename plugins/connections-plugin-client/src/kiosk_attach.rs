//! The host port a CLI offers `bmux kiosk attach`: the plugin checks the
//! token, the program that holds the terminal attaches.

use std::sync::Arc;

use bmux_connections_admin::kiosk::AuthorizedAttach;
use bmux_error::Result;
use bmux_plugin::host_ports::{self, Route};
use bmux_plugin_runtime::rt::services::{
    ScopeServices, ServiceOutcome, StreamEvents, StreamItem, open_scope_service,
};
use bmux_plugin_sdk::definition::ActivationCapabilities;
use bmux_plugin_sdk::{author, decode_service_message, encode_service_message};

/// The activation service a dynamic plugin reaches the port through.
const SERVICE: &str = "bmux.connections.kiosk-attach";

/// Attaches this process's terminal with a grant, until it detaches.
pub type KioskAttach = Arc<dyn Fn(AuthorizedAttach) -> Result<u8> + Send + Sync>;

/// The port as its host offers it, in process.
#[derive(Clone)]
struct Offered(KioskAttach);

/// Offer `attach` to every activation this binder is bound to.
#[must_use]
pub fn binder(attach: KioskAttach) -> Arc<bmux_plugin::ActivationBinder> {
    Arc::new(move |_scope, capabilities| {
        let offered = Offered(Arc::clone(&attach));
        host_ports::offer(capabilities, SERVICE, offered.clone(), Arc::new(offered)).map_err(
            |error| bmux_plugin_sdk::PluginError::ServiceProtocol {
                details: error.message,
            },
        )
    })
}

/// An activation's way to its host's terminal.
#[derive(Clone)]
pub struct KioskAttachPort(Route<Offered>);

impl KioskAttachPort {
    /// The port of the activation of `capabilities`: only the ones a CLI
    /// makes for its own commands have it.
    #[must_use]
    pub fn take(capabilities: &ActivationCapabilities) -> Option<Self> {
        host_ports::take::<Offered>(capabilities, SERVICE).map(Self)
    }

    /// Attach with `grant`; returns the exit code once that ended.
    pub async fn attach(&self, grant: AuthorizedAttach) -> Result<u8> {
        match &self.0 {
            Route::Local(Offered(attach)) => run(Arc::clone(attach), grant).await,
            Route::Remote { scope } => {
                let request = encode_service_message(&grant)?;
                let gone = || bmux_error::err!("the host's terminal is not available");
                let mut call = open_scope_service(*scope, SERVICE, &request, 1).ok_or_else(gone)?;
                if call.refused().is_some() {
                    return Err(gone());
                }
                match call.next().await {
                    Ok(StreamItem::Terminal(outcome)) => {
                        decode_service_message::<std::result::Result<u8, String>>(&outcome)?
                            .map_err(bmux_error::Error::msg)
                    }
                    Ok(StreamItem::Event(_)) | Err(_) => Err(gone()),
                }
            }
        }
    }
}

/// Attaching drives the terminal synchronously: use the blocking pool.
async fn run(attach: KioskAttach, grant: AuthorizedAttach) -> Result<u8> {
    author::blocking("kiosk-attach", move || attach(grant))
        .await
        .map_err(|error| bmux_error::Error::msg(error.message))?
}

impl ScopeServices for Offered {
    fn provides(&self, name: &str) -> bool {
        name == SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, _events: StreamEvents) -> Option<ServiceOutcome> {
        if name != SERVICE {
            return None;
        }
        let attach = Arc::clone(&self.0);
        Some(Box::pin(async move {
            let outcome = match decode_service_message::<AuthorizedAttach>(&request) {
                Ok(grant) => run(attach, grant)
                    .await
                    .map_err(|error| format!("{error:#}")),
                Err(error) => Err(error.to_string()),
            };
            encode_service_message(&outcome).unwrap_or_default()
        }))
    }
}
