//! Public links to apps: `bmux ports share api` (see
//! [`bmux_ports_model::grants`] and the connections plugin's `share-links`).
//!
//! A share is a grant this plugin keeps: the app, the relay, the secret its
//! link is made from and an optional expiry. Sharing an app publishes its
//! grant on the relay through the connections plugin, which keeps the relay
//! connection and asks this plugin (`share-targets`) what each visitor's
//! stream reaches. That answer is decided here, on every stream: the grant
//! must exist and not have expired, and the app must be running. So
//! `unshare` and expiry stop a link at once, whatever the relay does.
//!
//! Grants are saved, and republished when the server starts; each is
//! withdrawn from the relay when it expires. Sharing the same app again
//! keeps its secret, so its link stays the same.
use crate::declaration::requires::share_links;
use crate::registry::Registry;
use bmux_connections_plugin_api::forward_targets::{ForwardRefusal, ForwardTarget};
use bmux_plugin_sdk::PluginHostServices;
use bmux_plugin_sdk::rt;
use bmux_ports_model::grants::{Grant, Store};
use bmux_ports_model::{Label, Transport};
use bmux_ports_plugin_api::ports_types::{Share, ShareError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// bmux's public relay: links are `https://<app>-<id>.bmux.io/`.
pub const PUBLIC_RELAY: &str =
    "18298d32eaaf394f9694a681907631f5d8d61aab6f2d4193b1db497567a5aceb@relay.bmux.io:4433";

/// How long a share on the public relay lasts when no `--for` is given: a
/// link nobody remembers shouldn't stay open on the internet.
pub const PUBLIC_RELAY_DEFAULT_EXPIRY: u64 = 24 * 60 * 60;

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
                grant.app.to_string(),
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

    /// Share `app`, until `expires_in` seconds from now when given.
    pub async fn share(&self, app: &Label, expires_in: Option<u64>) -> Result<Share, ShareError> {
        let relay = self.relay.clone().ok_or(ShareError::NotConfigured)?;
        if self.registry.get(app).is_none() {
            return Err(ShareError::NoSuchApp {
                name: app.to_string(),
            });
        }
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
        });
        let expires_in = expires_in
            .or_else(|| (grant.relay == PUBLIC_RELAY).then_some(PUBLIC_RELAY_DEFAULT_EXPIRY));
        grant.expires_at = expires_in.map(|seconds| now().saturating_add(seconds));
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

    /// Stop sharing `app`.
    pub async fn unshare(&self, app: &Label) -> Result<(), ShareError> {
        let removed: Vec<Grant> = {
            let mut grants = self.grants();
            let (gone, kept): (Vec<Grant>, Vec<Grant>) =
                grants.drain(..).partition(|grant| &grant.app == app);
            *grants = kept;
            gone
        };
        if removed.is_empty() {
            return Err(ShareError::NotShared {
                name: app.to_string(),
            });
        }
        self.save();
        for grant in &removed {
            self.withdraw(grant).await;
        }
        Ok(())
    }

    /// What a visitor's stream to the share `slug` reaches, decided now.
    pub fn resolve(&self, slug: &str) -> Result<ForwardTarget, ForwardRefusal> {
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
        let address = endpoint.connect_address().to_string();
        Ok(match endpoint.transport {
            Transport::Tcp => ForwardTarget::Tcp { address },
            Transport::Udp => ForwardTarget::Udp { address },
        })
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
