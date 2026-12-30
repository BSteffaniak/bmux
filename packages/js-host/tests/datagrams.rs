//! `dgram`: `dgram_cases.txt` holds programs and what Node 24 prints for them, as
//! `sockets_cases.txt` does, after what all of them begin with. The rest is what a restricted run may
//! do, and what waits.

#![allow(clippy::disallowed_types)] // The other sides of the tests.

mod support;

use std::net::UdpSocket;
use std::path::Path;
use std::thread;
use std::time::Duration;

use bmux_js_host::{Access, Limits, Permissions, Ports};
use support::{ROOT, Run, check, run_in};

fn limits() -> Limits {
    Limits {
        run_time: Some(Duration::from_secs(60)),
        ..Limits::default()
    }
}

fn run(access: Access, program: &str) -> Run {
    let cases = include_str!("dgram_cases.txt").replace("\r\n", "\n");
    let (tools, _) = cases.split_once("### ").unwrap();
    let argv = vec!["bmux".to_string()];
    run_in(Path::new(ROOT), limits(), access, argv, |host| {
        host.run_code(&format!("{tools}{program}"))
    })
}

fn restricted(network: bool, listen: Ports) -> Access {
    Access::Restricted(Permissions {
        network,
        listen,
        ..Permissions::default()
    })
}

#[test]
fn programs_print_what_node_prints() {
    let all = include_str!("dgram_cases.txt").replace("\r\n", "\n");
    let (_, cases) = all.split_once("### ").unwrap();
    check(&format!("### {cases}"), |program| {
        run(Access::Open, program)
    });
}

/// Answers the first datagram, after a stranger wrote to the one that sent it. The port.
fn a_server_and_a_stranger() -> (u16, thread::JoinHandle<()>) {
    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let thread = thread::spawn(move || {
        let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut bytes = [0; 100];
        for _ in 0..2 {
            let (_, from) = server.recv_from(&mut bytes).unwrap();
            stranger.send_to(b"stranger", from).unwrap();
            server.send_to(b"answer", from).unwrap();
        }
    });
    (port, thread)
}

#[test]
fn who_only_sends_hears_only_answers() {
    let program = |port: u16| {
        format!(
            r#"(async () => {{
                const socket = dgram.createSocket("udp4"), heard = [];
                socket.on("message", (message) => heard.push(String(message)));
                const enough = async (count) => {{ while (heard.length < count) await until(socket, "message"); }};
                socket.send("one", {port}, "127.0.0.1");
                await enough(COUNT);
                socket.connect({port}, "127.0.0.1");
                await until(socket, "connect");
                socket.send("two");
                await enough(COUNT + 1);
                log(heard.join());
                socket.close();
            }})();"#
        )
    };
    for (listen, count, expected) in [
        (Ports::Only(Vec::new()), "1", "answer,answer\n"),
        (Ports::Only(vec![9]), "1", "answer,answer\n"),
        (Ports::Every, "2", "stranger,answer,answer\n"),
    ] {
        let (port, server) = a_server_and_a_stranger();
        let run = run(
            restricted(true, listen),
            &program(port).replace("COUNT", count),
        );
        assert_eq!((run.out.as_str(), run.err.as_str()), (expected, ""));
        server.join().unwrap();
    }
}

#[test]
fn a_restricted_run_does_what_it_may() {
    const PROGRAM: &str = r#"(async () => {
        const denied = (error) => (error ? `${error.code} ${error.permission ?? ""}` : "done");
        const attempt = (name, act) => {
            try { act(); log(name, "done"); } catch (error) { log(name, denied(error)); }
        };
        const make = () => dgram.createSocket("udp4");
        const sending = make();
        sending.on("error", () => {});
        await new Promise((done) => sending.send("x", 9, "127.0.0.1", (error) => { log("send", denied(error)); done(); }));
        for (const port of [PORT, 0]) {
            const socket = make();
            const bound = await new Promise((done) => {
                socket.on("error", done);
                socket.on("listening", done);
                socket.bind(port, "127.0.0.1");
            });
            log(port ? "bind" : "bind to any", denied(bound));
            if (bound) continue;
            await new Promise((done) => socket.send("x", 9, "127.0.0.1", (error) => { log("send from it", denied(error)); done(); }));
            await new Promise((done) => socket.connect(9, "127.0.0.1", (error) => { log("connect", denied(error)); done(); }));
            attempt("broadcast", () => socket.setBroadcast(true));
            attempt("join", () => socket.addMembership("239.1.2.3", "127.0.0.1"));
            socket.close();
        }
        attempt("join anywhere", () => make().addMembership("239.1.2.3", "127.0.0.1"));
        process.exit();
    })();"#;
    const NONE: &str = "ERR_ACCESS_DENIED";
    let free = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    let program = PROGRAM.replace("PORT", &port.to_string());
    let of = |network, listen| {
        let run = run(restricted(network, listen), &program);
        assert_eq!(run.err, "");
        run.out
    };
    assert_eq!(
        of(false, Ports::Only(Vec::new())),
        format!(
            "send {NONE} Net\nbind {NONE} Listen\nbind to any {NONE} Listen\n\
             join anywhere {NONE} Listen\n"
        )
    );
    assert_eq!(
        of(true, Ports::Only(Vec::new())),
        format!(
            "send done\nbind {NONE} Listen\nbind to any {NONE} Listen\njoin anywhere {NONE} Listen\n"
        )
    );
    // It hears, and says nothing.
    assert_eq!(
        of(false, Ports::Only(vec![port])),
        format!(
            "send {NONE} Net\nbind done\nsend from it {NONE} Net\nconnect {NONE} Net\n\
             broadcast {NONE} Net\njoin {NONE} Net\nbind to any {NONE} Listen\n\
             join anywhere {NONE} Listen\n"
        )
    );
    assert_eq!(
        of(true, Ports::Only(vec![port])),
        format!(
            "send done\nbind done\nsend from it done\nconnect done\nbroadcast done\njoin done\n\
             bind to any {NONE} Listen\njoin anywhere {NONE} Listen\n"
        )
    );
}

/// What a script does not read is dropped; it does not wait outside of its memory.
#[test]
fn a_flood_does_not_pile_up() {
    let program = r#"(async () => {
        const socket = await open("udp4"), { port } = socket.address();
        let heard = 0;
        socket.on("message", (message) => { heard += message.length; });
        const { Worker } = require("worker_threads");
        const all = new Int32Array(new SharedArrayBuffer(4));
        new Worker(`
            const { workerData: { all, port } } = require("worker_threads"), bytes = Buffer.alloc(8000);
            const socket = require("dgram").createSocket("udp4");
            let left = 4000;
            const next = () => {
                if (left-- > 0) return socket.send(bytes, port, "127.0.0.1", next);
                socket.close();
                all[0] = 1;
                Atomics.notify(all, 0);
            };
            next();
        `, { eval: true, workerData: { all, port } });
        // It hears nothing until everything was sent.
        Atomics.wait(all, 0, 0);
        socket.send("end", port, "127.0.0.1");
        setTimeout(() => {
            log(heard > 0, heard < 4000 * 8000 / 2);
            socket.close();
        }, 200);
    })();"#;
    let run = run(Access::Open, program);
    assert_eq!((run.out.as_str(), run.err.as_str()), ("true true\n", ""));
}
