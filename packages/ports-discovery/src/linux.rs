//! Listening sockets and children of chosen processes, through `/proc`.
//!
//! A tree is walked through each task's `children` file; a process's sockets
//! are the `socket:[inode]` links in its `fd` directory, matched against the
//! listening rows of `/proc/net/tcp` and `/proc/net/tcp6` (read once per
//! lookup). The parsers are plain text functions, compiled and tested on
//! every system; only the entry points touch `/proc`.
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// `TCP_LISTEN` in the `st` column.
const LISTEN: &str = "0A";

/// The listening rows of a `/proc/net/tcp` (`v6 = false`) or `tcp6` table,
/// by socket inode.
pub fn parse_listening(table: &str, v6: bool) -> HashMap<u64, SocketAddr> {
    table
        .lines()
        .skip(1)
        .filter_map(|row| {
            let mut columns = row.split_whitespace();
            let local = columns.nth(1)?;
            let state = columns.nth(1)?;
            if state != LISTEN {
                return None;
            }
            // tx/rx queue, timer, retransmits, uid, timeout, then the inode.
            let inode = columns.nth(5)?.parse().ok()?;
            Some((inode, parse_address(local, v6)?))
        })
        .collect()
}

/// `0100007F:1F90` (IPv4) or 32 hex digits and a port (IPv6): each 32-bit
/// word of the address as the kernel holds it, printed as a host-order
/// number, then the port in hex.
fn parse_address(text: &str, v6: bool) -> Option<SocketAddr> {
    let (address, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let words: Vec<u32> = address
        .as_bytes()
        .chunks(8)
        .map(|chunk| u32::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok())
        .collect::<Option<_>>()?;
    let ip = match (v6, words.as_slice()) {
        (false, [word]) => IpAddr::V4(Ipv4Addr::from(word.to_ne_bytes())),
        (true, [a, b, c, d]) => {
            let mut bytes = [0; 16];
            for (slot, word) in bytes.chunks_mut(4).zip([a, b, c, d]) {
                slot.copy_from_slice(&word.to_ne_bytes());
            }
            IpAddr::V6(Ipv6Addr::from(bytes))
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// The inode of an `fd` link target `socket:[12345]`.
pub fn socket_inode(target: &str) -> Option<u64> {
    target
        .strip_prefix("socket:[")?
        .strip_suffix(']')?
        .parse()
        .ok()
}

/// The pids in a task's `children` file (`"12 34 "`).
pub fn parse_children(text: &str) -> Vec<u32> {
    text.split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect()
}

#[cfg(target_os = "linux")]
pub use system::{children, listening, listening_table};

#[cfg(target_os = "linux")]
mod system {
    use super::{parse_children, parse_listening, socket_inode};
    use crate::Listening;
    use std::collections::HashMap;
    use std::net::SocketAddr;

    /// The children of `pid`, across all its threads.
    pub fn children(pid: u32) -> Vec<u32> {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return Vec::new();
        };
        tasks
            .flatten()
            .filter_map(|task| std::fs::read_to_string(task.path().join("children")).ok())
            .flat_map(|text| parse_children(&text))
            .collect()
    }

    /// Every listening TCP socket in this network namespace, by inode.
    pub fn listening_table() -> HashMap<u64, SocketAddr> {
        let mut table = HashMap::new();
        for (path, v6) in [("/proc/net/tcp", false), ("/proc/net/tcp6", true)] {
            if let Ok(text) = std::fs::read_to_string(path) {
                table.extend(parse_listening(&text, v6));
            }
        }
        table
    }

    /// The listening sockets of `table` that `pid` holds.
    pub fn listening(pid: u32, table: &HashMap<u64, SocketAddr>) -> Vec<Listening> {
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            return Vec::new();
        };
        fds.flatten()
            .filter_map(|fd| std::fs::read_link(fd.path()).ok())
            .filter_map(|target| socket_inode(target.to_str()?))
            .filter_map(|inode| table.get(&inode).copied())
            .map(|address| Listening { pid, address })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured on x86_64 Linux: a server on 0.0.0.0:3000, one on
    // 127.0.0.1:8080, and an established connection.
    const TCP: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 41321 1 0000000000000000 100 0 0 10 0
   1: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 41400 1 0000000000000000 100 0 0 10 0
   2: 0100007F:1F90 0100007F:D4B2 01 00000000:00000000 00:00000000 00000000  1000        0 41500 1 0000000000000000 20 4 30 10 -1
";

    // `[::]:5173` and `[::1]:9000`.
    const TCP6: &str = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000000000000:1435 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 52001 1 0000000000000000 100 0 0 10 0
   1: 00000000000000000000000001000000:2328 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 52002 1 0000000000000000 100 0 0 10 0
";

    #[test]
    fn listening_rows_parse_with_their_inodes() {
        // The captures are little-endian; the parser reads host order.
        if cfg!(target_endian = "big") {
            return;
        }
        let v4 = parse_listening(TCP, false);
        assert_eq!(v4.len(), 2, "{v4:?}");
        assert_eq!(v4[&41321], "0.0.0.0:3000".parse().unwrap());
        assert_eq!(v4[&41400], "127.0.0.1:8080".parse().unwrap());
        let v6 = parse_listening(TCP6, true);
        assert_eq!(v6[&52001], "[::]:5173".parse().unwrap());
        assert_eq!(v6[&52002], "[::1]:9000".parse().unwrap());
        assert!(parse_listening("header only\n", false).is_empty());
        assert!(parse_listening("h\n 0: zz:zz 0:0 0A a b c d e f 1\n", false).is_empty());
    }

    #[test]
    fn socket_links_and_children_parse() {
        assert_eq!(socket_inode("socket:[41321]"), Some(41321));
        assert_eq!(socket_inode("pipe:[41321]"), None);
        assert_eq!(socket_inode("/dev/null"), None);
        assert_eq!(parse_children("12 34 \n"), [12, 34]);
        assert_eq!(parse_children(""), [] as [u32; 0]);
    }
}
