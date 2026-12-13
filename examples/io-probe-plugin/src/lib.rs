//! Probe of plug-rt host IO and timers: the same author code opens sockets
//! and child processes bundled and as a dynamic library, and only the kinds
//! it declared (`Declarations::host_io`), and runs its timers on the clock
//! of its activation (a test host's virtual clock, say).
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

/// Plugin declaration and manifest generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/io-probe.bpdl",
        manifest: true,
    }
}

use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::rt::{
    self,
    io::HostIo,
    net::{TcpListener, TcpStream},
    process::{Command, Stdio},
};
use declaration::commands::{
    PROCESS, ProcessArgs, REFUSED, RefusedArgs, TCP, TIMERS, TcpArgs, TimersArgs,
};
use switchy_async::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Default)]
pub struct IoProbe;

fn failed(what: &str, error: impl std::fmt::Display) -> author::Error {
    author::Error::failed(format!("{what}: {error}"))
}

/// Listen, connect to itself and echo bytes back through a spawned task.
async fn tcp(_cx: &Call, _args: TcpArgs) -> author::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|error| failed("bind", error))?;
    let address = listener
        .local_addr()
        .map_err(|error| failed("local address", error))?;
    let echo = rt::spawn(async move {
        let (mut stream, _) = listener.accept().await?;
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await?;
        stream.write_all(&bytes).await?;
        stream.shutdown().await
    });
    let mut stream = TcpStream::connect(address)
        .await
        .map_err(|error| failed("connect", error))?;
    let message = b"through plug-rt".repeat(1000);
    stream
        .write_all(&message)
        .await
        .map_err(|error| failed("write", error))?;
    stream
        .shutdown()
        .await
        .map_err(|error| failed("shutdown", error))?;
    let mut back = Vec::new();
    stream
        .read_to_end(&mut back)
        .await
        .map_err(|error| failed("read", error))?;
    echo.await
        .map_err(|error| failed("echo task", error))?
        .map_err(|error| failed("echo", error))?;
    if back != message {
        return Err(author::Error::failed("the echo differs"));
    }
    Ok(())
}

/// Pipe bytes through `cat` and check a non-zero exit is reported.
async fn process(_cx: &Call, _args: ProcessArgs) -> author::Result<()> {
    let mut child = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| failed("spawn", error))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| failed("stdin", "missing"))?;
    stdin
        .write_all(b"piped")
        .await
        .map_err(|error| failed("stdin", error))?;
    drop(stdin);
    let output = child
        .wait_with_output()
        .await
        .map_err(|error| failed("wait", error))?;
    if output.stdout != b"piped" || !output.status.success() {
        return Err(author::Error::failed(format!(
            "unexpected output {output:?}"
        )));
    }
    let status = Command::new("sh")
        .args(["-c", "exit 4"])
        .status()
        .await
        .map_err(|error| failed("status", error))?;
    if status.code() != Some(4) {
        return Err(author::Error::failed(format!("unexpected status {status}")));
    }
    Ok(())
}

/// Unix listeners were not declared: binding one is refused.
async fn refused(_cx: &Call, args: RefusedArgs) -> author::Result<()> {
    #[cfg(unix)]
    {
        match rt::net::UnixListener::bind(&args.path) {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
            Err(error) => Err(failed("unexpected refusal", error)),
            Ok(_) => Err(author::Error::failed(
                "an undeclared Unix listener was bound",
            )),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = args;
        Ok(())
    }
}

/// Check `what` completed `delay` to `delay + slack` after `since`; returns
/// the time it completed.
fn completed(
    what: &str,
    since: rt::time::Instant,
    delay: std::time::Duration,
    slack: std::time::Duration,
) -> author::Result<rt::time::Instant> {
    let now = rt::time::Instant::now();
    let took = now.saturating_duration_since(since);
    if took < delay || took > delay + slack {
        return Err(author::Error::failed(format!(
            "{what} took {took:?}, not {delay:?} (+{slack:?})"
        )));
    }
    Ok(now)
}

/// A sleep, a timeout, an interval's second tick and a spawned task's sleep,
/// one after the other, each checked against the plugin's clock.
async fn timers(_cx: &Call, args: TimersArgs) -> author::Result<()> {
    let delay = std::time::Duration::from_millis(args.delay);
    let slack = std::time::Duration::from_millis(args.slack);
    let start = rt::time::Instant::now();
    rt::time::sleep(delay).await;
    let slept = completed("sleep", start, delay, slack)?;
    let timed_out = rt::time::timeout(delay, std::future::pending::<()>()).await;
    if timed_out.is_ok() {
        return Err(author::Error::failed("a pending future completed"));
    }
    let timed_out = completed("timeout", slept, delay, slack)?;
    let mut interval = rt::time::interval(delay);
    interval.tick().await;
    interval.tick().await;
    let ticked = completed("interval", timed_out, delay, slack)?;
    let spawned = rt::spawn(async move {
        rt::time::sleep(delay).await;
        rt::time::Instant::now()
    })
    .await
    .map_err(|error| failed("spawned sleep", error))?;
    completed("spawned sleep", ticked, delay, slack)?;
    if spawned.saturating_duration_since(ticked) < delay {
        return Err(author::Error::failed("the spawned task woke early"));
    }
    Ok(())
}

impl Plugin for IoProbe {
    fn declare(d: &mut Declarations<Self>) {
        d.host_io(HostIo::TcpListen)
            .host_io(HostIo::TcpConnect)
            .host_io(HostIo::Process)
            .command(TCP, tcp)
            .command(PROCESS, process)
            .command(REFUSED, refused)
            .command(TIMERS, timers);
    }
}

bmux_plugin_sdk::plugin!(IoProbe);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_declared_host_io_is_embedded_in_the_manifest() {
        let declarations = plugin_definition().declarations().unwrap();
        assert_eq!(
            declarations.host_io,
            vec![HostIo::TcpConnect, HostIo::TcpListen, HostIo::Process]
        );
    }
}
