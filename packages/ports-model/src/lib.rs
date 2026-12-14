#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]
#![warn(clippy::all, clippy::pedantic, clippy::nursery, clippy::cargo)]
#![allow(clippy::multiple_crate_versions)]

//! What bmux ports are, without any I/O.
//!
//! An app listening on a port (a dev server in a pane, say) becomes an
//! [`Endpoint`] with a stable [`Label`] for a name. It is reached by host name
//! instead of port: `api.localhost` on the machine running it, and
//! `api.desk.localhost` from another device paired with host `desk`. Apps in
//! panes are named within their workspace ([`AppName`]): `api.work.localhost`,
//! or `api.work.desk.localhost` from another device. Browsers
//! resolve every `*.localhost` name to the loopback address on their own, so a
//! local gateway that routes on the HTTP `Host` header (or the TLS server
//! name) needs no DNS setup and no administrator rights.
//!
//! * [`label`]: names valid as one DNS label, and deriving one from a pane or
//!   command name.
//! * [`endpoint`]: an app's port, where it came from, and who may reach it.
//! * [`forwarded`]: telling an app who a relayed request came from.
//! * [`app_name`]: an app's full name, and which app a short name reaches.
//! * [`names`]: unique, sticky names for a set of endpoints.
//! * [`route`]: host names to endpoints and back.
//! * [`sharing`]: which paired devices may reach an endpoint.
//!
//! The bmux ports plugin, the standalone `bmux-ports` tool and the gateway
//! all share these rules, so a name means the same thing wherever it is used.

pub mod app_name;
pub mod endpoint;
pub mod exposed;
pub mod forwarded;
pub mod grants;
pub mod label;
pub mod names;
pub mod route;
pub mod sharing;

pub use app_name::{AppName, Pick, pick};
pub use endpoint::{AppProtocol, Endpoint, Origin, Transport};
pub use label::{Label, LabelError};
pub use route::Route;
pub use sharing::{DeviceRole, Sharing};
