//! The global `WebSocket`. The programs are in `web_sockets`, with what Node 24 prints for them.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The processes of tests.

use std::path::Path;
use std::process::{Command, Stdio};

fn run(args: &[&str]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bmux-js"));
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "ALL_PROXY"] {
        command.env_remove(name).env_remove(name.to_lowercase());
    }
    let output = command
        .args(args)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/web_sockets"))
        .stdin(Stdio::null())
        .env_remove("NODE_USE_ENV_PROXY")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    [output.stdout, output.stderr]
        .map(|text| String::from_utf8(text).unwrap())
        .concat()
}

#[track_caller]
fn check(file: &str, expected: &str) {
    let (output, expected) = (run(&[file]), expected.replace("\r\n", "\n"));
    for (at, (line, expected)) in output.lines().zip(expected.lines()).enumerate() {
        assert_eq!(line, expected, "line {}", at + 1);
    }
    assert_eq!(output.lines().count(), expected.lines().count(), "{output}");
}

#[test]
fn the_class_is_as_in_node() {
    check("class.mjs", include_str!("web_sockets/class.out"));
}

#[test]
fn connections_end_as_in_node() {
    check("endings.mjs", include_str!("web_sockets/endings.out"));
}

/// Node's events have no error in them.
#[test]
fn errors_say_why() {
    let code = r#"
        import { createServer } from "node:net";
        import { frame, paths, reader, server, url } from "./server.mjs";
        paths["/bad-opcode"] = (socket) => { socket.write(frame(3, "")); reader(socket, () => socket.end()); };
        paths["/ends"] = (socket) => socket.end();
        const run = (url) => new Promise((done) => {
            const socket = new WebSocket(url);
            socket.onerror = ({ error, message }) => console.log(error instanceof Error, message === error.message, error.code, message);
            socket.onclose = () => done();
        });
        for (const path of ["/bad-opcode", "/ends", "/refuses", "/wrong-key"]) await run(url + path);
        await run("ws://127.0.0.1:1/");
        // A port where nobody listens any more.
        const other = createServer();
        const port = await new Promise((done) => other.listen(0, "127.0.0.1", () => done(other.address().port)));
        await new Promise((done) => other.close(done));
        await run(`ws://127.0.0.1:${port}/`);
        server.close();
        server.closeAllConnections();
        process.exit();
    "#;
    let output = run(&["--as-node", "--input-type=module", "--eval", code]);
    let lines: Vec<_> = output.lines().collect();
    assert_eq!(lines.len(), 6, "{output}");
    assert!(lines.iter().all(|line| line.starts_with("true true ")));
    for (line, part) in lines.iter().zip([
        "opcode",
        "without a close frame",
        "401",
        "Sec-WebSocket-Accept",
        "bad port",
        "ECONNREFUSED",
    ]) {
        assert!(line.contains(part), "{part}: {output}");
    }
}

/// Such headers would make another request of it.
#[test]
fn the_handshake_is_not_the_scripts() {
    let code = r#"
        import { asked, server, url } from "./server.mjs";
        const names = ["host", "connection", "upgrade", "content-length", "transfer-encoding", "sec-websocket-key", "sec-websocket-version", "sec-websocket-protocol", "sec-websocket-extensions"];
        const headers = Object.fromEntries([...names, "x-own"].map((name) => [name, "5"]));
        await new Promise((done) => {
            const socket = new WebSocket(`${url}/own`, { headers });
            socket.onopen = () => socket.close();
            socket.onerror = ({ error }) => console.log(error);
            socket.onclose = done;
        });
        const [[, got]] = asked;
        console.log(names.filter((name) => got[name] === "5").join(), got["x-own"]);
        server.close();
        server.closeAllConnections();
    "#;
    let output = run(&["--as-node", "--input-type=module", "--eval", code]);
    assert_eq!(output, " 5\n");
}

#[test]
fn a_restricted_run_needs_the_permission() {
    let code = r#"
        const socket = new WebSocket("ws://127.0.0.1:1000/");
        socket.onerror = ({ error }) => console.log(error.code, error.permission);
        socket.onclose = ({ code }) => console.log(code, socket.readyState);
    "#;
    let output = run(&["--permission", "--eval", code]);
    assert_eq!(output, "ERR_ACCESS_DENIED Net\n1006 3\n");
}

/// Both directions wait for who reads slowly, and what comes is bounded by the script's memory.
#[test]
fn memory_is_bounded() {
    let code = r#"
        import { frame, paths, reader, server, url } from "./server.mjs";
        const piece = Buffer.alloc(1 << 20, 1), COUNT = 300;
        // More than fits, in one message.
        let told;
        paths["/huge"] = (socket) => { socket.write(frame(2, "", { claim: 200 << 20 })); told = new Promise((done) => reader(socket, (opcode, data) => { socket.end(); done(data.readUInt16BE(0)); })); };
        await new Promise((done) => {
            const socket = new WebSocket(`${url}/huge`);
            socket.onclose = ({ code }) => { console.log(code); done(); };
        });
        console.log(await told);
        // More than fits, in many of them: what sends has to wait.
        let sent = 0, ahead = 0, seen = 0;
        paths["/many"] = async (socket) => {
            for (; sent < COUNT; sent++) if (!socket.write(frame(2, piece))) await new Promise((done) => socket.once("drain", done));
            socket.on("data", () => socket.end());
        };
        await new Promise((done) => {
            const socket = new WebSocket(`${url}/many`);
            socket.binaryType = "arraybuffer";
            socket.onmessage = ({ data }) => {
                if (data.byteLength !== piece.length) console.log("short");
                ahead = Math.max(ahead, sent - seen);
                if (++seen === COUNT) socket.close();
            };
            socket.onclose = done;
        });
        console.log(seen, ahead < 100);
        // A close goes after all that waits, and nobody is stuck if the connection goes away.
        paths["/slow"] = (socket) => { socket.pause(); setTimeout(() => socket.destroy(), 50); };
        await new Promise((done) => {
            const socket = new WebSocket(`${url}/slow`);
            socket.onopen = () => { for (let i = 0; i < 20; i++) socket.send(piece); console.log(socket.bufferedAmount); };
            socket.onclose = ({ code }) => { console.log(code, socket.bufferedAmount); done(); };
        });
        server.close();
        server.closeAllConnections();
    "#;
    let args = [
        "--as-node",
        "--max-old-space-size=100",
        "--input-type=module",
        "--eval",
    ];
    let output = run(&[&args[..], &[code]].concat());
    assert_eq!(output, "1006\n1009\n300 true\n20971520\n1006 0\n");
}

/// Proxies count as for `fetch`, and get a `CONNECT`.
#[test]
fn proxies_are_used_if_the_user_says_so() {
    let code = r#"
        import { connect } from "node:net";
        import { createServer } from "node:http";
        import { spawn } from "node:child_process";
        import { url, server } from "./server.mjs";
        const proxy = createServer().on("connect", (request, socket) => {
            console.log("CONNECT", request.url === new URL(url).host);
            const other = connect(new URL(url).port, "127.0.0.1", () => { socket.write("HTTP/1.1 200 OK\r\n\r\n"); socket.pipe(other).pipe(socket); });
            for (const one of [socket, other]) one.on("error", () => {});
        });
        await new Promise((done) => proxy.listen(0, "127.0.0.1", done));
        for (const use of ["1", ""]) {
            process.env.NODE_USE_ENV_PROXY = use;
            const code = `const s = new WebSocket("${url}/echo"); s.onopen = () => s.send("through"); s.onmessage = ({ data }) => { console.log(data); s.close(); };`;
            const child = spawn(process.execPath, ["--eval", code], { stdio: "inherit", env: { ...process.env, HTTP_PROXY: `http://127.0.0.1:${proxy.address().port}` } });
            await new Promise((done) => child.on("close", done));
        }
        for (const one of [proxy, server]) { one.close(); one.closeAllConnections(); }
        process.exit();
    "#;
    let output = run(&["--as-node", "--input-type=module", "--eval", code]);
    assert_eq!(output, "CONNECT true\nthrough\nthrough\n");
}

/// The end of the program waits for no server, whatever its sockets are at.
#[test]
fn the_program_ends_without_the_server() {
    let code = r#"
        import { paths, server, url } from "./server.mjs";
        paths["/deaf"] = (socket) => { socket.pause(); };
        const sockets = ["open", "closing", "sending"].map((name) => [name, new WebSocket(`${url}/deaf`)]);
        await Promise.all(sockets.map(([name, socket]) => new Promise((done) => { socket.onopen = done; })));
        for (const [name, socket] of sockets) {
            socket.onclose = () => console.log("closed", name);
            if (name === "sending") for (let i = 0; i < 20; i++) socket.send(new Uint8Array(1 << 20));
            if (name !== "open") socket.close();
        }
        // One that is still connecting.
        new WebSocket(`${url}/deaf`).onopen = () => console.log("open");
        const start = performance.now();
        process.on("exit", () => console.log("exit", performance.now() - start < 20_000));
        END
    "#;
    // By itself the program goes on while there are sockets, as in Node.
    let exit = code.replace("END", "process.exit();");
    let output = run(&["--as-node", "--input-type=module", "--eval", &exit]);
    assert_eq!(output, "exit true\n");
    let throws = code.replace("END", "throw 'enough';");
    let output = run(&["--as-node", "--input-type=module", "--eval", &throws]);
    assert!(
        output.contains("enough") && output.contains("exit true\n"),
        "{output}"
    );
    assert!(!output.contains("closed"), "{output}");
}
