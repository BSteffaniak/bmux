//! Listening sockets and children of chosen processes, through `libproc`.
//!
//! `proc_listchildpids` walks a tree from its root, `PROC_PIDLISTFDS` lists a
//! process's descriptors and `PROC_PIDFDSOCKETINFO` describes one socket, so a
//! tree costs a few calls per process in it, whatever else runs on the
//! machine. The socket record is `struct socket_fdinfo` from
//! `<sys/proc_info.h>`, declared here only as far as the fields read; the
//! kernel reports how many bytes it wrote, and a record of any other size is
//! refused rather than misread.
use super::Listening;
use std::ffi::{c_int, c_short, c_uchar, c_uint, c_ushort, c_void};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

const PROC_PIDFDSOCKETINFO: c_int = 3;
const IPPROTO_TCP: c_int = 6;
const AF_INET: c_int = 2;
const AF_INET6: c_int = 30;
/// `TSI_S_LISTEN` from `<netinet/tcp_fsm.h>`.
const TCP_LISTEN: c_int = 1;
/// `INI_IPV6` from `<netinet/in_pcb.h>`: the address is in the v6 slot.
const INI_IPV6: u8 = 0x2;

/// The children of `pid`.
pub fn children(pid: u32) -> Vec<u32> {
    let Ok(pid) = c_int::try_from(pid) else {
        return Vec::new();
    };
    // Size the buffer generously: children can start between two calls.
    let mut capacity = 64;
    loop {
        let mut buffer: Vec<c_int> = vec![0; capacity];
        let bytes = c_int::try_from(capacity * size_of::<c_int>()).unwrap_or(c_int::MAX);
        // SAFETY: `buffer` holds `bytes` bytes of writable `c_int`s.
        let written = unsafe { libc::proc_listchildpids(pid, buffer.as_mut_ptr().cast(), bytes) };
        let Ok(count) = usize::try_from(written) else {
            return Vec::new();
        };
        // The call returns a count of pids, not bytes, on current releases;
        // treat a full buffer as possibly truncated and retry larger.
        if count < capacity {
            buffer.truncate(count);
            return buffer
                .into_iter()
                .filter_map(|child| u32::try_from(child).ok())
                .filter(|&child| child != 0)
                .collect();
        }
        if capacity >= 1 << 16 {
            return Vec::new();
        }
        capacity *= 4;
    }
}

/// The listening TCP sockets `pid` holds.
pub fn listening(pid: u32) -> Vec<Listening> {
    let Ok(cpid) = c_int::try_from(pid) else {
        return Vec::new();
    };
    socket_descriptors(cpid)
        .into_iter()
        .filter_map(|fd| listening_address(cpid, fd))
        .map(|address| Listening { pid, address })
        .collect()
}

/// The descriptors of `pid` that are sockets.
fn socket_descriptors(pid: c_int) -> Vec<c_int> {
    // SAFETY: a null buffer asks for the size needed.
    let needed =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    let Ok(needed) = usize::try_from(needed) else {
        return Vec::new();
    };
    // Room for descriptors opened since.
    let count = needed / size_of::<libc::proc_fdinfo>() + 16;
    let mut fds: Vec<libc::proc_fdinfo> = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        };
        count
    ];
    let bytes = c_int::try_from(count * size_of::<libc::proc_fdinfo>()).unwrap_or(c_int::MAX);
    // SAFETY: `fds` holds `bytes` bytes of writable `proc_fdinfo`s.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            bytes,
        )
    };
    let Ok(written) = usize::try_from(written) else {
        return Vec::new();
    };
    fds.truncate(written / size_of::<libc::proc_fdinfo>());
    fds.into_iter()
        .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
        .map(|fd| fd.proc_fd)
        .collect()
}

/// The local address of descriptor `fd` of `pid` when it is a listening TCP
/// socket.
fn listening_address(pid: c_int, fd: c_int) -> Option<SocketAddr> {
    let mut info = std::mem::MaybeUninit::<SocketFdInfo>::zeroed();
    let size = c_int::try_from(size_of::<SocketFdInfo>()).ok()?;
    // SAFETY: `info` is `size` writable bytes; the kernel writes at most that.
    let written = unsafe {
        libc::proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDSOCKETINFO,
            info.as_mut_ptr().cast::<c_void>(),
            size,
        )
    };
    // A record of another size is another layout: never read it.
    if written != size {
        return None;
    }
    // SAFETY: the kernel filled the whole record; every bit pattern is valid
    // for its plain integer fields.
    let info = unsafe { info.assume_init() };
    let socket = info.psi;
    if socket.soi_protocol != IPPROTO_TCP {
        return None;
    }
    // SAFETY: `soi_kind` is a TCP socket, so the union holds `pri_tcp`.
    let tcp = unsafe { socket.soi_proto.pri_tcp };
    if tcp.tcpsi_state != TCP_LISTEN {
        return None;
    }
    let inet = tcp.tcpsi_ini;
    // The port is stored in network order in the low 16 bits.
    let port = u16::from_be(u16::try_from(inet.insi_lport & 0xffff).ok()?);
    // SAFETY: both union members are plain bytes.
    let ip = match socket.soi_family {
        AF_INET => IpAddr::V4(Ipv4Addr::from(u32::from_be(unsafe {
            inet.insi_laddr.ina_46.i46a_addr4
        }))),
        AF_INET6 if inet.insi_vflag & INI_IPV6 != 0 => {
            IpAddr::V6(Ipv6Addr::from(unsafe { inet.insi_laddr.ina_6 }))
        }
        AF_INET6 => IpAddr::V6(
            Ipv4Addr::from(u32::from_be(unsafe { inet.insi_laddr.ina_46.i46a_addr4 }))
                .to_ipv6_mapped(),
        ),
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

// `struct socket_fdinfo` and what it contains, from `<sys/proc_info.h>`.

#[repr(C)]
#[derive(Clone, Copy)]
struct SocketFdInfo {
    pfi: ProcFileInfo,
    psi: SocketInfo,
}

// The field names are the header's, prefixes included.
#[allow(clippy::struct_field_names)]
#[repr(C)]
#[derive(Clone, Copy)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
}

// The field names are the header's, prefixes included.
#[allow(clippy::struct_field_names)]
#[repr(C)]
#[derive(Clone, Copy)]
struct VinfoStat {
    vst_dev: u32,
    vst_mode: u16,
    vst_nlink: u16,
    vst_ino: u64,
    vst_uid: c_uint,
    vst_gid: c_uint,
    vst_times: [i64; 8],
    vst_size: i64,
    vst_blocks: i64,
    vst_blksize: i32,
    vst_flags: u32,
    vst_gen: u32,
    vst_rdev: u32,
    vst_qspare: [i64; 2],
}

// The field names are the header's, prefixes included.
#[allow(clippy::struct_field_names)]
#[repr(C)]
#[derive(Clone, Copy)]
struct SockbufInfo {
    sbi_cc: u32,
    sbi_hiwat: u32,
    sbi_mbcnt: u32,
    sbi_mbmax: u32,
    sbi_lowat: u32,
    sbi_flags: c_short,
    sbi_timeo: c_short,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SocketInfo {
    soi_stat: VinfoStat,
    soi_so: u64,
    soi_pcb: u64,
    soi_type: c_int,
    soi_protocol: c_int,
    soi_family: c_int,
    soi_options: c_short,
    soi_linger: c_short,
    soi_state: c_short,
    soi_qlen: c_short,
    soi_incqlen: c_short,
    soi_qlimit: c_short,
    soi_timeo: c_short,
    soi_error: c_ushort,
    soi_oobmark: u32,
    soi_rcv: SockbufInfo,
    soi_snd: SockbufInfo,
    soi_kind: c_int,
    rfu_1: u32,
    soi_proto: SocketProto,
}

/// The protocol-specific part; its size is that of its largest member
/// (`un_sockinfo`, two 255-byte addresses and two pointers).
#[repr(C)]
#[derive(Clone, Copy)]
union SocketProto {
    pri_in: InSockInfo,
    pri_tcp: TcpSockInfo,
    align: [u64; 66],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct In4In6Addr {
    i46a_pad32: [c_uint; 3],
    i46a_addr4: c_uint,
}

#[repr(C)]
#[derive(Clone, Copy)]
union InAddr46 {
    ina_46: In4In6Addr,
    ina_6: [u8; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InSockInfo {
    insi_fport: c_int,
    insi_lport: c_int,
    insi_gencnt: u64,
    insi_flags: u32,
    insi_flow: u32,
    insi_vflag: u8,
    insi_ip_ttl: u8,
    rfu_1: u32,
    insi_faddr: InAddr46,
    insi_laddr: InAddr46,
    insi_v4_tos: c_uchar,
    insi_v6: InSockInfoV6,
}

// The field names are the header's, prefixes included.
#[allow(clippy::struct_field_names)]
#[repr(C)]
#[derive(Clone, Copy)]
struct InSockInfoV6 {
    in6_hlim: u8,
    in6_cksum: c_int,
    in6_ifindex: c_ushort,
    in6_hops: c_short,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TcpSockInfo {
    tcpsi_ini: InSockInfo,
    tcpsi_state: c_int,
    tcpsi_timer: [c_int; 4],
    tcpsi_mss: c_int,
    tcpsi_flags: u32,
    rfu_1: u32,
    tcpsi_tp: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_listener_and_child_are_found_through_libproc() {
        let v4 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let v6 = std::net::TcpListener::bind("[::1]:0").unwrap();
        let found = listening(std::process::id());
        for address in [v4.local_addr().unwrap(), v6.local_addr().unwrap()] {
            assert!(
                found.iter().any(|listening| listening.address == address),
                "{address} not in {found:?}"
            );
        }
        // Connected and unbound sockets are not listening.
        let _client = std::net::TcpStream::connect(v4.local_addr().unwrap()).unwrap();
        assert!(found.iter().all(|listening| listening.address.port() != 0));

        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        assert!(children(std::process::id()).contains(&child.id()));
        child.kill().unwrap();
        child.wait().unwrap();
    }
}
