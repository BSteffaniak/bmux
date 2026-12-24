//! Ports for test programs that must be told where to listen before they start.
//!
//! Asking the system for a free port and releasing it again is a race: until the
//! program under test binds it, another test's server may be given the same one, and
//! then answers in its place.
use std::fs::File;
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::ops::Range;
use std::sync::Mutex;

/// Below the ports the supported systems hand out by themselves (Linux from 32768,
/// macOS and Windows from 49152), so a socket bound to port 0 never gets one of these.
/// No test names a port in this range.
const PORTS: Range<u16> = 20_000..30_000;

/// The lock of every port this process has reserved, held until it ends.
static RESERVED: Mutex<Vec<File>> = Mutex::new(Vec::new());

/// A loopback port, for TCP or UDP, that no other test is given until this process
/// ends, and that nothing holds now. A program may bind it, stop and bind it again.
///
/// # Panics
/// When every port is taken, or the directory for the locks can't be used.
#[must_use]
pub fn reserve() -> u16 {
    let user = std::env::var("USER").unwrap_or_default();
    let locks = bmux_test_tmp::root().join(format!("bmux-test-ports-{user}"));
    std::fs::create_dir_all(&locks)
        .unwrap_or_else(|error| panic!("create {}: {error}", locks.display()));
    let count = PORTS.end - PORTS.start;
    // Start anywhere, so processes seldom ask for the same one.
    let start = u16::try_from(RandomState::new().build_hasher().finish() % u64::from(count))
        .expect("less than the number of ports");
    (0..count)
        .map(|offset| PORTS.start + (start + offset) % count)
        .find(|port| {
            let path = locks.join(port.to_string());
            let lock = File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .unwrap_or_else(|error| panic!("open {}: {error}", path.display()));
            if lock.try_lock().is_err() || !unused(*port) {
                return false;
            }
            RESERVED.lock().expect("reserved ports").push(lock);
            true
        })
        .expect("a port no test has reserved")
}

/// Whether nothing holds `port` on loopback, for TCP and UDP.
fn unused(port: u16) -> bool {
    let address = (Ipv4Addr::LOCALHOST, port);
    TcpListener::bind(address).is_ok() && UdpSocket::bind(address).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_is_given_once_and_can_be_bound_again_and_again() {
        let ports: std::collections::BTreeSet<u16> = (0..100).map(|_| reserve()).collect();
        assert_eq!(ports.len(), 100);
        for port in ports {
            assert!(PORTS.contains(&port), "{port}");
            for _ in 0..2 {
                drop(TcpListener::bind((Ipv4Addr::LOCALHOST, port)).expect("bind it"));
            }
        }
    }

    #[test]
    fn a_port_in_use_is_not_given() {
        let held = reserve();
        assert!(unused(held));
        let _server = TcpListener::bind((Ipv4Addr::LOCALHOST, held)).expect("bind it");
        assert!(!unused(held));
    }

    #[test]
    fn the_system_hands_out_none_of_them() {
        for _ in 0..200 {
            let given = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
                .and_then(|listener| listener.local_addr())
                .expect("a port of the system's choice")
                .port();
            assert!(!PORTS.contains(&given), "{given}");
        }
    }
}
