//! The names a provider reads in [`Call::caller_plugin_id`](crate::author::Call::caller_plugin_id).
//! The host sets them; no plugin can have either of these as its id.

/// The caller when no plugin makes a call: the host itself, for the person who uses it.
pub const HOST_CALLER: &str = "bmux.core";

/// The caller when a client on another machine says that its plugin `plugin_id` makes a call.
///
/// That is what the client says, not what this host knows: the name tells a plugin of another
/// machine from this host's own plugins and from a person, and proves no more. A client that
/// names no plugin calls as the person who was let in, so it gains nothing by a wrong name.
#[must_use]
pub fn remote_caller(plugin_id: &str) -> String {
    format!("{plugin_id}@remote")
}

/// First argument of `plugin invoke` when a plugin, not a person, ran the command.
pub const INVOKE_FOR_PLUGIN: &str = "--for-plugin";
