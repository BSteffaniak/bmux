//! Request admission: who may spend which budget.
//!
//! Anonymous callers (viewers, scanners) are charged per client address and
//! against one shared anonymous ceiling. Callers holding a relay key (the
//! publisher, the metrics scraper) are charged against their own budget, so no
//! amount of anonymous traffic can starve the publisher's heartbeats.
use std::{
    collections::HashMap,
    env,
    net::{IpAddr, Ipv6Addr},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::{sync::Semaphore, time::Instant};

/// Distinct client addresses tracked at once; later ones share one overflow budget.
pub const TRACKED_CLIENTS: usize = 4096;

/// A client address as budgets see it: IPv4 exactly, IPv6 by its /64 (one
/// subscriber usually holds a whole /64, so per-address buckets would not bind).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ClientKey(IpAddr);
impl ClientKey {
    pub fn new(address: IpAddr) -> Self {
        Self(match address {
            IpAddr::V4(v4) => IpAddr::V4(v4),
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6(Ipv6Addr::from(
                    u128::from(v6) & 0xffff_ffff_ffff_ffff_0000_0000_0000_0000,
                )),
            },
        })
    }
}

/// Where the client address comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientAddress {
    /// The TCP peer: correct when clients connect to the relay directly.
    Peer,
    /// `Fly-Client-IP`, which Fly's `http` handler sets on every request it
    /// proxies. Trusted only on Fly (the TCP peer there is always Fly's proxy),
    /// and only while the service keeps that handler (infra/live-terraform/fly.tf).
    FlyClientIp,
}
impl ClientAddress {
    /// `CLIENT_ADDRESS=peer|fly-client-ip`; by default `fly-client-ip` on a Fly
    /// Machine (Fly sets `FLY_APP_NAME` there) and `peer` elsewhere.
    pub fn from_env() -> Result<Self, String> {
        match env::var("CLIENT_ADDRESS").ok().as_deref() {
            Some("peer") => Ok(Self::Peer),
            Some("fly-client-ip") => Ok(Self::FlyClientIp),
            Some(_) => Err("CLIENT_ADDRESS must be peer or fly-client-ip".into()),
            None if env::var_os("FLY_APP_NAME").is_some() => Ok(Self::FlyClientIp),
            None => Ok(Self::Peer),
        }
    }
    /// The key a request is charged to. A missing or malformed header falls back
    /// to the peer, which on Fly is the proxy: such requests share one budget.
    pub fn key(self, peer: IpAddr, fly_client_ip: Option<&str>) -> ClientKey {
        let address = match self {
            Self::Peer => peer,
            Self::FlyClientIp => fly_client_ip
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(peer),
        };
        ClientKey::new(address)
    }
}

/// A token bucket in thousandths of a request, refilled continuously.
#[derive(Clone, Copy, Debug)]
pub struct TokenBucket {
    millis: u64,
    updated: Instant,
    per_second: u64,
    burst: u64,
}
impl TokenBucket {
    pub fn new(per_second: u64, burst: u64) -> Self {
        Self {
            millis: burst.saturating_mul(1000),
            updated: Instant::now(),
            per_second,
            burst,
        }
    }
    fn refill(&mut self, now: Instant) {
        let elapsed = u64::try_from(now.saturating_duration_since(self.updated).as_millis())
            .unwrap_or(u64::MAX);
        self.millis = self
            .millis
            .saturating_add(elapsed.saturating_mul(self.per_second))
            .min(self.burst.saturating_mul(1000));
        self.updated = now;
    }
    /// Spend one token, if there is one.
    pub fn admit(&mut self) -> bool {
        self.admit_at(Instant::now())
    }
    fn admit_at(&mut self, now: Instant) -> bool {
        self.refill(now);
        if self.millis < 1000 {
            return false;
        }
        self.millis -= 1000;
        true
    }
    /// Whether the bucket would be full by `now`: its client has been idle long
    /// enough that forgetting it changes nothing.
    fn idle(&self, now: Instant) -> bool {
        let mut copy = *self;
        copy.refill(now);
        copy.millis >= self.burst.saturating_mul(1000)
    }
}

/// Per-client token buckets in a bounded map.
struct Buckets {
    clients: HashMap<ClientKey, TokenBucket>,
    overflow: TokenBucket,
    per_second: u64,
    burst: u64,
    capacity: usize,
}
impl Buckets {
    fn admit(&mut self, key: ClientKey, now: Instant) -> bool {
        if let Some(bucket) = self.clients.get_mut(&key) {
            return bucket.admit_at(now);
        }
        if self.clients.len() >= self.capacity {
            self.clients.retain(|_, bucket| !bucket.idle(now));
        }
        if self.clients.len() >= self.capacity {
            return self.overflow.admit_at(now);
        }
        let mut bucket = TokenBucket::new(self.per_second, self.burst);
        bucket.updated = now;
        let admitted = bucket.admit_at(now);
        self.clients.insert(key, bucket);
        admitted
    }
}

/// Request budgets and per-client viewer slots.
pub struct Admission {
    pub address: ClientAddress,
    clients: Mutex<Buckets>,
    anonymous: Mutex<TokenBucket>,
    keyed: Mutex<TokenBucket>,
    /// Concurrent requests of keyed callers, apart from the anonymous ones.
    pub keyed_requests: Arc<Semaphore>,
    viewers: Mutex<HashMap<ClientKey, usize>>,
    viewers_per_client: usize,
}
/// Budgets, in requests per second and burst.
#[derive(Clone, Copy, Debug)]
pub struct Budgets {
    pub per_client: (u64, u64),
    pub anonymous: (u64, u64),
    pub keyed: (u64, u64),
    pub viewers_per_client: usize,
}
impl Default for Budgets {
    fn default() -> Self {
        Self {
            per_client: (8, 16),
            anonymous: (128, 256),
            keyed: (32, 64),
            viewers_per_client: 16,
        }
    }
}
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
impl Admission {
    pub fn new(address: ClientAddress, budgets: Budgets) -> Self {
        let (per_second, burst) = budgets.per_client;
        Self {
            address,
            clients: Mutex::new(Buckets {
                clients: HashMap::new(),
                overflow: TokenBucket::new(per_second, burst),
                per_second,
                burst,
                capacity: TRACKED_CLIENTS,
            }),
            anonymous: Mutex::new(TokenBucket::new(budgets.anonymous.0, budgets.anonymous.1)),
            keyed: Mutex::new(TokenBucket::new(budgets.keyed.0, budgets.keyed.1)),
            keyed_requests: Arc::new(Semaphore::new(4)),
            viewers: Mutex::new(HashMap::new()),
            viewers_per_client: budgets.viewers_per_client,
        }
    }
    /// Charge an anonymous request to its client and to the anonymous ceiling.
    pub fn admit_anonymous(&self, key: ClientKey) -> bool {
        lock(&self.clients).admit(key, Instant::now()) && lock(&self.anonymous).admit()
    }
    /// Charge a request that presented a valid relay key.
    pub fn admit_keyed(&self) -> bool {
        lock(&self.keyed).admit()
    }
    /// Take one of the client's viewer slots, released when the slot drops.
    pub fn viewer(self: &Arc<Self>, key: ClientKey) -> Option<ViewerSlot> {
        let mut viewers = lock(&self.viewers);
        let count = viewers.entry(key).or_insert(0);
        if *count >= self.viewers_per_client {
            return None;
        }
        *count += 1;
        Some(ViewerSlot {
            admission: self.clone(),
            key,
        })
    }
    #[cfg(test)]
    pub fn tracked_clients(&self) -> usize {
        lock(&self.clients).clients.len()
    }
}
/// One client's claim on a viewer connection.
pub struct ViewerSlot {
    admission: Arc<Admission>,
    key: ClientKey,
}
impl Drop for ViewerSlot {
    fn drop(&mut self) {
        let mut viewers = lock(&self.admission.viewers);
        if let Some(count) = viewers.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                viewers.remove(&self.key);
            }
        }
    }
}

/// How often a viewer may ask for a full snapshot again.
pub fn repair_budget() -> TokenBucket {
    TokenBucket::new(1, 4)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn ipv6_is_bucketed_by_64_and_mapped_v4_by_address() {
        assert_eq!(
            ClientKey::new(ip("2001:db8:1:2:aaaa::1")),
            ClientKey::new(ip("2001:db8:1:2:bbbb::2"))
        );
        assert_ne!(
            ClientKey::new(ip("2001:db8:1:2::1")),
            ClientKey::new(ip("2001:db8:1:3::1"))
        );
        assert_eq!(
            ClientKey::new(ip("::ffff:192.0.2.1")),
            ClientKey::new(ip("192.0.2.1"))
        );
        assert_ne!(
            ClientKey::new(ip("192.0.2.1")),
            ClientKey::new(ip("192.0.2.2"))
        );
    }

    #[test]
    fn fly_client_ip_is_used_only_when_trusted() {
        let proxy = ip("172.16.0.1");
        assert_eq!(
            ClientAddress::Peer.key(proxy, Some("192.0.2.7")),
            ClientKey::new(proxy)
        );
        assert_eq!(
            ClientAddress::FlyClientIp.key(proxy, Some("192.0.2.7")),
            ClientKey::new(ip("192.0.2.7"))
        );
        assert_eq!(
            ClientAddress::FlyClientIp.key(proxy, Some("not an address")),
            ClientKey::new(proxy)
        );
        assert_eq!(
            ClientAddress::FlyClientIp.key(proxy, None),
            ClientKey::new(proxy)
        );
    }

    #[test]
    fn token_bucket_bursts_then_refills() {
        let start = Instant::now();
        let mut bucket = TokenBucket::new(2, 3);
        bucket.updated = start;
        assert!(bucket.admit_at(start));
        assert!(bucket.admit_at(start));
        assert!(bucket.admit_at(start));
        assert!(!bucket.admit_at(start));
        assert!(bucket.admit_at(start + Duration::from_millis(500)));
        assert!(!bucket.admit_at(start + Duration::from_millis(500)));
        assert!(bucket.idle(start + Duration::from_secs(10)));
    }

    #[test]
    fn one_client_cannot_spend_another_clients_budget() {
        let admission = Admission::new(
            ClientAddress::Peer,
            Budgets {
                per_client: (1, 2),
                anonymous: (1000, 1000),
                keyed: (1, 1),
                viewers_per_client: 1,
            },
        );
        let attacker = ClientKey::new(ip("198.51.100.1"));
        let viewer = ClientKey::new(ip("198.51.100.2"));
        assert!(admission.admit_anonymous(attacker));
        assert!(admission.admit_anonymous(attacker));
        assert!(!admission.admit_anonymous(attacker));
        assert!(admission.admit_anonymous(viewer));
        // Keyed callers have their own budget.
        assert!(admission.admit_keyed());
    }

    #[test]
    fn tracked_clients_are_bounded_and_overflow_shares_one_budget() {
        let admission = Admission::new(
            ClientAddress::Peer,
            Budgets {
                per_client: (1, 1),
                anonymous: (1_000_000, 1_000_000),
                keyed: (1, 1),
                viewers_per_client: 1,
            },
        );
        for n in 0..u32::try_from(TRACKED_CLIENTS).unwrap() {
            let address = IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + n));
            assert!(admission.admit_anonymous(ClientKey::new(address)));
        }
        assert_eq!(admission.tracked_clients(), TRACKED_CLIENTS);
        let late = |last: u8| ClientKey::new(ip(&format!("203.0.113.{last}")));
        assert!(admission.admit_anonymous(late(1)));
        assert!(!admission.admit_anonymous(late(2)));
        assert_eq!(admission.tracked_clients(), TRACKED_CLIENTS);
    }

    #[test]
    fn viewer_slots_are_per_client_and_released_on_drop() {
        let admission = Arc::new(Admission::new(
            ClientAddress::Peer,
            Budgets {
                viewers_per_client: 2,
                ..Budgets::default()
            },
        ));
        let client = ClientKey::new(ip("192.0.2.1"));
        let first = admission.viewer(client).unwrap();
        let _second = admission.viewer(client).unwrap();
        assert!(admission.viewer(client).is_none());
        assert!(admission.viewer(ClientKey::new(ip("192.0.2.2"))).is_some());
        drop(first);
        assert!(admission.viewer(client).is_some());
    }
}
