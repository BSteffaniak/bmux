//! Host IO capabilities and the wire forms shared by both sides of plug-rt.
//!
//! Sockets and child processes are host facilities. A plugin reaches them
//! through [`super::net`] and [`super::process`], the same API in both
//! packaging modes, and only for the kinds it declared
//! (`Declarations::host_io`). The declaration travels in the plugin's
//! metadata; the host binds it to the activation scope
//! ([`BackgroundTasks::with_host_io`](crate::background::BackgroundTasks::with_host_io)),
//! and every open is checked against the scope it is made from: by the
//! bundled facade in process, by the host table for a dynamic library.
//! Code running outside any plugin scope holds no grant.
use super::abi::{RT_IO_ERROR_MESSAGE, RtIoError};
use serde::{Deserialize, Serialize};
use std::{ffi::OsString, io};

/// One kind of host IO a plugin may declare.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostIo {
    /// Outgoing TCP connections ([`super::net::TcpStream::connect`]).
    TcpConnect,
    /// TCP listeners ([`super::net::TcpListener::bind`]).
    TcpListen,
    /// Outgoing Unix-domain stream connections.
    UnixConnect,
    /// Unix-domain stream listeners.
    UnixListen,
    /// Child processes ([`super::process::Command::spawn`]).
    Process,
}
impl HostIo {
    pub const ALL: [Self; 5] = [
        Self::TcpConnect,
        Self::TcpListen,
        Self::UnixConnect,
        Self::UnixListen,
        Self::Process,
    ];
    const fn bit(self) -> u32 {
        1 << (self as u32)
    }
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TcpConnect => "tcp-connect",
            Self::TcpListen => "tcp-listen",
            Self::UnixConnect => "unix-connect",
            Self::UnixListen => "unix-listen",
            Self::Process => "process",
        }
    }
}
impl std::fmt::Display for HostIo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The host IO kinds one scope was granted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct HostIoSet(u32);
impl HostIoSet {
    pub const NONE: Self = Self(0);
    #[must_use]
    pub const fn allows(self, io: HostIo) -> bool {
        self.0 & io.bit() != 0
    }
    #[must_use]
    pub const fn with(self, io: HostIo) -> Self {
        Self(self.0 | io.bit())
    }
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
    pub fn iter(self) -> impl Iterator<Item = HostIo> {
        HostIo::ALL.into_iter().filter(move |io| self.allows(*io))
    }
}
impl FromIterator<HostIo> for HostIoSet {
    fn from_iter<I: IntoIterator<Item = HostIo>>(iter: I) -> Self {
        iter.into_iter().fold(Self::NONE, Self::with)
    }
}
impl<'a> FromIterator<&'a HostIo> for HostIoSet {
    fn from_iter<I: IntoIterator<Item = &'a HostIo>>(iter: I) -> Self {
        iter.into_iter().copied().collect()
    }
}

pub(crate) fn denied(io: HostIo) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("host IO '{io}' was not declared by this plugin (Declarations::host_io)"),
    )
}

/// The grant of the bundled scope entered on this thread.
#[cfg_attr(bmux_plugin_dylib, allow(dead_code))]
pub(crate) fn check_local(io: HostIo) -> io::Result<()> {
    match super::scope::current() {
        Some(super::scope::Current::Local(tasks)) if tasks.host_io().allows(io) => Ok(()),
        _ => Err(denied(io)),
    }
}

/// What the plugin asks the host to open.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub(crate) enum OpenRequest {
    TcpConnect { addr: String },
    TcpBind { addr: String },
    UnixConnect { path: OsString },
    UnixBind { path: OsString },
    Spawn(SpawnRequest),
}
impl OpenRequest {
    pub(crate) const fn capability(&self) -> HostIo {
        match self {
            Self::TcpConnect { .. } => HostIo::TcpConnect,
            Self::TcpBind { .. } => HostIo::TcpListen,
            Self::UnixConnect { .. } => HostIo::UnixConnect,
            Self::UnixBind { .. } => HostIo::UnixListen,
            Self::Spawn(_) => HostIo::Process,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum StdioMode {
    #[default]
    Inherit,
    Piped,
    Null,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SpawnRequest {
    pub(crate) program: OsString,
    pub(crate) args: Vec<OsString>,
    pub(crate) env_clear: bool,
    /// `None` removes the variable.
    pub(crate) env: Vec<(OsString, Option<OsString>)>,
    pub(crate) cwd: Option<OsString>,
    pub(crate) stdin: Option<StdioMode>,
    pub(crate) stdout: Option<StdioMode>,
    pub(crate) stderr: Option<StdioMode>,
    pub(crate) kill_on_drop: bool,
}

/// What the host reports about an opened object.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct ObjectInfo {
    pub(crate) local: Option<String>,
    pub(crate) peer: Option<String>,
    pub(crate) local_path: Option<OsString>,
    pub(crate) peer_path: Option<OsString>,
    pub(crate) pid: Option<u32>,
    pub(crate) stdin: Option<u64>,
    pub(crate) stdout: Option<u64>,
    pub(crate) stderr: Option<u64>,
}

const KINDS: [io::ErrorKind; 19] = [
    io::ErrorKind::Other,
    io::ErrorKind::NotFound,
    io::ErrorKind::PermissionDenied,
    io::ErrorKind::ConnectionRefused,
    io::ErrorKind::ConnectionReset,
    io::ErrorKind::ConnectionAborted,
    io::ErrorKind::NotConnected,
    io::ErrorKind::AddrInUse,
    io::ErrorKind::AddrNotAvailable,
    io::ErrorKind::BrokenPipe,
    io::ErrorKind::AlreadyExists,
    io::ErrorKind::WouldBlock,
    io::ErrorKind::InvalidInput,
    io::ErrorKind::InvalidData,
    io::ErrorKind::TimedOut,
    io::ErrorKind::WriteZero,
    io::ErrorKind::Interrupted,
    io::ErrorKind::Unsupported,
    io::ErrorKind::UnexpectedEof,
];

/// Describe `error` for the other side of the boundary.
pub(crate) fn export_error(error: &io::Error) -> RtIoError {
    let mut out = RtIoError::empty();
    out.kind = KINDS
        .iter()
        .position(|kind| *kind == error.kind())
        .and_then(|index| u32::try_from(index).ok())
        .unwrap_or(0);
    if let Some(code) = error.raw_os_error() {
        out.has_os_code = 1;
        out.os_code = code;
    }
    let message = error.to_string();
    let mut length = message.len().min(RT_IO_ERROR_MESSAGE);
    while !message.is_char_boundary(length) {
        length -= 1;
    }
    out.message[..length].copy_from_slice(&message.as_bytes()[..length]);
    out.message_len = u32::try_from(length).unwrap_or(0);
    out
}

/// Rebuild an error described by [`export_error`].
pub(crate) fn import_error(error: &RtIoError) -> io::Error {
    if error.has_os_code == 1 {
        return io::Error::from_raw_os_error(error.os_code);
    }
    let kind = usize::try_from(error.kind)
        .ok()
        .and_then(|index| KINDS.get(index).copied())
        .unwrap_or(io::ErrorKind::Other);
    let length = usize::try_from(error.message_len)
        .unwrap_or(0)
        .min(RT_IO_ERROR_MESSAGE);
    let message = String::from_utf8_lossy(&error.message[..length]).into_owned();
    io::Error::new(kind, message)
}

/// Write `error` through a nullable out-pointer.
///
/// # Safety
/// `out` must be null or writable.
pub(crate) unsafe fn write_error(out: *mut RtIoError, error: &io::Error) {
    if !out.is_null() {
        unsafe { out.write(export_error(error)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_keep_kind_os_code_and_message_across_the_boundary() {
        let os = io::Error::from_raw_os_error(2);
        let back = import_error(&export_error(&os));
        assert_eq!(back.raw_os_error(), Some(2));
        assert_eq!(back.kind(), os.kind());
        let plain = io::Error::new(io::ErrorKind::BrokenPipe, "pipe gone");
        let back = import_error(&export_error(&plain));
        assert_eq!(back.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(back.to_string(), "pipe gone");
        let long = io::Error::other("é".repeat(400));
        assert!(import_error(&export_error(&long)).to_string().len() <= RT_IO_ERROR_MESSAGE);
    }

    #[test]
    fn grants_are_a_set_of_declared_kinds() {
        let set: HostIoSet = [HostIo::TcpConnect, HostIo::Process].iter().collect();
        assert!(set.allows(HostIo::TcpConnect) && set.allows(HostIo::Process));
        assert!(!set.allows(HostIo::TcpListen));
        assert_eq!(set.iter().count(), 2);
        assert!(HostIoSet::NONE.is_empty());
        assert_eq!(
            serde_json::to_string(&HostIo::UnixListen).unwrap(),
            "\"unix-listen\""
        );
    }
}
