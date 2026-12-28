//! Local single-terminal transport for a server with no activated backends.
//! A disconnected reader leaves the PTY and its bounded output queue in the server.
//!
//! The attachment passes bytes through: it does not track the modes the shell's programs
//! set, so a mode one leaves on (mouse reporting, the alternate screen) stays on in the
//! outer terminal after a detach, and is not set again by the next attachment.
use bmux_config::ConfigPaths;
use bmux_error::{Context as _, Result, ensure};
use bmux_ipc::{
    IpcEndpoint,
    transport::{LocalIpcListener, LocalIpcStream},
};
use bmux_terminal::{
    QueueableCommand as _,
    event::{
        DisableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    terminal,
};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    time::Duration,
};
use switchy_async::io::{AsyncReadExt, AsyncWriteExt};

use bmux_local_terminal::{HELLO, LIMIT, serve_attachment};

/// Unknown and dynamically supplied plugins cannot opt into an unmediated
/// local shell. The coexistence declaration must come from packaged metadata.
pub(super) fn compatible(plugin: &super::plugin_runtime::ProductionPlugin) -> bool {
    plugin.registered.bundled_static
        && plugin
            .registered
            .manifest
            .provided_features
            .iter()
            .any(|f| f.as_str() == "core.local_terminal.compatible.v1")
}

pub(super) struct Listener {
    listener: LocalIpcListener,
    path: PathBuf,
}
impl Listener {
    /// Bind after this server owns the runtime directory: a socket left there by a server
    /// that died is removed first.
    pub(super) fn bind(paths: &ConfigPaths) -> Result<Self> {
        let path = paths.local_terminal_socket();
        match switchy_fs::sync::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                return Err(error).with_context(|| {
                    format!("remove stale local terminal socket {}", path.display())
                });
            }
            _ => {}
        }
        // Never honor permissive gateway/peer settings for a local shell.
        let listener = LocalIpcListener::bind(&IpcEndpoint::unix_socket(&path))
            .with_context(|| format!("bind local terminal socket {}", path.display()))?;
        Ok(Self { listener, path })
    }
    pub(super) async fn serve(&self, shell: &str) -> Result<()> {
        let mut execution = None;
        loop {
            let mut stream = self
                .listener
                .accept_next(|error| {
                    switchy_log::warn!(%error, "local terminal connection not accepted");
                })
                .await;
            if let Err(error) = serve_attachment(&mut stream, shell, &mut execution).await {
                switchy_log::debug!(%error, "local terminal disconnected");
            }
        }
    }
}
impl Drop for Listener {
    fn drop(&mut self) {
        let _ = switchy_fs::sync::remove_file(&self.path);
    }
}
/// The terminal state an attachment owns: raw mode and plain key input.
///
/// The outer terminal may already report keys in the kitty keyboard protocol or report the
/// mouse (a line editor can leave either on while it runs a command). The shell would read
/// those reports as text, and Ctrl-] would never arrive as its byte. Kitty flags are a
/// stack, so pushing an empty level and popping it restores the outer state exactly; mouse
/// reporting has no stack and stays off, for a shell that wants it turns it on at its prompt.
struct Attached {
    tty: File,
}
impl Attached {
    fn enter() -> Result<Self> {
        let mut tty = File::options().write(true).open("/dev/tty")?;
        tty.queue(PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::empty(),
        ))?
        .queue(DisableMouseCapture)?
        .flush()?;
        let attached = Self { tty };
        terminal::enable_raw_mode()?;
        Ok(attached)
    }
}
impl Drop for Attached {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = self
            .tty
            .queue(PopKeyboardEnhancementFlags)
            .and_then(Write::flush);
    }
}
fn dimensions() -> Result<[u8; 4]> {
    let (width, height) = terminal::size()?;
    let [width_hi, width_lo] = width.to_be_bytes();
    let [height_hi, height_lo] = height.to_be_bytes();
    Ok([width_hi, width_lo, height_hi, height_lo])
}
pub(super) async fn attach(paths: &ConfigPaths) -> Result<u8> {
    let path = paths.local_terminal_socket();
    let mut stream = LocalIpcStream::connect(&IpcEndpoint::unix_socket(&path))
        .await
        .with_context(|| format!("connect to local terminal socket {}", path.display()))?;
    let mut tty = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/tty")?;
    let mut display = File::options().write(true).open("/dev/tty")?;
    stream.write_all(HELLO).await?;
    stream.write_all(&dimensions()?).await?;
    let mut ack = [0; 8];
    switchy_async::time::timeout(Duration::from_secs(5), stream.read_exact(&mut ack)).await??;
    ensure!(&ack == HELLO, "incompatible local terminal server");
    let mut resize = switchy_async::signal::unix::signal(
        switchy_async::signal::unix::SignalKind::window_change(),
    )?;
    let mut terminate =
        switchy_async::signal::unix::signal(switchy_async::signal::unix::SignalKind::terminate())?;
    let mut hangup =
        switchy_async::signal::unix::signal(switchy_async::signal::unix::SignalKind::hangup())?;
    let attached = Attached::enter()?;
    let (mut read, mut write) = switchy_async::io::split(stream);
    let output = async {
        loop {
            let len = usize::try_from(read.read_u32().await?)?;
            ensure!(len <= LIMIT, "invalid local terminal frame");
            if len == 0 {
                return Ok::<u8, bmux_error::Error>(read.read_u8().await?);
            }
            let mut bytes = vec![0; len];
            read.read_exact(&mut bytes).await?;
            display.write_all(&bytes)?;
        }
    };
    let input = async {
        let mut buf = [0; 4096];
        let mut tick = switchy_async::time::interval(Duration::from_millis(8));
        loop {
            switchy_async::select! {
                _ = resize.recv() => {
                    write.write_u8(2).await?;
                    write.write_all(&dimensions()?).await?;
                }
                _ = tick.tick() => {
                    let n = match tty.read(&mut buf) {
                        // Nothing typed yet, or a signal came first: the next tick reads again.
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                            ) =>
                        {
                            continue;
                        }
                        other => other?,
                    };
                    // Ctrl-] releases this attachment, never the running shell.
                    let keep = buf[..n].iter().position(|b| *b == 0x1d).unwrap_or(n);
                    if keep > 0 {
                        write.write_u8(1).await?;
                        write.write_u16(u16::try_from(keep)?).await?;
                        write.write_all(&buf[..keep]).await?;
                    }
                    if keep < n || n == 0 {
                        write.write_u8(0).await?;
                        return Ok::<u8, bmux_error::Error>(0);
                    }
                }
            }
        }
    };
    let result = switchy_async::select! {
        r = input => r,
        r = output => r,
        _ = terminate.recv() => Ok(143),
        _ = hangup.recv() => Ok(129),
    };
    drop(attached);
    result
}
