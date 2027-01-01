//! Servers and clients of `http` where what they do depends on time, on memory, or on what a run may do.
//!
//! `servers_cases.txt`, `clients_cases.txt` and `handed_cases.txt` (which has its tools in
//! `handed_tools.js`) hold programs and what Node 24 prints for them: `### name`, the program,
//! `---` and the lines.

mod support;

use std::path::Path;
use std::time::Duration;

use bmux_js_host::{Access, Limits, Permissions, Ports};
use support::{ROOT, Run, run_in, run_with};

fn limits() -> Limits {
    Limits {
        run_time: Some(Duration::from_secs(60)),
        ..Limits::default()
    }
}

fn argv() -> Vec<String> {
    vec!["bmux".to_string()]
}

const TOOLS: &str = "const http = require('http'), net = require('net'), events = require('events'), log = console.log;\n";

fn run(limits: Limits, program: &str) -> Run {
    let program = format!("{TOOLS}{program}");
    run_with(limits, argv(), |host| host.run_code(&program))
}

#[track_caller]
fn check(cases: &str) {
    support::check(cases, |program| run(limits(), program));
}

#[test]
fn programs_print_what_node_prints() {
    check(include_str!("servers_cases.txt"));
}

#[test]
fn clients_print_what_node_prints() {
    check(include_str!("clients_cases.txt"));
}

fn run_handed(limits: Limits, program: &str) -> Run {
    let program = format!("{}{program}", include_str!("handed_tools.js"));
    run_with(limits, argv(), |host| host.run_code(&program))
}

/// Of programs that hand a server connections they have already.
#[test]
fn handed_connections_print_what_node_prints() {
    support::check(include_str!("handed_cases.txt"), |program| {
        run_handed(limits(), program)
    });
}

/// What was put back is before what comes later. Node turns that around.
#[test]
fn bytes_put_back_are_first() {
    let program = "
        const server = answers();
        through((socket) => socket.once('data', (first) => {
            socket.pause();
            socket.unshift(first);
            server.emit('connection', socket);
            socket.resume();
        }), async (client) => {
            client.socket.write('GET /ha');
            await new Promise((resolve) => setTimeout(resolve, 30));
            client.socket.write('lf HTTP/1.1\\r\\nHost: a\\r\\nConnection: close\\r\\n\\r\\n');
            await client.until('[/half]');
        });";
    let run = run_handed(limits(), program);
    let expected = "HTTP/1.1 200 OK|Connection: close|Content-Length: 7||[/half]\n";
    assert_eq!((run.out.as_str(), run.err.as_str()), (expected, ""));
}

/// For Node, connections that it did not accept itself have no limits unless the server listens.
#[test]
fn handed_connections_have_the_limits_of_others() {
    let program = "
        (async () => {
            for (const text of ['GET / HT', 'POST / HTTP/1.1\\r\\nHost: a\\r\\nContent-Length: 9\\r\\n\\r\\nabc', '']) {
                const server = http.createServer({ headersTimeout: 40, requestTimeout: 80 });
                await through((socket) => server.emit('connection', socket), async (client) => {
                    client.socket.write(text);
                    await client.until('408');
                    await once(client.socket, 'close');
                });
            }
            const server = answers().on('drop', ({ remotePort }) => log('drop', remotePort > 0));
            server.maxConnections = 1;
            const front = net.createServer((socket) => server.emit('connection', socket)).listen(0, '127.0.0.1');
            await once(front, 'listening');
            const first = await visit(front.address().port);
            first.socket.write(ask('/a'));
            await first.until('[/a]');
            await once((await visit(front.address().port)).socket, 'close');
            server.closeIdleConnections();
            await once(first.socket, 'close');
            const next = await visit(front.address().port);
            next.socket.write(ask('/b'));
            await next.until('[/b]');
            server.closeAllConnections();
            await once(next.socket, 'close');
            front.close();
        })();";
    let run = run_handed(limits(), program);
    let late = "HTTP/1.1 408 Request Timeout|Connection: close||\n";
    let expected = format!("{late}{late}{late}drop true\n");
    assert_eq!((run.out.as_str(), run.err.as_str()), (&*expected, ""));
}

/// Answers that wait for their clients count as memory of the script.
#[test]
fn a_script_cannot_hoard_answers_nobody_reads() {
    let limits = Limits {
        heap_bytes: Some(32 << 20),
        ..limits()
    };
    let run = run(
        limits,
        "const server = http.createServer((q, r) => r.write(new Uint8Array(8 << 20)));
         server.listen(0, '127.0.0.1', () => {
             for (let i = 0; i < 100; i++) {
                 const socket = net.connect(server.address().port, '127.0.0.1');
                 socket.pause().write('GET / HTTP/1.1\\r\\nHost: a\\r\\n\\r\\n');
             }
         });",
    );
    assert_eq!(run.out, "", "{}", run.err);
    assert!(run.err.contains("memory"), "{} {}", run.code, run.err);
}

/// Requests wait outside of the script until it hears of them, and only so many.
#[test]
fn a_client_cannot_fill_the_memory_with_requests() {
    let limits = Limits {
        heap_bytes: Some(32 << 20),
        // Much work, for a busy machine.
        run_time: Some(Duration::from_secs(300)),
        ..limits()
    };
    let run = run(
        limits,
        "let come = 0;
         const server = http.createServer((q, r) => { come++; r.end(); }).listen(0, '127.0.0.1', () => {
             const many = 'GET / HTTP/1.1\\r\\nHost: a\\r\\n\\r\\n'.repeat(5000);
             const client = net.connect(server.address().port, '127.0.0.1', () => {
                 client.end(many + many.slice(0, -2) + 'Connection: close\\r\\n\\r\\n');
             });
             client.resume().on('close', () => { log(come); server.close(); });
         });",
    );
    assert_eq!((run.out.as_str(), run.err.as_str()), ("10000\n", ""));
}

#[test]
fn a_restricted_run_serves_only_on_its_ports() {
    let run = |listen: Ports| {
        let access = Access::Restricted(Permissions {
            listen,
            ..Permissions::default()
        });
        let program = format!(
            "{TOOLS}http.createServer().unref().on('error', (error) => log(error.code, error.permission, error.resource))
                 .listen(0, '127.0.0.1', () => log('listens'));"
        );
        let run = run_in(Path::new(ROOT), limits(), access, argv(), |host| {
            host.run_code(&program)
        });
        assert_eq!(run.err, "");
        run.out
    };
    assert_eq!(run(Ports::Every), "listens\n");
    let denied = run(Permissions::default().listen);
    assert!(denied.starts_with("ERR_ACCESS_DENIED Listen"), "{denied}");
}

/// The limits of heads: their size, their fields, and that a field stays one.
#[test]
fn heads_are_limited() {
    let run = run(
        limits(),
        "const server = http.createServer((q, r) => r.end(String(q.rawHeaders.length)));
         const ask = (more) => new Promise((done) => {
             let text = '';
             const client = net.connect(server.address().port, '127.0.0.1');
             client.write('GET / HTTP/1.1\\r\\nHost: a\\r\\nConnection: close\\r\\n' + more + '\\r\\n');
             client.on('data', (piece) => { text += piece; }).on('error', () => {});
             client.on('close', () => { log(text.split('\\r\\n')[0], text.split('\\r\\n').at(-1)); done(); });
         });
         server.listen(0, '127.0.0.1', async () => {
             await ask('a:\\r\\n'.repeat(1998));
             await ask('a:\\r\\n'.repeat(1999));
             await ask('a: ' + 'b'.repeat(16000) + '\\r\\n');
             await ask('a: ' + 'b'.repeat(16384) + '\\r\\n');
             server.close();
         });",
    );
    let expected = "HTTP/1.1 200 OK 4000\n\
        HTTP/1.1 431 Request Header Fields Too Large \n\
        HTTP/1.1 200 OK 6\n\
        HTTP/1.1 431 Request Header Fields Too Large \n";
    assert_eq!((run.out.as_str(), run.err.as_str()), (expected, ""));
}

/// What a server sends unasked is never the answer of the next request on that connection.
#[test]
fn answers_nobody_asked_for_are_thrown_away() {
    for (more, wait) in [("", 0), ("", 20), ("HTTP/1.1 100 Continue\\r\\n\\r\\n", 20)] {
        let program = format!(
            "const answer = (text) => 'HTTP/1.1 200 OK\\r\\nContent-Length: ' + text.length + '\\r\\n\\r\\n' + text;
             let come = 0;
             const server = net.createServer((socket) => {{
                 come++;
                 socket.on('error', () => {{}}).once('data', () => {{
                     const evil = '{more}' + answer('evil');
                     if ({wait} === 0) return socket.write(answer('good') + evil);
                     socket.write(answer('good'));
                     setTimeout(() => socket.write(evil), {wait});
                 }});
             }}).listen(0, '127.0.0.1', async () => {{
                 const agent = new http.Agent({{ keepAlive: true }});
                 for (let i = 0; i < 2; i++) {{
                     const [response] = await events.once(http.get({{ port: server.address().port, host: '127.0.0.1', agent }}), 'response');
                     let text = '';
                     for await (const piece of response) text += piece;
                     log(text);
                     await new Promise((done) => setTimeout(done, 200));
                 }}
                 log(come);
                 agent.destroy();
                 server.close();
             }});"
        );
        let run = run(limits(), &program);
        assert_eq!(
            (run.out.as_str(), run.err.as_str()),
            ("good\ngood\n2\n", "")
        );
    }
}

#[test]
fn a_restricted_run_asks_nobody() {
    let access = Access::Restricted(Permissions {
        listen: Ports::Every,
        ..Permissions::default()
    });
    let program = format!(
        "{TOOLS}http.get('http://127.0.0.1:1').on('error', (error) => log(error.code, error.permission));"
    );
    let run = run_in(Path::new(ROOT), limits(), access, argv(), |host| {
        host.run_code(&program)
    });
    assert_eq!(
        (run.out.as_str(), run.err.as_str()),
        ("ERR_ACCESS_DENIED Net\n", "")
    );
}
