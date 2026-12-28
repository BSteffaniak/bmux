//! Room for the server's file descriptors.
//!
//! The server holds a descriptor for every terminal, client connection and
//! socket its plugins serve (the ports gateway's visitors, say). macOS
//! starts processes with a soft limit of 256, which a busy gateway alone
//! could use up, breaking new terminals and connections. So the server
//! raises its soft limit at start, up to its hard limit and at most
//! [`WANTED`]; programs it starts in panes inherit that.

/// The soft limit the server asks for: macOS's `OPEN_MAX`, and well within
/// what other systems allow.
#[cfg(all(unix, not(feature = "simulator")))]
const WANTED: libc::rlim_t = 10_240;

/// Raise this process's soft limit on open files (see the module
/// documentation). Never lowers it; does nothing where it can't, nor in simulation, whose
/// processes share the host's.
#[cfg_attr(
    any(not(unix), feature = "simulator"),
    allow(clippy::missing_const_for_fn)
)] // Empty there.
pub fn raise() {
    #[cfg(all(unix, not(feature = "simulator")))]
    {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `limit` is a valid, writable `rlimit`.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
            return;
        }
        let wanted = WANTED.min(limit.rlim_max);
        if wanted <= limit.rlim_cur {
            return;
        }
        let raised = libc::rlimit {
            rlim_cur: wanted,
            rlim_max: limit.rlim_max,
        };
        // SAFETY: `raised` is a valid `rlimit` whose soft limit is within
        // its hard one.
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const raised) } == 0 {
            switchy_log::debug!(
                from = limit.rlim_cur,
                to = wanted,
                "server.startup.open_files_raised"
            );
        }
    }
}
