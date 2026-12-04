//! Action dispatch data types, re-exported from
//! [`bmux_plugin::action_dispatch`].
//!
//! Actions reach the attach loop only through activation-bound ports
//! ([`bmux_plugin::action_dispatch::ActionDispatchPort`]).

pub use bmux_plugin::action_dispatch::{ActionDispatchError, ActionDispatchRequest};
