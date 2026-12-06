//! Named activation services a host offers to one plugin id.
//!
//! A bundled plugin reaches in-process host objects through its activation's
//! host state. A dynamic plugin cannot receive them, so a host that wants a
//! dynamic plugin to reach one of its objects offers it as a named plug-rt
//! activation service ([`ScopeServices`]) to exactly one plugin id, by
//! registering an [`ActivationServiceOffers`] in its host state registry.
//! When a dynamic instance of that plugin activates, the loader binds the
//! services offered to its id to the instance's scope; other plugins'
//! activations are bound nothing, so they cannot open them. The binding is
//! released with the scope.
//!
//! The offers carry no domain types: what a service means is between the
//! host composition that offers it and the plugin that opens it.
use std::sync::{Arc, RwLock};

use bmux_plugin_runtime::rt::services::{ScopeServices, ServiceOutcome, StreamEvents};

/// One offered service.
struct Offer {
    plugin_id: String,
    name: &'static str,
    services: Arc<dyn ScopeServices>,
}

/// The services a host offers dynamic activations, each to one plugin id.
#[derive(Default)]
pub struct ActivationServiceOffers {
    offers: Vec<Offer>,
}

impl std::fmt::Debug for ActivationServiceOffers {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(
                self.offers
                    .iter()
                    .map(|offer| (offer.plugin_id.as_str(), offer.name)),
            )
            .finish()
    }
}

/// Why an offer was refused.
#[derive(Debug, Clone, PartialEq, Eq, switchy_error_derive::Error)]
pub enum OfferError {
    /// The plugin id or service name is empty.
    #[error("an activation service offer needs a plugin id and a service name")]
    Unnamed,
    /// That plugin is already offered a service under that name.
    #[error("plugin '{plugin_id}' is already offered activation service '{name}'")]
    Duplicate { plugin_id: String, name: String },
    /// The host state registry's offers are poisoned.
    #[error("activation service offers poisoned")]
    Poisoned,
}

impl ActivationServiceOffers {
    /// Offer `services` under `name` to dynamic activations of `plugin_id`
    /// only.
    ///
    /// # Errors
    /// An empty id or name, or the same name already offered to that plugin.
    pub fn offer(
        &mut self,
        plugin_id: &str,
        name: &'static str,
        services: Arc<dyn ScopeServices>,
    ) -> Result<(), OfferError> {
        if plugin_id.is_empty() || name.is_empty() {
            return Err(OfferError::Unnamed);
        }
        if self
            .offers
            .iter()
            .any(|offer| offer.plugin_id == plugin_id && offer.name == name)
        {
            return Err(OfferError::Duplicate {
                plugin_id: plugin_id.to_owned(),
                name: name.to_owned(),
            });
        }
        self.offers.push(Offer {
            plugin_id: plugin_id.to_owned(),
            name,
            services,
        });
        Ok(())
    }

    /// Offer `services` through `registry`'s offers, registering them first
    /// when the registry has none.
    ///
    /// # Errors
    /// As [`Self::offer`].
    pub fn offer_in(
        registry: &crate::PluginStateRegistry,
        plugin_id: &str,
        name: &'static str,
        services: Arc<dyn ScopeServices>,
    ) -> Result<(), OfferError> {
        let offers = registry.get::<Self>().unwrap_or_else(|| {
            let offers = Arc::new(RwLock::new(Self::default()));
            registry.register(&offers);
            offers
        });
        offers
            .write()
            .map_err(|_| OfferError::Poisoned)?
            .offer(plugin_id, name, services)
    }

    /// The services offered to `plugin_id`, by name.
    fn offered_to(&self, plugin_id: &str) -> Vec<(&'static str, Arc<dyn ScopeServices>)> {
        self.offers
            .iter()
            .filter(|offer| offer.plugin_id == plugin_id)
            .map(|offer| (offer.name, Arc::clone(&offer.services)))
            .collect()
    }
}

/// An offered service, serving only its own name.
struct Named {
    name: &'static str,
    services: Arc<dyn ScopeServices>,
}

impl ScopeServices for Named {
    fn provides(&self, name: &str) -> bool {
        name == self.name && self.services.provides(name)
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        if name != self.name {
            return None;
        }
        self.services.open(name, request, events)
    }
}

/// Bind the services `offers` offers `plugin_id` to dynamic instance scope
/// `handle`, each under its own name. Nothing offered to another plugin is
/// bound. Released when the scope is unbound.
pub fn bind_offered(
    plug_rt: &bmux_plugin_runtime::rt::host::PlugRtHost,
    handle: u64,
    plugin_id: &str,
    offers: &ActivationServiceOffers,
) {
    for (name, services) in offers.offered_to(plugin_id) {
        plug_rt.bind_scope_services(handle, name, Arc::new(Named { name, services }));
    }
}

/// [`bind_offered`] with the offers registered in `host_state`, if any.
pub(crate) fn serve_dynamic(
    plug_rt: &bmux_plugin_runtime::rt::host::PlugRtHost,
    handle: u64,
    plugin_id: &str,
    host_state: Option<&crate::PluginStateRegistry>,
) {
    let Some(offers) =
        host_state.and_then(crate::PluginStateRegistry::get::<ActivationServiceOffers>)
    else {
        return;
    };
    let Ok(offers) = offers.read() else {
        switchy_log::warn!(plugin_id, "activation service offers poisoned; none bound");
        return;
    };
    bind_offered(plug_rt, handle, plugin_id, &offers);
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_plugin_runtime::background::BackgroundTasks;
    use bmux_plugin_runtime::rt::guest::Client;
    use bmux_plugin_runtime::rt::host::PlugRtHost;
    use bmux_plugin_runtime::rt::services::StreamItem;

    /// Answers every open with its request.
    struct Echo;
    impl ScopeServices for Echo {
        fn provides(&self, _: &str) -> bool {
            true
        }
        fn open(&self, _: &str, request: Vec<u8>, _: StreamEvents) -> Option<ServiceOutcome> {
            Some(Box::pin(async move { request }))
        }
    }

    /// A dynamic activation is bound exactly the services offered to its
    /// plugin id, each only under its offered name.
    #[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_the_offered_plugin_binds_an_offered_service() {
        let host = PlugRtHost::new(switchy_async::runtime::Handle::current(), "test.offers");
        let client: &'static Client =
            Box::leak(Box::new(unsafe { Client::adopt(host.table()) }.unwrap()));
        let registry = crate::PluginStateRegistry::new();
        ActivationServiceOffers::offer_in(
            &registry,
            "example.owner",
            "example.port",
            Arc::new(Echo),
        )
        .unwrap();
        assert!(matches!(
            ActivationServiceOffers::offer_in(
                &registry,
                "example.owner",
                "example.port",
                Arc::new(Echo)
            ),
            Err(OfferError::Duplicate { .. })
        ));
        host.bind_scope(31, BackgroundTasks::new());
        host.bind_scope(32, BackgroundTasks::new());
        serve_dynamic(host, 31, "example.owner", Some(&registry));
        serve_dynamic(host, 32, "example.other", Some(&registry));

        assert!(client.scope_service_provided(31, "example.port"));
        // Echo would serve any name; the offer serves only its own.
        assert!(!client.scope_service_provided(31, "example.unoffered"));
        assert!(!client.scope_service_provided(32, "example.port"));
        assert!(
            client
                .scope_service_open(32, "example.port", &[1], 1)
                .refused()
                .is_some()
        );
        let mut call = client.scope_service_open(31, "example.port", &[7], 1);
        assert_eq!(call.next().await.unwrap(), StreamItem::Terminal(vec![7]));

        // Released with the scope.
        host.unbind_scope(31);
        assert!(!client.scope_service_provided(31, "example.port"));
        host.unbind_scope(32);
    }
}
