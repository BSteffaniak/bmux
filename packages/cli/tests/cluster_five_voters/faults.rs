//! Switches the faults of one running server (`faults.c`, preloaded into it).
use std::fs::File;
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// `PEERS` in `faults.c`. A node's number is the last part of its address.
pub const PEERS: u8 = 16;

// Offsets in `struct faults`.
const DISK_FULL: u64 = 0;
const SYNC_DELAY_MS: u64 = 4;
const SEND_DELAY_US: u64 = 8;
const LOSS_PER_MILLION: u64 = 12;
const CUT: u64 = 16;
const DROPPED: u64 = CUT + 4 * PEERS as u64;
const REFUSED: u64 = DROPPED + 4;
const SLOWED: u64 = DROPPED + 8;
const DELAYED: u64 = DROPPED + 12;
const SENT_BYTES: u64 = DROPPED + 16;
const SENT_DATAGRAMS: u64 = SENT_BYTES + 8;
const LENGTH: u64 = SENT_DATAGRAMS + 8;

/// How often each fault struck a server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Struck {
    pub dropped: u32,
    pub refused: u32,
    pub slowed: u32,
    pub delayed: u32,
}

#[derive(Debug)]
pub struct Faults {
    control: File,
    path: PathBuf,
}

/// The address node `number` binds, which its peers know it by.
#[must_use]
pub fn address(number: u8) -> IpAddr {
    assert!((1..PEERS).contains(&number), "no node {number}");
    IpAddr::V4(Ipv4Addr::new(127, 0, 77, number))
}

/// `faults.c`, compiled once per test process.
fn library() -> &'static Path {
    static LIBRARY: OnceLock<PathBuf> = OnceLock::new();
    LIBRARY.get_or_init(|| {
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/cluster_five_voters")
            .join("faults.c");
        let library = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cluster-faults.so");
        let own = library.with_extension(format!("{}.so", std::process::id()));
        let compiler = std::env::var_os("CC").unwrap_or_else(|| "cc".into());
        let compiled = std::process::Command::new(compiler)
            .args(["-O2", "-Wall", "-Wextra", "-Werror", "-shared", "-fPIC"])
            .arg(&source)
            .arg("-o")
            .arg(&own)
            .output()
            .expect("run the C compiler");
        crate::support::assert_success(&compiled, "compile the fault library");
        // In one step: another test process may load it now.
        std::fs::rename(&own, &library).expect("publish the fault library");
        library
    })
}

impl Faults {
    /// No faults yet, for a server whose files are under `root`.
    #[must_use]
    pub fn new(root: &Path) -> Self {
        let path = root.join("faults");
        let control = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("create the fault switches");
        control.set_len(LENGTH).expect("size the fault switches");
        Self { control, path }
    }

    /// What the server's environment needs for the faults to reach it.
    #[must_use]
    pub fn variables(&self) -> Vec<(&'static str, std::ffi::OsString)> {
        let root = self.path.parent().expect("a file in the root");
        vec![
            ("LD_PRELOAD", library().into()),
            ("BMUX_TEST_FAULTS", self.path.clone().into()),
            ("BMUX_TEST_FAULTS_ROOT", root.into()),
        ]
    }

    fn set(&self, at: u64, value: u32) {
        self.control
            .write_all_at(&value.to_ne_bytes(), at)
            .expect("switch a fault");
    }

    fn count(&self, at: u64) -> u32 {
        let mut value = [0; 4];
        self.control
            .read_exact_at(&mut value, at)
            .expect("read a fault counter");
        u32::from_ne_bytes(value)
    }

    fn total(&self, at: u64) -> u64 {
        let mut value = [0; 8];
        self.control
            .read_exact_at(&mut value, at)
            .expect("read a traffic counter");
        u64::from_ne_bytes(value)
    }

    /// Lose what this server sends to node `peer`.
    pub fn cut(&self, peer: u8, on: bool) {
        self.set(CUT + 4 * u64::from(peer), u32::from(on));
    }

    pub fn disk_full(&self, on: bool) {
        self.set(DISK_FULL, u32::from(on));
    }

    /// Make every flush to disk take this much longer.
    pub fn sync_delay_ms(&self, delay: u32) {
        self.set(SYNC_DELAY_MS, delay);
    }

    /// Hold what this server sends for `delay_us`, and lose some of it.
    pub fn link(&self, delay_us: u32, loss_per_million: u32) {
        self.set(SEND_DELAY_US, delay_us);
        self.set(LOSS_PER_MILLION, loss_per_million);
    }

    /// End every fault but a link's delay and loss.
    pub fn heal(&self) {
        self.disk_full(false);
        self.sync_delay_ms(0);
        for peer in 0..PEERS {
            self.cut(peer, false);
        }
    }

    #[must_use]
    pub fn struck(&self) -> Struck {
        Struck {
            dropped: self.count(DROPPED),
            refused: self.count(REFUSED),
            slowed: self.count(SLOWED),
            delayed: self.count(DELAYED),
        }
    }

    /// Bytes of datagrams this server sent its peers so far.
    #[must_use]
    pub fn sent_bytes(&self) -> u64 {
        self.total(SENT_BYTES)
    }
}
