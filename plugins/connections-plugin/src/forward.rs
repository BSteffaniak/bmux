//! Forward targets resolved by whichever plugin provides `forward-targets`.
//!
//! The listener asks [`Targets`] once per forwarded stream; it asks the
//! provider over the host, so the provider may be bundled or a dynamic
//! library, and the bytes stay in this process either way. Commands
//! ([`bmux_remote_transport::command`]) are answered here, by this plugin.
use crate::declaration::requires::forward_targets;
use crate::trust::{Device, Role};
use bmux_permissions_plugin_api::remote_rights;
use bmux_plugin_sdk::PluginHostServices;
use bmux_remote_transport::command::{self, Refused, Why, records::Caller};
use bmux_remote_transport::transport::forward::{Refusal, Resolution, Resolver, Serve, Target};

/// Resolves targets through the `forward-targets` provider, as the plugin's
/// activation.
pub struct Targets {
    pub host: PluginHostServices,
    /// Runs devices' commands, or why it can't.
    pub commands: Result<command::host::Host, Refused>,
    /// The owner's `remote.commands`.
    pub commands_on: bool,
}

impl Targets {
    /// A stream that asks for a command, from `device` as it is now. Everyone
    /// may ask what this host is; only the permissions plugin lets a device
    /// run something.
    async fn command(&self, device: &Device) -> Result<Target, Refusal> {
        let refused = |why, message: &str| {
            Err(Refused {
                why,
                message: message.to_owned(),
            })
        };
        let allowed = if self.commands_on {
            let may = remote_rights::v1::Client::remote(self.host.clone())
                .may_run_commands(device.principal)
                .await;
            match may {
                Ok(true) => Ok(()),
                Ok(false) => refused(
                    Why::NotAllowed,
                    "this device may only look; the host's owner can change that with \
                     `bmux remote role DEVICE full`",
                ),
                Err(error) => {
                    switchy_log::warn!(error = %error, "connections.command.permission_unknown");
                    refused(
                        Why::NotAllowed,
                        "the host can't tell what this device may do",
                    )
                }
            }
        } else {
            refused(Why::TurnedOff, "commands are turned off on the host")
        };
        let commands = match self.commands.clone() {
            Ok(commands) => commands,
            Err(reason) => {
                let reason = allowed.err().unwrap_or(reason);
                return Ok(Target::Served(Serve::new(move |stream| {
                    command::host::unavailable(stream, reason.clone())
                })));
            }
        };
        let caller = Caller {
            principal: device.principal,
            key: device.key.clone(),
            name: device.name.clone(),
            role: device.role,
        };
        Ok(Target::Served(Serve::new(move |stream| {
            let (commands, caller, allowed) = (commands.clone(), caller.clone(), allowed.clone());
            async move { commands.serve(stream, &caller, allowed).await }
        })))
    }
}

impl Resolver for Targets {
    fn resolve<'a>(&'a self, device: &'a Device, target: &'a str) -> Resolution<'a> {
        Box::pin(async move {
            if target == command::TARGET {
                return self.command(device).await;
            }
            let device = forward_targets::ForwardDevice {
                principal: device.principal,
                key: device.key.clone(),
                name: device.name.clone(),
                role: match device.role {
                    Role::Full => forward_targets::DeviceRole::Full,
                    Role::ViewOnly => forward_targets::DeviceRole::ViewOnly,
                },
            };
            let answer = forward_targets::v1::Client::remote(self.host.clone())
                .resolve(device, target.to_owned())
                .await;
            match answer {
                Ok(Ok(forward_targets::ForwardTarget::Tcp { address })) => address
                    .parse()
                    .map(Target::Tcp)
                    .map_err(|_| Refusal::Unavailable("the host named an invalid address".into())),
                Ok(Ok(forward_targets::ForwardTarget::Udp { address })) => address
                    .parse()
                    .map(Target::Udp)
                    .map_err(|_| Refusal::Unavailable("the host named an invalid address".into())),
                Ok(Err(forward_targets::ForwardRefusal::NotFound)) => Err(Refusal::NotFound),
                Ok(Err(forward_targets::ForwardRefusal::Forbidden)) => Err(Refusal::Forbidden),
                Ok(Err(forward_targets::ForwardRefusal::Unavailable { reason })) => {
                    Err(Refusal::Unavailable(reason))
                }
                // No provider, or it failed: nothing on this host answers
                // to the name.
                Err(error) => {
                    switchy_log::debug!(error = %error, "connections.forward.resolve_failed");
                    Err(Refusal::NotFound)
                }
            }
        })
    }
}
