//! What a host remembers about its devices, across power cuts and kills.
//!
//! A host pairs, revokes and re-roles devices while its machine loses power, or bmux is killed,
//! in the middle of whatever it was writing. Once it is back, every change it acknowledged is
//! there, the interrupted one happened whole or not at all, and the host is still the same host.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use bmux_remote_transport::{
    identity::{HostKey, HostLock},
    storage,
    trust::{Device, DeviceState, RevokedBy, Role, TrustStore},
};
/// Linked for the simulations' `getrandom` backend.
use remote as _;
use switchy_fs::simulator::{
    CrashPolicy, Fault, Filesystem, set_operation_hook, sync, with_filesystem,
};
use switchy_simulation::{Context, with_context};

const STATE: &str = "/home/host/state";

fn below(bound: u64) -> u64 {
    switchy_simulation::stream("trust-test")
        .lock()
        .unwrap()
        .below(bound)
}

/// A process that ends at some operation on its disk, with its machine or alone: from then on
/// every operation fails, as nothing of it runs any more.
struct Life {
    disk: Arc<Filesystem>,
    end: CrashPolicy,
    /// Operations until the end; none left once it came.
    left: Arc<AtomicU64>,
}

impl Life {
    /// Until the `after`th operation from now.
    fn of(disk: &Arc<Filesystem>, after: u64) -> Self {
        let end = if below(2) == 0 {
            CrashPolicy::power_loss()
        } else {
            CrashPolicy::process_crash()
        };
        let left = Arc::new(AtomicU64::new(after));
        let (counted, cut) = (Arc::clone(&left), Arc::clone(disk));
        set_operation_hook(Some(Arc::new(move |class| {
            match counted.load(Ordering::Relaxed) {
                0 => cut.inject_fault(class, Fault::Io),
                1 => {
                    counted.store(0, Ordering::Relaxed);
                    cut.crash(&end);
                    cut.inject_fault(class, Fault::Io);
                }
                more => counted.store(more - 1, Ordering::Relaxed),
            }
        })));
        Self {
            disk: Arc::clone(disk),
            end,
            left,
        }
    }

    fn is_over(&self) -> bool {
        self.left.load(Ordering::Relaxed) == 0
    }
}

impl Drop for Life {
    fn drop(&mut self) {
        set_operation_hook(None);
        self.disk.clear_injected_faults();
        self.disk.crash(&self.end);
    }
}

struct Host {
    key: HostKey,
    trust: TrustStore,
    _lock: HostLock,
}

impl Host {
    fn start() -> bmux_error::Result<Self> {
        let state = Path::new(STATE);
        let lock = HostLock::acquire(state)?;
        let key = HostKey::load_or_create(state)?;
        let trust = TrustStore::open(&storage::connections_dir(state)?)?;
        Ok(Self {
            key,
            trust,
            _lock: lock,
        })
    }

    fn devices(&self) -> BTreeMap<String, Device> {
        self.trust
            .list()
            .into_iter()
            .map(|device| (device.key.clone(), device))
            .collect()
    }

    /// One change to `key`, picked by its state.
    fn change(&self, key: &str) -> bmux_error::Result<Device> {
        match self.trust.get(key).map(|device| device.state) {
            None | Some(DeviceState::Revoked) => {
                self.trust.stage_pending(key, "phone", Role::ViewOnly)
            }
            Some(DeviceState::Pending) => self.trust.activate(key),
            Some(DeviceState::Active) if below(2) == 0 => self.trust.revoke(key, RevokedBy::Owner),
            Some(DeviceState::Active) => self.trust.set_role(key, Role::Full),
        }
    }
}

/// `found` is `known`, but for the interrupted change to `key`: made whole, or not at all.
fn check(known: &BTreeMap<String, Device>, found: &BTreeMap<String, Device>, key: Option<&str>) {
    for name in known.keys().chain(found.keys()) {
        let (before, after) = (known.get(name), found.get(name));
        if before == after {
            continue;
        }
        assert_eq!(
            Some(name.as_str()),
            key,
            "lost or changed: {before:?} became {after:?}"
        );
        let after = after.expect("an interrupted change removes nothing");
        let revision = before.map_or(0, |device| device.revision);
        assert_eq!(after.revision, revision + 1, "{before:?} became {after:?}");
    }
}

fn lives(seed: u64) {
    let disk = Arc::new(Filesystem::new());
    with_filesystem(&disk, || {
        // The home directory was there long before bmux.
        sync::create_dir_all("/home/host").unwrap();
        for directory in ["/", "/home"] {
            sync::sync_directory(directory).unwrap();
        }
        let mut known = BTreeMap::new();
        let mut interrupted: Option<String> = None;
        let mut identity = None;
        for _ in 0..20 {
            // Some end while the host starts.
            // Often in its first steps, which matter most the first time.
            let operations = if below(3) == 0 { 12 } else { 150 };
            let life = Life::of(&disk, 1 + below(operations));
            let started = Host::start();
            if life.is_over() {
                continue;
            }
            let host = started.expect("only its end keeps a host from starting");
            check(&known, &host.devices(), interrupted.take().as_deref());
            assert_eq!(
                *identity.get_or_insert_with(|| host.key.public()),
                host.key.public(),
                "seed {seed}: another host"
            );
            known = host.devices();
            loop {
                let key = format!("device-{}", below(3));
                let changed = host.change(&key);
                if life.is_over() {
                    // It may have finished just before, but told nobody.
                    interrupted = Some(key);
                    break;
                }
                changed.expect("only its end fails a change");
                known = host.devices();
            }
        }
        let host = Host::start().expect("starts once nothing stops it");
        check(&known, &host.devices(), interrupted.as_deref());
    });
}

#[test]
fn acknowledged_changes_survive_power_cuts_and_kills() {
    for seed in 0..400 {
        let run = Context::new(seed);
        run.begin_run();
        with_context(run, || lives(seed));
    }
}
