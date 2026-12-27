//! `net` where what it does depends on the event loop, on memory, or on what a run may do.
//!
//! `sockets_cases.txt` holds programs and what Node 24 prints for them: `### name`, the program,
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

fn run(program: &str) -> Run {
    let program = format!("const net = require('net'), log = console.log;\n{program}");
    run_with(limits(), argv(), |host| host.run_code(&program))
}

#[test]
fn programs_print_what_node_prints() {
    let cases = include_str!("sockets_cases.txt").replace("\r\n", "\n");
    let mut wrong = Vec::new();
    for case in cases.split("### ").skip(1) {
        let (name, rest) = case.split_once('\n').unwrap();
        let (program, expected) = rest.split_once("---\n").unwrap();
        let run = run(program);
        if (run.out.as_str(), run.err.as_str()) != (expected, "") {
            wrong.push(format!(
                "{name}\nprinted:\n{}{}recorded:\n{expected}",
                run.out, run.err
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// What waits to be sent counts as memory of the script.
#[test]
fn a_script_cannot_hoard_what_nobody_reads() {
    let limits = Limits {
        heap_bytes: Some(32 << 20),
        ..limits()
    };
    let run = run_with(limits, argv(), |host| {
        host.run_code(
            "const net = require('net');
             const server = net.createServer({ pauseOnConnect: true }, () => {});
             server.listen(0, '127.0.0.1', () => {
                 for (let i = 0; i < 100; i++) {
                     const socket = net.connect(server.address().port, '127.0.0.1');
                     socket.on('connect', () => socket.write(new Uint8Array(8 << 20)));
                 }
             });",
        )
    });
    assert_eq!(run.out, "", "{}", run.err);
    assert!(run.err.contains("memory"), "{} {}", run.code, run.err);
}

#[test]
fn a_restricted_run_serves_and_connects_only_if_it_may() {
    let program = "const net = require('net'), dns = require('dns');
        const show = (what, error) => console.log(what, error.code, error.permission);
        const server = net.createServer().unref();
        server.on('error', (error) => { show('listen', error); next(); });
        server.listen(0, () => { console.log('listens'); next(); });
        const next = () => net.connect(1, '127.0.0.1').on('error', (error) => {
            show('connect', error);
            if (process.permission.has('net')) return;
            net.connect(1, 'name.invalid').on('error', (error) => show('name', error));
        });";
    let run = |permissions: Permissions| {
        let access = Access::Restricted(permissions);
        let run = run_in(Path::new(ROOT), limits(), access, argv(), |host| {
            host.run_code(program)
        });
        assert_eq!(run.err, "");
        run.out
    };
    assert_eq!(
        run(Permissions::default()),
        "listen ERR_ACCESS_DENIED Listen\nconnect ERR_ACCESS_DENIED Net\n\
         name ERR_ACCESS_DENIED Net\n"
    );
    let serves = Permissions {
        listen: Ports::Every,
        ..Permissions::default()
    };
    assert_eq!(
        run(serves),
        "listens\nconnect ERR_ACCESS_DENIED Net\nname ERR_ACCESS_DENIED Net\n"
    );
    let asks = run(Permissions {
        network: true,
        ..Permissions::default()
    });
    assert_eq!(
        asks,
        "listen ERR_ACCESS_DENIED Listen\nconnect ECONNREFUSED undefined\n"
    );
}
