//! Servers of `http` where what they do depends on time, on memory, or on what a run may do.
//!
//! `servers_cases.txt` holds programs and what Node 24 prints for them: `### name`, the program,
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

#[test]
fn programs_print_what_node_prints() {
    let cases = include_str!("servers_cases.txt").replace("\r\n", "\n");
    let mut wrong = Vec::new();
    for case in cases.split("### ").skip(1) {
        let (name, rest) = case.split_once('\n').unwrap();
        let (program, expected) = rest.split_once("---\n").unwrap();
        let run = run(limits(), program);
        if (run.out.as_str(), run.err.as_str()) != (expected, "") {
            wrong.push(format!(
                "{name}\nprinted:\n{}{}recorded:\n{expected}",
                run.out, run.err
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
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
