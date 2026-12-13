//! Workloads of the plugin benchmarks (`bmux_bench::plugin`): one author
//! implementation that the benchmarks load bundled and as a dynamic library,
//! so the difference between the two modes is what crossing into a dylib
//! costs.
//!
//! Each operation does as little as its measurement allows: `echo` returns
//! its argument, `stream` emits preallocated frames, `publish` emits ticks,
//! `tcp` and `timers` time their own host IO and timers on the plugin's
//! clock, and the `noop` command does nothing.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

/// Plugin declaration and manifest generated from the BPDL package.
pub mod declaration {
    bmux_plugin_schema_macros::schema! {
        source: "bpdl/bench-plugin.bpdl",
        manifest: true,
    }
}

use bmux_plugin_sdk::author::{self, Call, Declarations, Plugin};
use bmux_plugin_sdk::rt::{
    self,
    io::HostIo,
    net::{TcpListener, TcpStream},
};
use bmux_plugin_sdk::typed_dispatch::TypedServiceEventSink;
use bmux_plugin_sdk::{PluginCommandError, ServiceCancellation};
use declaration::commands::{NOOP, NoopArgs};
use declaration::provides::{bench_events, bench_service};
use switchy_async::io::{AsyncReadExt, AsyncWriteExt};

/// The plugin id.
pub const PLUGIN_ID: &str = "example.bench";

/// The largest `stream` frame: a frame is one allocation the caller asked for.
const MAX_FRAME: u32 = 1 << 20;

/// The bench workloads; stateless.
#[derive(Default)]
pub struct Bench;

fn failed(what: &str, error: impl std::fmt::Display) -> author::Error {
    author::Error::failed(format!("{what}: {error}"))
}

fn elapsed_ns(since: rt::time::Instant) -> u64 {
    u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

impl bench_service::v1::BenchService for Bench {
    async fn echo(&self, _cx: &Call, value: u64) -> author::Result<u64> {
        Ok(value)
    }

    async fn stream(
        &self,
        _cx: &Call,
        frames: u64,
        size: u32,
        events: TypedServiceEventSink<Vec<u8>>,
        cancellation: ServiceCancellation,
    ) -> author::Result<u64> {
        if size > MAX_FRAME {
            return Err(PluginCommandError::invalid_arguments(format!(
                "frames are at most {MAX_FRAME} bytes"
            )));
        }
        let frame = vec![0xa5; size as usize];
        for _ in 0..frames {
            if cancellation.is_cancelled() {
                return Err(PluginCommandError::failed("stream cancelled"));
            }
            events.emit(frame.clone()).await?;
        }
        Ok(frames * u64::from(size))
    }

    async fn publish(&self, cx: &Call, first: u64, count: u64) -> author::Result<u64> {
        let end = first
            .checked_add(count)
            .ok_or_else(|| PluginCommandError::invalid_arguments("tick numbers overflow"))?;
        for seq in first..end {
            cx.emit(bench_events::v1::Tick { seq })?;
        }
        Ok(end.saturating_sub(1))
    }

    async fn tcp(&self, _cx: &Call, bytes: u64) -> author::Result<u64> {
        let bytes = usize::try_from(bytes).map_err(|error| failed("size", error))?;
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|error| failed("bind", error))?;
        let address = listener
            .local_addr()
            .map_err(|error| failed("local address", error))?;
        // Echo everything back as it arrives.
        let echo = rt::spawn(async move {
            let (stream, _) = listener.accept().await?;
            let (mut reader, mut writer) = switchy_async::io::split(stream);
            switchy_async::io::copy(&mut reader, &mut writer).await?;
            writer.shutdown().await
        });
        let stream = TcpStream::connect(address)
            .await
            .map_err(|error| failed("connect", error))?;
        let (mut reader, mut writer) = switchy_async::io::split(stream);
        let chunk = vec![0x5a; 64 * 1024];
        let started = rt::time::Instant::now();
        let send = async {
            let mut left = bytes;
            while left > 0 {
                let n = left.min(chunk.len());
                writer.write_all(&chunk[..n]).await?;
                left -= n;
            }
            writer.shutdown().await
        };
        let receive = async {
            let mut buffer = vec![0; 64 * 1024];
            let mut received = 0;
            loop {
                let n = reader.read(&mut buffer).await?;
                if n == 0 {
                    return Ok::<_, std::io::Error>(received);
                }
                received += n;
            }
        };
        let (sent, received) = switchy_async::join!(send, receive);
        let took = elapsed_ns(started);
        sent.map_err(|error| failed("write", error))?;
        let received = received.map_err(|error| failed("read", error))?;
        echo.await
            .map_err(|error| failed("echo task", error))?
            .map_err(|error| failed("echo", error))?;
        if received != bytes {
            return Err(author::Error::failed(format!(
                "echoed {received} of {bytes} bytes"
            )));
        }
        Ok(took)
    }

    async fn timers(&self, _cx: &Call, count: u64, micros: u64) -> author::Result<u64> {
        let delay = std::time::Duration::from_micros(micros);
        let started = rt::time::Instant::now();
        for _ in 0..count {
            rt::time::sleep(delay).await;
        }
        Ok(elapsed_ns(started))
    }
}

async fn noop(_cx: &Call, _args: NoopArgs) -> author::Result<()> {
    Ok(())
}

impl Plugin for Bench {
    fn declare(d: &mut Declarations<Self>) {
        d.host_io(HostIo::TcpListen)
            .host_io(HostIo::TcpConnect)
            .provide::<dyn bench_service::v1::BenchService>()
            .emits::<bench_events::v1::Tick>()
            .command(NOOP, noop);
    }
}

bmux_plugin_sdk::plugin!(Bench);
