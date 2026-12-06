//! Forward targets resolved by whichever plugin provides `forward-targets`.
//!
//! The listener asks [`Targets`] once per forwarded stream; it asks the
//! provider over the host, so the provider may be bundled or a dynamic
//! library, and the bytes stay in this process either way.
use crate::declaration::requires::forward_targets;
use crate::trust::{Device, Role};
use bmux_plugin_sdk::PluginHostServices;
use bmux_remote_transport::transport::forward::{Refusal, Resolution, Resolver, Target};

/// Resolves targets through the `forward-targets` provider, as the plugin's
/// activation.
pub struct Targets {
    pub host: PluginHostServices,
}

impl Resolver for Targets {
    fn resolve<'a>(&'a self, device: &'a Device, target: &'a str) -> Resolution<'a> {
        Box::pin(async move {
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
