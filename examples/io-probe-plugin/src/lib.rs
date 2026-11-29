//! Probe of plug-rt host IO: the same author code opens sockets and child
//! processes bundled and as a dynamic library, and only the kinds it
//! declared (`Declarations::host_io`).
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

/// Plugin declaration generated from the BPDL package and `plugin.toml`.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/io-probe.bpdl",
        manifest: "plugin.toml",
    }
}

use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::rt::{
    self,
    io::HostIo,
    net::{TcpListener, TcpStream},
    process::{Command, Stdio},
};
use declaration::commands::{PROCESS, ProcessArgs, REFUSED, RefusedArgs, TCP, TcpArgs};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

impl Plugin for IoProbe {
    fn declare(d: &mut Declarations<Self>) {
        d.host_io(HostIo::TcpListen)
            .host_io(HostIo::TcpConnect)
            .host_io(HostIo::Process)
            .command(TCP, tcp)
            .command(PROCESS, process)
            .command(REFUSED, refused);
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
