//! Host IO through the bundled facade and through the exact dynamic boundary
//! (`PlugRtV1` host table + plugin-side handles) in process: the same
//! behaviors, grants and teardown in both.
use super::guest::Client;
use super::host::PlugRtHost;
use super::io::{HostIo, HostIoSet};
use super::net::UdpSocket;
#[cfg(not(feature = "simulator"))]
use super::net::{TcpListener, TcpStream};
#[cfg(not(feature = "simulator"))]
use super::process::Command;
#[cfg(all(unix, not(feature = "simulator")))]
use super::process::{HostIoRoute, Stdio};
use crate::background::BackgroundTasks;
#[cfg(not(feature = "simulator"))]
use bmux_test_support::wait::HANG_GUARD;
use std::io;
#[cfg(not(feature = "simulator"))]
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use switchy_async::io::{AsyncReadExt, AsyncWriteExt};

fn all() -> HostIoSet {
    HostIo::ALL.iter().collect()
}

fn dynamic(shim: bool) -> (&'static PlugRtHost, &'static Client) {
    let host = PlugRtHost::new(switchy_async::runtime::Handle::current(), "test.plug-rt-io");
    host.assume_fingerprint_match(!shim);
    let client = unsafe { Client::adopt(host.table()) }.expect("valid host table");
    let client = if shim {
        client.with_waker_shim()
    } else {
        client
    };
    (host, Box::leak(Box::new(client)))
}

/// A socket path for one test, in the temporary directory however long its path is:
/// `rt::net` reaches a path past the platform's socket address limit through its alias.
#[cfg(all(unix, not(feature = "simulator")))]
fn socket_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("prt-{}-{name}.sock", std::process::id()))
}

// ---- Bundled ----------------------------------------------------------------

// Not in simulator builds: these are the operating system's sockets.
#[cfg(not(feature = "simulator"))]
#[switchy_async::test]
async fn bundled_tcp_round_trips_and_undeclared_io_is_refused() {
    // No scope, or a scope without the grant: refused before any socket.
    let refused = TcpListener::bind("127.0.0.1:0").await.unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
    let narrow = BackgroundTasks::new().with_host_io([HostIo::TcpListen].iter().collect());
    let _scope = narrow.enter();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let error = TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("tcp-connect"), "{error}");
    assert_eq!(
        Command::new("true").spawn().unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    drop(_scope);

    let tasks = BackgroundTasks::new().with_host_io(all());
    let _scope = tasks.enter();
    let address = listener.local_addr().unwrap();
    let (client, accepted) = switchy_async::join!(TcpStream::connect(address), listener.accept());
    let mut client = client.unwrap();
    let (mut server, peer) = accepted.unwrap();
    assert_eq!(peer, client.local_addr().unwrap());
    assert_eq!(client.peer_addr().unwrap(), address);
    client.write_all(b"ping").await.unwrap();
    let mut buffer = [0; 4];
    server.read_exact(&mut buffer).await.unwrap();
    assert_eq!(&buffer, b"ping");
    client.shutdown().await.unwrap();
    assert_eq!(server.read(&mut buffer).await.unwrap(), 0, "end of stream");
}

// The process contract is written against POSIX tools (`sh`, `sleep`, `pwd`,
// `true`) and a `/` working directory, as its dynamic twin below is.
// Not in simulator builds: these are real programs.
#[cfg(all(unix, not(feature = "simulator")))]
#[switchy_async::test]
async fn bundled_processes_pipe_wait_and_kill() {
    let tasks = BackgroundTasks::new().with_host_io(all());
    let _scope = tasks.enter();
    process_contract(None).await;
}

// ---- Dynamic boundary -------------------------------------------------------

#[cfg(not(feature = "simulator"))]
async fn dynamic_tcp(shim: bool) {
    let (host, client) = dynamic(shim);
    let tasks = BackgroundTasks::new().with_host_io(all());
    host.bind_scope(41, tasks.clone());
    let route = client.host_io(41);
    let listener = route.tcp_bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    // A pending accept and a pending read are woken by the host, not repolled.
    let polls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&polls);
    let acceptor = switchy_async::task::spawn(async move {
        let (mut server, peer) = std::future::poll_fn(|cx| {
            counted.fetch_add(1, Ordering::SeqCst);
            listener.poll_accept(cx)
        })
        .await
        .unwrap();
        let mut buffer = vec![0; 5];
        server.read_exact(&mut buffer).await.unwrap();
        server.write_all(&buffer).await.unwrap();
        let mut rest = Vec::new();
        server.read_to_end(&mut rest).await.unwrap();
        (peer, buffer, rest)
    });
    switchy_async::time::sleep(Duration::from_millis(20)).await;
    assert!(
        polls.load(Ordering::SeqCst) <= 1,
        "pending accept is not repolled"
    );
    let mut stream = route.tcp_connect(address).await.unwrap();
    assert_eq!(stream.peer_addr().unwrap(), address);
    stream.write_all(b"hello").await.unwrap();
    let mut echo = [0; 5];
    stream.read_exact(&mut echo).await.unwrap();
    assert_eq!(&echo, b"hello");
    // Larger than any single host buffer: partial reads and writes compose.
    let large = vec![7_u8; 300_000];
    stream.write_all(&large).await.unwrap();
    stream.shutdown().await.unwrap();
    let (peer, first, rest) = acceptor.await.unwrap();
    assert_eq!(peer, stream.local_addr().unwrap());
    assert_eq!(first, b"hello");
    assert_eq!(rest, large);

    // Connection failures cross with their kind.
    // Not to a port that was listened on just now: a program that another test is starting
    // holds a copy of its listener for a moment. Nothing listens on port 1.
    let refused = route.tcp_connect("127.0.0.1:1").await.unwrap_err();
    assert_eq!(
        refused.kind(),
        io::ErrorKind::ConnectionRefused,
        "{refused}"
    );

    // Teardown closes everything the scope opened.
    assert!(host.io_object_count() > 0);
    host.unbind_scope(41);
    assert_eq!(host.io_object_count(), 0);
    let error = stream.write_all(b"late").await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotConnected);
    assert_eq!(
        route.tcp_bind("127.0.0.1:0").await.unwrap_err().kind(),
        io::ErrorKind::NotConnected,
        "a closed scope opens nothing"
    );
    tasks.shutdown(HANG_GUARD).await.unwrap();
}

// Not in simulator builds: these are the operating system's sockets.
#[cfg(not(feature = "simulator"))]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_tcp_round_trips_with_host_wakers() {
    dynamic_tcp(false).await;
}

// Not in simulator builds: these are the operating system's sockets.
#[cfg(not(feature = "simulator"))]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_tcp_round_trips_through_the_waker_shim() {
    dynamic_tcp(true).await;
}

// Not in simulator builds: these are the operating system's sockets.
#[cfg(not(feature = "simulator"))]
#[switchy_async::test]
async fn dynamic_opens_are_refused_without_the_declared_grant() {
    let (host, client) = dynamic(true);
    host.bind_scope(
        43,
        BackgroundTasks::new().with_host_io([HostIo::TcpListen].iter().collect()),
    );
    let route = client.host_io(43);
    let listener = route.tcp_bind("127.0.0.1:0").await.unwrap();
    let denied = route
        .tcp_connect(listener.local_addr().unwrap())
        .await
        .unwrap_err();
    assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
    assert!(denied.to_string().contains("tcp-connect"), "{denied}");
    assert_eq!(
        route.spawn(&Command::new("true")).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    // Outside any plugin scope nothing is granted.
    assert_eq!(
        client
            .host_io(0)
            .tcp_bind("127.0.0.1:0")
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    host.unbind_scope(43);
}

// Not in simulator builds: these are the operating system's sockets.
#[cfg(all(unix, not(feature = "simulator")))]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_sockets_round_trip_bundled_and_through_the_boundary() {
    async fn exchange(
        listener: super::net::UnixListener,
        connect: impl std::future::Future<Output = io::Result<super::net::UnixStream>>,
        path: &std::path::Path,
    ) {
        // The OS reports the address bound: the path, or its alias when it is too long.
        let address = bmux_socket_path::address(path).unwrap();
        let path = address.as_path();
        assert_eq!(listener.local_addr().unwrap().as_deref(), Some(path));
        let (client, accepted) = switchy_async::join!(connect, listener.accept());
        let mut client = client.unwrap();
        let (mut server, peer) = accepted.unwrap();
        assert_eq!(peer, None, "the connecting socket is unnamed");
        assert_eq!(client.peer_addr().unwrap().as_deref(), Some(path));
        client.write_all(b"unix").await.unwrap();
        client.shutdown().await.unwrap();
        let mut got = Vec::new();
        server.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"unix");
    }

    let path = socket_path("bundled");
    let _ = std::fs::remove_file(&path);
    let tasks = BackgroundTasks::new().with_host_io(all());
    {
        let _scope = tasks.enter();
        let listener = super::net::UnixListener::bind(&path).unwrap();
        exchange(listener, super::net::UnixStream::connect(&path), &path).await;
    }
    std::fs::remove_file(&path).unwrap();

    let (host, client) = dynamic(false);
    host.bind_scope(45, BackgroundTasks::new().with_host_io(all()));
    let route = client.host_io(45);
    let path = socket_path("dynamic");
    let _ = std::fs::remove_file(&path);
    let listener = route.unix_bind(&path).unwrap();
    exchange(listener, route.unix_connect(&path), &path).await;
    host.unbind_scope(45);
    std::fs::remove_file(&path).unwrap();
}

/// A bound socket echoes what a connected one sends, both ways at once:
/// datagrams keep their boundaries, and each side reports its addresses.
async fn udp_echo(
    server: UdpSocket,
    connect: impl std::future::Future<Output = io::Result<UdpSocket>>,
) {
    let address = server.local_addr().unwrap();
    let echo = switchy_async::task::spawn(async move {
        let mut buffer = vec![0; 70_000];
        for _ in 0..3 {
            let (length, peer) = server.recv_from(&mut buffer).await.unwrap();
            server.send_to(&buffer[..length], peer).await.unwrap();
        }
        server
    });
    let client = connect.await.unwrap();
    assert_eq!(client.peer_addr().unwrap(), address);
    // macOS sends at most 9216 bytes per datagram by default.
    let large = vec![9_u8; 9_000];
    for datagram in [&b"one"[..], b"two", &large] {
        client.send(datagram).await.unwrap();
    }
    let mut buffer = vec![0; 70_000];
    for datagram in [&b"one"[..], b"two", &large] {
        let length = client.recv(&mut buffer).await.unwrap();
        assert_eq!(&buffer[..length], datagram);
    }
    // A short buffer takes the start of a datagram.
    let server = echo.await.unwrap();
    server
        .send_to(b"truncated", client.local_addr().unwrap())
        .await
        .unwrap();
    let mut short = [0; 5];
    assert_eq!(client.recv(&mut short).await.unwrap(), 5);
    assert_eq!(&short, b"trunc");
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn udp_sockets_exchange_datagrams_bundled_and_through_the_boundary() {
    let refused = UdpSocket::bind("127.0.0.1:0").await.unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
    let tasks = BackgroundTasks::new().with_host_io(all());
    {
        let _scope = tasks.enter();
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap();
        udp_echo(server, UdpSocket::connect(address)).await;
    }

    let (host, client) = dynamic(false);
    host.bind_scope(47, BackgroundTasks::new().with_host_io(all()));
    let route = client.host_io(47);
    let server = route.udp_bind("127.0.0.1:0").await.unwrap();
    let address = server.local_addr().unwrap();
    udp_echo(server, route.udp_connect(address)).await;
    host.unbind_scope(47);

    let (host, client) = dynamic(true);
    host.bind_scope(
        49,
        BackgroundTasks::new().with_host_io([HostIo::TcpConnect].iter().collect()),
    );
    let denied = client
        .host_io(49)
        .udp_bind("127.0.0.1:0")
        .await
        .unwrap_err();
    assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
    assert!(denied.to_string().contains("udp"), "{denied}");
    host.unbind_scope(49);
}

/// A signal to a child's own group reaches what the child left behind, and so
/// does dropping a kill-on-drop child.
#[cfg(all(unix, not(feature = "simulator")))]
async fn group_contract(spawn: &impl Fn(&mut Command) -> io::Result<super::process::Child>) {
    use super::process::Signal;

    /// Read `output` up to the line that says the sleeper runs.
    async fn started(output: &mut super::process::ChildStdout) {
        let mut line = [0; 3];
        output.read_exact(&mut line).await.unwrap();
        assert_eq!(&line, b"up\n");
    }
    let group = |script: &str| {
        let mut command = Command::new("sh");
        command
            .args(["-c", script])
            .stdout(Stdio::piped())
            .process_group(true);
        command
    };

    // The leader is gone; what holds its output is not.
    let mut child = spawn(&mut group("sleep 30 & echo up; exit 4")).unwrap();
    let mut output = child.stdout.take().unwrap();
    started(&mut output).await;
    child.signal_group(Signal::Terminate).unwrap();
    assert_eq!(output.read(&mut [0; 8]).await.unwrap(), 0, "all ended");
    child.wait().await.unwrap();
    // Nothing is signalled once the number may be another's.
    child.signal_group(Signal::Kill).unwrap();

    let mut child = spawn(group("sleep 30 & echo up; wait").kill_on_drop(true)).unwrap();
    let mut output = child.stdout.take().unwrap();
    started(&mut output).await;
    drop(child);
    assert_eq!(output.read(&mut [0; 8]).await.unwrap(), 0, "all ended");

    // One that ends while it is signalled still says how. (macOS refuses to
    // signal a group of which only zombies are left: here its children, which
    // nobody has reaped yet when the leader is.)
    for _ in 0..100 {
        let mut child = spawn(&mut group("sleep 30 & sleep 30 & echo up; wait")).unwrap();
        let mut output = child.stdout.take().unwrap();
        started(&mut output).await;
        let _ = child.signal_group(Signal::Terminate);
        let status = child.wait_ending_group().await.unwrap();
        assert!(matches!(status.code(), Some(0) | None), "{status}");
    }

    // What gave its output away is reached with the leader's end.
    let mut child = spawn(&mut group("sleep 30 >/dev/null & echo $!")).unwrap();
    let mut sleeper = String::new();
    let mut output = child.stdout.take().unwrap();
    output.read_to_string(&mut sleeper).await.unwrap();
    let runs = || {
        // A zombie nobody reaps counts as ended.
        let state = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", sleeper.trim()])
            .output()
            .unwrap();
        !matches!(state.stdout.first(), None | Some(b'Z'))
    };
    assert!(runs());
    assert!(child.wait_ending_group().await.unwrap().success());
    while runs() {
        super::time::sleep(std::time::Duration::from_millis(5)).await;
    }

    let mut alone = spawn(Command::new("sleep").arg("30").kill_on_drop(true)).unwrap();
    assert_eq!(
        alone.signal_group(Signal::Kill).unwrap_err().kind(),
        io::ErrorKind::InvalidInput,
        "it shares the group of this process"
    );
}

/// Spawn, pipe, wait, try_wait, kill and capture output, either through the
/// facade (bundled, `None`) or an explicit host route.
#[cfg(all(unix, not(feature = "simulator")))]
async fn process_contract(route: Option<HostIoRoute>) {
    let spawn = |command: &mut Command| match route {
        Some(route) => route.spawn(command),
        None => command.spawn(),
    };
    let mut echo = Command::new("sh");
    echo.args([
        "-c",
        "read line; echo \"got:$line:$GREETING\"; echo oops >&2; exit 3",
    ])
    .env("GREETING", "hi")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = spawn(&mut echo).unwrap();
    assert!(child.id().is_some());
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"world\n")
        .await
        .unwrap();
    let output = child.wait_with_output().await.unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(output.stdout, b"got:world:hi\n");
    assert_eq!(output.stderr, b"oops\n");

    let mut sleeper = Command::new("sleep");
    sleeper.arg("30");
    let mut child = spawn(&mut sleeper).unwrap();
    assert!(child.try_wait().unwrap().is_none(), "still running");
    child.kill().await.unwrap();
    let status = child.wait().await.unwrap();
    assert!(!status.success());
    assert!(child.id().is_none(), "no pid once waited");

    group_contract(&spawn).await;

    let mut cwd = Command::new("pwd");
    cwd.current_dir("/").stdout(Stdio::piped());
    let child = spawn(&mut cwd).unwrap();
    assert_eq!(child.wait_with_output().await.unwrap().stdout, b"/\n");

    // A stream connected to a file is created by the spawning side.
    static LOGS: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::var_os("BMUX_TEST_TMP_ROOT")
        .map_or_else(std::env::temp_dir, std::path::PathBuf::from);
    std::fs::create_dir_all(&root).unwrap();
    let log = root.join(format!(
        "prt-{}-{}.log",
        std::process::id(),
        LOGS.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::write(&log, "stale contents").unwrap();
    let mut logged = Command::new("sh");
    logged
        .args(["-c", "echo logged >&2"])
        .stderr(Stdio::file(&log));
    assert_eq!(
        logged.get_args().collect::<Vec<_>>(),
        ["-c", "echo logged >&2"]
    );
    assert!(spawn(&mut logged).unwrap().wait().await.unwrap().success());
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "logged\n");
    std::fs::remove_file(&log).unwrap();
    let mut unwritable = Command::new("true");
    unwritable.stdout(Stdio::file(root.join("missing-directory/out.log")));
    assert_eq!(
        spawn(&mut unwritable).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
}

// Not in simulator builds: these are real programs.
#[cfg(all(unix, not(feature = "simulator")))]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_processes_pipe_wait_and_kill_through_the_boundary() {
    for shim in [false, true] {
        let (host, client) = dynamic(shim);
        host.bind_scope(47, BackgroundTasks::new().with_host_io(all()));
        process_contract(Some(client.host_io(47))).await;
        // Pipes and children are released with their handles.
        assert_eq!(host.io_object_count(), 0);
        // A child still running at teardown is released with the scope
        // (kill-on-drop children are killed by the host then).
        let mut sleeper = Command::new("sleep");
        sleeper.arg("30").kill_on_drop(true).stdout(Stdio::piped());
        let mut child = client.host_io(47).spawn(&sleeper).unwrap();
        assert_eq!(host.io_object_count(), 2, "the child and its stdout");
        host.unbind_scope(47);
        assert_eq!(host.io_object_count(), 0);
        assert_eq!(
            child.wait().await.unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
    }
}

/// This process's effective user id, read from a file it just created.
#[cfg(all(unix, not(feature = "simulator")))]
fn own_uid(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).unwrap().uid()
}

// Not in simulator builds: these are the operating system's sockets.
#[cfg(all(unix, not(feature = "simulator")))]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn unix_peer_credentials_are_reported_bundled_and_through_the_boundary() {
    let path = socket_path("peer-bundled");
    let _ = std::fs::remove_file(&path);
    let tasks = BackgroundTasks::new().with_host_io(all());
    {
        let _scope = tasks.enter();
        let listener = super::net::UnixListener::bind(&path).unwrap();
        let (client, accepted) =
            switchy_async::join!(super::net::UnixStream::connect(&path), listener.accept());
        let (client, _server) = (client.unwrap(), accepted.unwrap());
        assert_eq!(client.peer_uid().unwrap(), own_uid(&path));
    }
    std::fs::remove_file(&path).unwrap();

    let (host, client) = dynamic(false);
    host.bind_scope(49, BackgroundTasks::new().with_host_io(all()));
    let route = client.host_io(49);
    let path = socket_path("peer-dynamic");
    let _ = std::fs::remove_file(&path);
    let listener = route.unix_bind(&path).unwrap();
    let (connected, accepted) = switchy_async::join!(route.unix_connect(&path), listener.accept());
    let (connected, _server) = (connected.unwrap(), accepted.unwrap());
    assert_eq!(connected.peer_uid().unwrap(), own_uid(&path));
    host.unbind_scope(49);
    std::fs::remove_file(&path).unwrap();
}

/// Deliver `signal` (a `kill` name such as `HUP` or `TERM`) to this
/// process; its listeners were installed first, so it is not stopped.
#[cfg(all(unix, not(feature = "simulator")))]
fn signal_self(signal: &str) {
    let status = std::process::Command::new("kill")
        .args([&format!("-{signal}"), &std::process::id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

// Not in simulator builds: these are real signals to this process.
#[cfg(all(unix, not(feature = "simulator")))]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn signals_are_delivered_bundled_and_through_the_boundary() {
    use super::signal::{Signal, SignalKind};
    // Undeclared: refused before anything is registered.
    assert_eq!(
        Signal::new(SignalKind::Hangup).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    let tasks = BackgroundTasks::new().with_host_io(all());
    let mut bundled = {
        let _scope = tasks.enter();
        assert_eq!(
            Signal::new(SignalKind::Logoff).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        Signal::new(SignalKind::Hangup).unwrap()
    };
    signal_self("HUP");
    switchy_async::time::timeout(HANG_GUARD, bundled.recv())
        .await
        .expect("bundled listener observes the signal")
        .expect("bundled listener is open");

    for shim in [false, true] {
        let (host, client) = dynamic(shim);
        host.bind_scope(
            51,
            BackgroundTasks::new().with_host_io([HostIo::TcpListen].iter().collect()),
        );
        assert_eq!(
            client
                .host_io(51)
                .signal(SignalKind::Hangup)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        host.unbind_scope(51);
        host.bind_scope(53, BackgroundTasks::new().with_host_io(all()));
        let mut remote = client.host_io(53).signal(SignalKind::Hangup).unwrap();
        assert_eq!(host.io_object_count(), 1);
        signal_self("HUP");
        switchy_async::time::timeout(HANG_GUARD, remote.recv())
            .await
            .expect("dynamic listener observes the signal")
            .expect("dynamic listener is open");
        // Released with its scope: the listener then reports closed.
        host.unbind_scope(53);
        assert_eq!(host.io_object_count(), 0);
        assert_eq!(remote.recv().await, None);
    }
}

// Not in simulator builds: these are real signals to this process.
#[cfg(all(unix, not(feature = "simulator")))]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn signal_listeners_are_declared_host_io_and_woken_not_repolled() {
    use super::signal::{Signal, SignalKind};

    // Bundled: a grant without `signal` installs no listener; with it, a
    // delivery is observed.
    let narrow = BackgroundTasks::new().with_host_io([HostIo::Process].iter().collect());
    {
        let _scope = narrow.enter();
        let denied = Signal::new(SignalKind::Interrupt).unwrap_err();
        assert_eq!(denied.kind(), io::ErrorKind::PermissionDenied);
        assert!(denied.to_string().contains("signal"), "{denied}");
    }
    let tasks = BackgroundTasks::new().with_host_io([HostIo::Signal].iter().collect());
    let mut bundled = {
        let _scope = tasks.enter();
        Signal::new(SignalKind::Terminate).unwrap()
    };

    // Dynamic: the host owns the listener in the plugin's scope.
    let (host, client) = dynamic(false);
    host.bind_scope(
        49,
        BackgroundTasks::new().with_host_io([HostIo::TcpConnect].iter().collect()),
    );
    assert_eq!(
        client
            .host_io(49)
            .signal(SignalKind::Terminate)
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    host.unbind_scope(49);
    host.bind_scope(
        51,
        BackgroundTasks::new().with_host_io([HostIo::Signal].iter().collect()),
    );
    let mut remote = client.host_io(51).signal(SignalKind::Terminate).unwrap();
    assert_eq!(host.io_object_count(), 1);

    // A pending listener is woken by the delivery, not repolled.
    let polls = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&polls);
    let waiter = switchy_async::task::spawn(async move {
        std::future::poll_fn(|cx| {
            counted.fetch_add(1, Ordering::SeqCst);
            remote.poll_recv(cx)
        })
        .await;
        remote
    });
    switchy_async::time::sleep(Duration::from_millis(20)).await;
    assert!(
        polls.load(Ordering::SeqCst) <= 1,
        "pending listener is not repolled"
    );
    signal_self("TERM");
    let mut remote = switchy_async::time::timeout(HANG_GUARD, waiter)
        .await
        .expect("the remote listener observes the delivery")
        .unwrap();
    switchy_async::time::timeout(HANG_GUARD, bundled.recv())
        .await
        .expect("the bundled listener observes the delivery")
        .unwrap();

    // Teardown closes the listener: it reports no further deliveries.
    host.unbind_scope(51);
    assert_eq!(host.io_object_count(), 0);
    assert_eq!(remote.recv().await, None);
}

// ---- In-process streams handed over -----------------------------------------

/// Bundled, an in-process stream crosses as it is.
#[switchy_async::test]
async fn bundled_hand_off_local_passes_the_stream() {
    let (_app, ours) = switchy_async::io::duplex(64);
    assert!(matches!(
        super::io::hand_off_local(ours).await.unwrap(),
        super::io::HandOff::Local(_)
    ));
}

/// Inside a dynamic plugin an in-process stream crosses through a host pipe:
/// bytes flow both ways and each side's end reaches the other, with no
/// capability declared, and the pipe belongs to the scope.
async fn dynamic_hand_off_local_pipes_both_ways(shim: bool) {
    let (host, client) = dynamic(shim);
    // A scope without any grant: pipes reach no OS resource.
    host.bind_scope(61, BackgroundTasks::new());
    let (mut app, ours) = switchy_async::io::duplex(64);
    let super::io::HandOff::Remote(objects) = super::io::hand_off_via(client.io_route(61), ours)
        .await
        .unwrap()
    else {
        panic!("a dynamic hand-off crosses as host objects");
    };
    let (read, write) = objects.release();
    let mut served = host.take_duplex(61, read, write).unwrap();

    app.write_all(b"ping").await.unwrap();
    let mut buffer = [0; 4];
    served.read_exact(&mut buffer).await.unwrap();
    assert_eq!(&buffer, b"ping");
    // More than the pipe and the local stream buffer, so writers wait on readers.
    let payload: Vec<u8> = (0..200_000u32).map(|i| i.to_le_bytes()[0]).collect();
    let expected = payload.clone();
    let writer = switchy_async::task::spawn(async move {
        served.write_all(&payload).await.unwrap();
        served.shutdown().await.unwrap();
        served
    });
    let mut received = Vec::new();
    app.read_to_end(&mut received).await.unwrap();
    assert_eq!(received, expected, "the host's end reaches the plugin");
    let mut served = writer.await.unwrap();
    app.shutdown().await.unwrap();
    let mut rest = Vec::new();
    served.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "the plugin's end reaches the host");
    drop((app, served));

    // Outside any scope there is nothing to own the pipe.
    let (_app, ours) = switchy_async::io::duplex(64);
    let error = super::io::hand_off_via(client.io_route(0), ours)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    // A probe finds pipes where a hand-off would, and closes its own at once.
    let before = host.io_object_count();
    super::io::probe_hand_off(client.io_route(61))
        .await
        .unwrap();
    assert_eq!(host.io_object_count(), before, "the probe's pipe is closed");
    assert!(super::io::probe_hand_off(client.io_route(0)).await.is_err());
    // Teardown releases the scope's remaining pipe objects.
    host.unbind_scope(61);
    assert_eq!(host.io_object_count(), 0);
}

#[switchy_async::test]
async fn dynamic_hand_off_local_pipes_both_ways_through_rust_wakers() {
    dynamic_hand_off_local_pipes_both_ways(false).await;
}

#[switchy_async::test]
async fn dynamic_hand_off_local_pipes_both_ways_through_the_waker_shim() {
    dynamic_hand_off_local_pipes_both_ways(true).await;
}

// ---- Windows named pipes ----------------------------------------------------

/// A pipe name no other test or process uses.
fn pipe_name(name: &str) -> String {
    format!(
        r"\\.\pipe\prt-{}-{name}-{}",
        std::process::id(),
        switchy_uuid::Uuid::new_v4()
    )
}

/// Named pipes are declared host IO on every platform: refused without the
/// grant (the host answers `RT_DENIED` across the boundary), bundled and
/// through the boundary, before any pipe is touched.
#[switchy_async::test]
async fn named_pipes_are_refused_without_the_declared_grant() {
    use super::net::{NamedPipeListener, NamedPipeStream};
    let name = pipe_name("denied");
    // No scope, or a scope granting everything else.
    assert_eq!(
        NamedPipeListener::bind(&name).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    let others: HostIoSet = HostIo::ALL
        .iter()
        .filter(|io| !matches!(io, HostIo::NamedPipeConnect | HostIo::NamedPipeListen))
        .collect();
    {
        let tasks = BackgroundTasks::new().with_host_io(others);
        let _scope = tasks.enter();
        let error = NamedPipeListener::bind(&name).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("named-pipe-listen"), "{error}");
        let error = NamedPipeStream::connect(&name).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains("named-pipe-connect"), "{error}");
    }

    let (host, client) = dynamic(true);
    host.bind_scope(51, BackgroundTasks::new().with_host_io(others));
    let route = client.host_io(51);
    let error = route.named_pipe_bind(&name).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("named-pipe-listen"), "{error}");
    let error = route.named_pipe_connect(&name).await.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("named-pipe-connect"), "{error}");
    // Outside any plugin scope nothing is granted.
    assert_eq!(
        client.host_io(0).named_pipe_bind(&name).unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(host.io_object_count(), 0);
    host.unbind_scope(51);
}

/// Off Windows the granted kinds exist but every open is unsupported, the
/// same answer bundled and from the host.
#[cfg(not(windows))]
#[switchy_async::test]
async fn named_pipes_are_unsupported_off_windows() {
    use super::net::{NamedPipeListener, NamedPipeStream};
    let name = pipe_name("unsupported");
    {
        let tasks = BackgroundTasks::new().with_host_io(all());
        let _scope = tasks.enter();
        assert_eq!(
            NamedPipeListener::bind(&name).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            NamedPipeStream::connect(&name).await.unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }

    let (host, client) = dynamic(false);
    host.bind_scope(53, BackgroundTasks::new().with_host_io(all()));
    let route = client.host_io(53);
    assert_eq!(
        route.named_pipe_bind(&name).unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(
        route.named_pipe_connect(&name).await.unwrap_err().kind(),
        io::ErrorKind::Unsupported
    );
    assert_eq!(host.io_object_count(), 0, "nothing was opened");
    host.unbind_scope(53);
}

/// A private pipe admits its one client, reports the client's process id,
/// refuses a second instance and a second accept, and (through the
/// boundary) closes with its scope.
#[cfg(windows)]
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn named_pipes_round_trip_bundled_and_through_the_boundary() {
    use super::net::{NamedPipeListener, NamedPipeStream};
    use std::{future::Future as _, task::Poll};
    async fn exchange(
        mut listener: NamedPipeListener,
        connect: impl std::future::Future<Output = io::Result<NamedPipeStream>>,
    ) -> NamedPipeListener {
        // The accept waits before any client exists, then on a task of its
        // own: only the pipe's arrival can wake it.
        let mut accepting = Box::pin(async move {
            let accepted = listener.accept().await;
            (listener, accepted)
        });
        let parked =
            std::future::poll_fn(|cx| Poll::Ready(accepting.as_mut().poll(cx).is_pending())).await;
        assert!(parked, "no client has connected yet");
        let acceptor = switchy_async::task::spawn(accepting);
        let mut client = connect.await.unwrap();
        let (mut listener, accepted) = switchy_async::time::timeout(HANG_GUARD, acceptor)
            .await
            .expect("the client's arrival wakes the pending accept")
            .unwrap();
        let mut server = accepted.unwrap();
        assert_eq!(server.client_pid().unwrap(), std::process::id());
        assert_eq!(
            client.client_pid().unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        client.write_all(b"pipe").await.unwrap();
        let mut buffer = [0; 4];
        server.read_exact(&mut buffer).await.unwrap();
        assert_eq!(&buffer, b"pipe");
        server.write_all(b"back").await.unwrap();
        client.read_exact(&mut buffer).await.unwrap();
        assert_eq!(&buffer, b"back");
        assert_eq!(
            listener.accept().await.unwrap_err().kind(),
            io::ErrorKind::NotConnected,
            "one client per listener"
        );
        listener
    }

    let tasks = BackgroundTasks::new().with_host_io(all());
    {
        let _scope = tasks.enter();
        // Only this machine's pipes: never a file or another machine's pipe.
        for other in [r"C:\Windows\win.ini", r"\\server\pipe\x", r"\\.\pipe\"] {
            assert_eq!(
                NamedPipeStream::connect(other).await.unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(
                NamedPipeListener::bind(other).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let name = pipe_name("bundled");
        let listener = NamedPipeListener::bind(&name).unwrap();
        assert!(
            NamedPipeListener::bind(&name).is_err(),
            "the name is claimed"
        );
        drop(exchange(listener, NamedPipeStream::connect(&name)).await);
    }

    let (host, client) = dynamic(false);
    host.bind_scope(55, BackgroundTasks::new().with_host_io(all()));
    let route = client.host_io(55);
    assert_eq!(
        route
            .named_pipe_connect(r"C:\Windows\win.ini")
            .await
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    let name = pipe_name("dynamic");
    let listener = route.named_pipe_bind(&name).unwrap();
    assert!(route.named_pipe_bind(&name).is_err(), "the name is claimed");
    let _listener = exchange(listener, route.named_pipe_connect(&name)).await;
    assert!(host.io_object_count() > 0);
    host.unbind_scope(55);
    assert_eq!(host.io_object_count(), 0);
}
