//! Public links to apps: `bmux ports share api` (see
//! [`bmux_ports_model::grants`] and the connections plugin's `share-links`).
//!
//! A share is a grant this plugin keeps: the app, the relay, the secret its
//! link is made from and an optional expiry. Sharing an app publishes its
//! grant on the relay through the connections plugin, which keeps the relay
//! connection and asks this plugin (`share-targets`) what each visitor's
//! stream reaches. That answer is decided here, on every stream: the grant
//! must exist and not have expired, and the app must be running. So
//! `unshare` and expiry stop a link at once, whatever the relay does: new
//! streams are refused, and the connections plugin ends the streams already
//! joined when the share is withdrawn or reaches its expiry.
//!
//! Grants are saved, and republished when the server starts; each is
//! withdrawn from the relay when it expires. Sharing the same app again
//! keeps its secret, so its link stays the same.
use crate::declaration::requires::share_links;
use crate::registry::{Lookup, Registry};
use bmux_connections_plugin_api::forward_targets::{ForwardRefusal, ForwardTarget};
use bmux_connections_plugin_api::share_targets::ShareTarget;
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_sdk::rt;
use bmux_ports_model::grants::{Grant, Store};
use bmux_ports_model::{AppName, Pick, Sharing, Transport};
use bmux_ports_plugin_api::ports_types::{Share, ShareError, ShareExpiry};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// bmux's public relay: links are `https://<app>-<id>.bmux.io/`. Machines
/// reach it through bmux's iroh relay: iroh's public ones throttle a busy
/// app's traffic, and bmux.io's front drops large UDP datagrams.
pub const PUBLIC_RELAY: &str = "18298d32eaaf394f9694a681907631f5d8d61aab6f2d4193b1db497567a5aceb@relay.bmux.io:4433?relay=https://use1.relay.bmux.io";

/// How long a share on the public relay lasts when no `--for` is given: a
/// link nobody remembers shouldn't stay open on the internet.
pub const PUBLIC_RELAY_DEFAULT_EXPIRY: u64 = 24 * 60 * 60;

/// The full name of the shared app `name` reaches among `grants`.
fn shared_named(grants: &[Grant], name: &AppName) -> Result<AppName, ShareError> {
    match bmux_ports_model::pick(
        grants.iter().map(|grant| (grant.app.clone(), &grant.app)),
        name,
    ) {
        Pick::One(app) => Ok(app.clone()),
        Pick::None => Err(ShareError::NotShared {
            name: name.to_string(),
        }),
        Pick::Several(names) => Err(ShareError::Ambiguous {
            name: name.to_string(),
            candidates: names.iter().map(ToString::to_string).collect(),
        }),
    }
}

/// How many seconds a share on `relay` lasts, given `expiry`: `None` is
/// until `unshare`.
fn lifetime(expiry: Option<&ShareExpiry>, relay: &str) -> Option<u64> {
    match expiry {
        Some(ShareExpiry::After { seconds }) => Some(*seconds),
        Some(ShareExpiry::Never) => None,
        None => (relay == PUBLIC_RELAY).then_some(PUBLIC_RELAY_DEFAULT_EXPIRY),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A fresh link secret: 16 random bytes, as hex.
fn new_secret() -> String {
    switchy_uuid::Uuid::new_v4().simple()
}

pub fn wire(grant: &Grant) -> Share {
    Share {
        app: grant.app.to_string(),
        url: grant.url.clone(),
        expires_at: grant.expires_at,
    }
}

/// The server's share grants.
pub struct Keeper {
    registry: Arc<Registry>,
    store: Store,
    grants: Mutex<Vec<Grant>>,
    relay: Option<String>,
    host: PluginHostServices,
    /// Woken when a grant changes, so the expiry wait starts over.
    changed: switchy_async::sync::Notify,
}

impl Keeper {
    pub fn new(
        registry: Arc<Registry>,
        store: Store,
        relay: Option<String>,
        host: PluginHostServices,
    ) -> Arc<Self> {
        let (grants, problem) = store.load();
        if let Some(problem) = problem {
            switchy_log::warn!(problem = %problem, "ports.shares.unreadable");
        }
        Arc::new(Self {
            registry,
            store,
            grants: Mutex::new(grants),
            relay,
            host,
            changed: switchy_async::sync::Notify::new(),
        })
    }

    fn grants(&self) -> std::sync::MutexGuard<'_, Vec<Grant>> {
        self.grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn save(&self) {
        let grants = self.grants().clone();
        if let Err(error) = self.store.save(&grants) {
            switchy_log::warn!(error = %error, "ports.shares.save_failed");
        }
        self.changed.notify_one();
    }

    /// Every grant that hasn't expired.
    pub fn list(&self) -> Vec<Grant> {
        let now = now();
        let mut grants: Vec<Grant> = self
            .grants()
            .iter()
            .filter(|grant| !grant.expired(now))
            .cloned()
            .collect();
        grants.sort_by(|a, b| a.app.cmp(&b.app));
        grants
    }

    async fn publish(&self, grant: &Grant) -> Result<(String, String), ShareError> {
        match share_links::v1::Client::remote(self.host.clone())
            .publish(
                grant.relay.clone(),
                // The link's slug starts with the app label alone.
                grant.app.app.to_string(),
                grant.secret.clone(),
            )
            .await
        {
            Ok(Ok(published)) => Ok((published.slug, published.url)),
            Ok(Err(
                share_links::ShareError::Invalid { reason }
                | share_links::ShareError::Unreachable { reason }
                | share_links::ShareError::Refused { reason },
            )) => Err(ShareError::Relay { reason }),
            Err(error) => Err(ShareError::Relay {
                reason: format!(
                    "share links need remote access (the bmux.connections plugin): {error}"
                ),
            }),
        }
    }

    /// Share `app` until `expiry`; without it, for
    /// [`PUBLIC_RELAY_DEFAULT_EXPIRY`] on the public relay and until
    /// `unshare` on any other.
    pub async fn share(
        &self,
        name: &AppName,
        expiry: Option<ShareExpiry>,
    ) -> Result<Share, ShareError> {
        let relay = self.relay.clone().ok_or(ShareError::NotConfigured)?;
        // The grant names the app's full name, so its link never reaches
        // another workspace's app of the same label.
        let endpoint = match self.registry.find(name) {
            Lookup::Found(endpoint) => endpoint,
            Lookup::Missing => {
                return Err(ShareError::NoSuchApp {
                    name: name.to_string(),
                });
            }
            Lookup::Ambiguous(names) => {
                return Err(ShareError::Ambiguous {
                    name: name.to_string(),
                    candidates: names.iter().map(ToString::to_string).collect(),
                });
            }
        };
        // An app kept to this machine isn't shared anywhere.
        if endpoint.sharing == Sharing::Local {
            return Err(ShareError::KeptLocal {
                name: endpoint.name.to_string(),
            });
        }
        let app = &endpoint.name;
        // Sharing an app again keeps its secret: the same link.
        let existing = self
            .grants()
            .iter()
            .find(|grant| &grant.app == app && grant.relay == relay)
            .cloned();
        let mut grant = existing.unwrap_or_else(|| Grant {
            app: app.clone(),
            relay,
            secret: new_secret(),
            slug: None,
            url: None,
            expires_at: None,
            holder: None,
        });
        // The link follows this program from now on.
        grant.holder = Some(endpoint.holder());
        grant.expires_at =
            lifetime(expiry.as_ref(), &grant.relay).map(|seconds| now().saturating_add(seconds));
        let (slug, url) = self.publish(&grant).await?;
        grant.slug = Some(slug);
        grant.url = Some(url);
        {
            let mut grants = self.grants();
            grants.retain(|kept| kept.app != grant.app);
            grants.push(grant.clone());
        }
        self.save();
        Ok(wire(&grant))
    }

    async fn withdraw(&self, grant: &Grant) {
        if let Some(slug) = &grant.slug {
            let _ = share_links::v1::Client::remote(self.host.clone())
                .withdraw(grant.relay.clone(), slug.clone())
                .await;
        }
    }

    /// Stop sharing the app `name`: a full name, or a short one only one
    /// shared app has.
    pub async fn unshare(&self, name: &AppName) -> Result<(), ShareError> {
        let removed: Vec<Grant> = {
            let mut grants = self.grants();
            let app = match shared_named(&grants, name) {
                Ok(app) => app,
                Err(error) => return Err(error),
            };
            let (gone, kept): (Vec<Grant>, Vec<Grant>) =
                grants.drain(..).partition(|grant| grant.app == app);
            *grants = kept;
            gone
        };
        self.save();
        for grant in &removed {
            self.withdraw(grant).await;
        }
        Ok(())
    }

    /// What a visitor's stream to the share `slug` reaches, decided now,
    /// and when the share expires (the stream ends then).
    pub fn resolve(&self, slug: &str) -> Result<ShareTarget, ForwardRefusal> {
        let grant = self
            .grants()
            .iter()
            .find(|grant| grant.slug.as_deref() == Some(slug))
            .cloned()
            .ok_or(ForwardRefusal::NotFound)?;
        if grant.expired(now()) {
            return Err(ForwardRefusal::NotFound);
        }
        let endpoint =
            self.registry
                .get(&grant.app)
                .ok_or_else(|| ForwardRefusal::Unavailable {
                    reason: format!("{} isn't running right now", grant.app),
                })?;
        let holder = endpoint.holder();
        match &grant.holder {
            Some(pinned) if !bmux_ports_model::endpoint::same_holder(pinned, &holder) => {
                return Err(ForwardRefusal::Unavailable {
                    reason: format!(
                        "{} is now a different program; run bmux ports share {} again",
                        grant.app, grant.app
                    ),
                });
            }
            Some(_) => {}
            // A grant from before holders were kept: this one, from now on.
            None => self.adopt(&grant.app, holder),
        }
        if endpoint.sharing == Sharing::Local {
            return Err(ForwardRefusal::Unavailable {
                reason: format!("{} is kept to this machine", grant.app),
            });
        }
        let address = endpoint.connect_address().to_string();
        let target = match endpoint.transport {
            Transport::Tcp => ForwardTarget::Tcp { address },
            Transport::Udp => ForwardTarget::Udp { address },
        };
        Ok(ShareTarget {
            target,
            expires_at: grant.expires_at,
        })
    }

    /// The share at `old_slug` moved to `slug` (`url`): the connections
    /// plugin published it again and the relay answered with another link
    /// (one made with longer tokens, say). The grant follows it, so it is
    /// the link shown, and the one resolved.
    pub fn moved(&self, old_slug: &str, slug: String, url: String) {
        let moved = {
            let mut grants = self.grants();
            grants
                .iter_mut()
                .find(|grant| grant.slug.as_deref() == Some(old_slug))
                .map(|grant| {
                    grant.slug = Some(slug);
                    grant.url = Some(url);
                })
                .is_some()
        };
        if moved {
            self.save();
        }
    }

    /// Pin `app`'s grant, saved before holders were kept, to `holder`.
    fn adopt(&self, app: &AppName, holder: String) {
        let adopted = {
            let mut grants = self.grants();
            grants
                .iter_mut()
                .find(|grant| &grant.app == app && grant.holder.is_none())
                .map(|grant| grant.holder = Some(holder))
                .is_some()
        };
        if adopted {
            self.save();
        }
    }

    /// Republish the saved grants, then withdraw each as it expires, until
    /// the server stops.
    pub async fn run(self: Arc<Self>) {
        let saved = self.list();
        for mut grant in saved {
            match self.publish(&grant).await {
                Ok((slug, url)) => {
                    grant.slug = Some(slug);
                    grant.url = Some(url);
                    let mut grants = self.grants();
                    if let Some(kept) = grants.iter_mut().find(|kept| kept.app == grant.app) {
                        *kept = grant;
                    }
                }
                Err(error) => {
                    switchy_log::warn!(app = %grant.app, error = ?error, "ports.shares.republish_failed");
                }
            }
        }
        self.save();
        loop {
            let now = now();
            let expired: Vec<Grant> = {
                let mut grants = self.grants();
                let (expired, live): (Vec<Grant>, Vec<Grant>) =
                    grants.drain(..).partition(|grant| grant.expired(now));
                *grants = live;
                expired
            };
            if !expired.is_empty() {
                self.save();
                for grant in &expired {
                    self.withdraw(grant).await;
                }
            }
            let next = self
                .grants()
                .iter()
                .filter_map(|grant| grant.expires_at)
                .min();
            let wait = next.map_or(Duration::from_secs(3600), |at| {
                Duration::from_secs(at.saturating_sub(now).max(1))
            });
            switchy_async::select! {
                () = rt::time::sleep(wait) => {}
                () = self.changed.notified() => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_share_lasts_as_asked_and_a_day_on_the_public_relay_by_default() {
        let other = "abc@relay.example.com:4433";
        let after = ShareExpiry::After { seconds: 90 };
        assert_eq!(lifetime(Some(&after), PUBLIC_RELAY), Some(90));
        assert_eq!(lifetime(Some(&after), other), Some(90));
        assert_eq!(lifetime(Some(&ShareExpiry::Never), PUBLIC_RELAY), None);
        assert_eq!(
            lifetime(None, PUBLIC_RELAY),
            Some(PUBLIC_RELAY_DEFAULT_EXPIRY)
        );
        assert_eq!(lifetime(None, other), None);
    }
}
