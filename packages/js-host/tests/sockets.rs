//! `net` where what it does depends on the event loop, on memory, or on what a run may do.
//!
//! `sockets_cases.txt` holds programs and what Node 24 prints for them: `### name`, the program,
//! `---` and the lines. `paths_cases.txt` and `socket_files_cases.txt` are the same for sockets with
//! a path, the second for those that are files. The first begins with what all of them begin with.

mod support;

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::Duration;

#[cfg(unix)]
use bmux_js_host::Place;
use bmux_js_host::{Access, Limits, Permissions, Ports};
use support::{ROOT, Run, check, run_in, run_with};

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

fn check_paths(cases: &str) {
    let all = include_str!("paths_cases.txt").replace("\r\n", "\n");
    let (tools, _) = all.split_once("### ").unwrap();
    check(cases, |program| {
        run_with(limits(), argv(), |host| {
            host.run_code(&format!("{tools}{program}"))
        })
    });
}

#[test]
fn sockets_with_a_path_are_as_in_node() {
    check_paths(include_str!("paths_cases.txt"));
}

#[cfg(unix)]
#[test]
fn files_of_sockets_are_as_in_node() {
    let mut cases = include_str!("socket_files_cases.txt").to_string();
    if !LINUX {
        // The other systems have a number of their own for a file that is no socket.
        for name in ["file", "."] {
            let refused = |code: &str| {
                format!("Error {code} connect {name} undefined undefined connect {code} {name}\n")
            };
            let recorded = refused("ECONNREFUSED");
            assert!(cases.contains(&recorded));
            cases = cases.replace(&recorded, &refused("ENOTSOCK"));
        }
    }
    check_paths(&cases);
}

#[cfg(unix)]
const LINUX: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// What a restricted run is told about `\0abstract`: that it is refused, or where no system knows
/// such names, that it is no name.
#[cfg(unix)]
fn refused_abstract(need: &str) -> String {
    if LINUX {
        format!("\0abstract ERR_ACCESS_DENIED {need} \n")
    } else {
        "\0abstract EINVAL undefined \n".to_string()
    }
}

/// Two directories, the first open to a script. A server is in the second, and links in the first
/// lead there.
#[cfg(unix)]
#[allow(clippy::disallowed_types)] // The server of the test.
struct Site {
    root: PathBuf,
    server: std::os::unix::net::UnixListener,
}

#[cfg(unix)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files of the test.
impl Site {
    fn new() -> Self {
        use std::os::unix::fs::symlink;

        let root = std::fs::canonicalize(bmux_test_tmp::scratch_dir("js")).unwrap();
        std::fs::create_dir(root.join("open")).unwrap();
        std::fs::create_dir(root.join("closed")).unwrap();
        let server = std::os::unix::net::UnixListener::bind(root.join("closed/s")).unwrap();
        server.set_nonblocking(true).unwrap();
        symlink(root.join("closed/s"), root.join("open/link")).unwrap();
        symlink(root.join("closed/new"), root.join("open/dangling")).unwrap();
        symlink(root.join("closed"), root.join("open/above")).unwrap();
        Self { root, server }
    }

    /// What `program` prints, which has the helpers of the tests here, and whether the server heard
    /// of it. It may not leave anything.
    fn run(&self, program: &str, permissions: Permissions) -> (String, bool) {
        let root = self.root.to_str().unwrap();
        let program = format!(
            "const net = require('net'), http = require('http'), https = require('https'), tls = require('tls'), log = console.log, root = '{root}/';
             const said = (what, thing, good) => new Promise((resolve) => {{
                 thing.on('error', (error) => {{
                     const knows = /closed/.test(error.message + error.resource) && !/closed/.test(what);
                     log(what, error.code, error.permission, knows ? 'tells ' + error.message : ''); resolve();
                 }}).on(good, () => {{ log(what, good); (thing.destroy ?? thing.close).call(thing); resolve(); }});
             }});
             const connects = (path) => said(path, net.connect(path[0] === '\\0' ? path : root + path), 'connect');
             const listens = (path, more) => said(path, net.createServer().listen({{ path: path[0] === '\\0' ? path : root + path, ...more }}), 'listening');
             (async () => {{ {program} }})();"
        );
        let access = Access::Restricted(permissions);
        let run = run_in(Path::new(ROOT), limits(), access, argv(), |host| {
            host.run_code(&program)
        });
        assert_eq!(run.err, "");
        let names = |name: &str| {
            let mut all: Vec<_> = std::fs::read_dir(self.root.join(name))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            all.sort();
            all
        };
        assert_eq!(names("closed"), ["s"]);
        assert_eq!(names("open"), ["above", "dangling", "link"]);
        let mut is_heard = false;
        while self.server.accept().is_ok() {
            is_heard = true;
        }
        (run.out, is_heard)
    }

    fn places(&self) -> Vec<Place> {
        vec![Place::Under(self.root.join("open"))]
    }
}

#[cfg(unix)]
#[test]
fn a_path_needs_the_network_and_reading_and_writing() {
    let site = Site::new();
    let all = || vec![Place::Everywhere];
    let connects = "await connects('closed/s');";
    let network = Permissions {
        network: true,
        ..Permissions::default()
    };
    for (permissions, expected) in [
        (
            Permissions {
                read: all(),
                write: all(),
                listen: Ports::Every,
                child_process: true,
                ..Permissions::default()
            },
            "Net",
        ),
        (network.clone(), "FileSystemRead"),
        (
            Permissions {
                write: all(),
                ..network.clone()
            },
            "FileSystemRead",
        ),
        (
            Permissions {
                read: all(),
                ..network.clone()
            },
            "FileSystemWrite",
        ),
    ] {
        let (out, is_heard) = site.run(connects, permissions);
        assert_eq!(out, format!("closed/s ERR_ACCESS_DENIED {expected} \n"));
        assert!(!is_heard);
    }
    let open = Permissions {
        read: all(),
        write: all(),
        ..network
    };
    let (out, is_heard) = site.run(
        "await connects('closed/s'); await connects('open/link');",
        open,
    );
    assert_eq!(out, "closed/s connect\nopen/link connect\n");
    assert!(is_heard);
}

/// By no way, and through no link; no error tells where that leads.
#[cfg(unix)]
#[test]
fn a_socket_outside_of_the_open_directory_is_not_reached() {
    let site = Site::new();
    let permissions = Permissions {
        network: true,
        read: site.places(),
        write: site.places(),
        listen: Ports::Every,
        ..Permissions::default()
    };
    let program = r"
        const server = net.createServer((socket) => socket.end()).listen(root + 'open/s');
        await require('events').once(server, 'listening');
        await connects('open/s');
        require('fs').symlinkSync('s', root + 'open/own');
        await connects('open/own');
        require('fs').unlinkSync(root + 'open/own');
        server.close();
        for (const path of ['closed/s', 'open/link', 'open/above/s', 'open/../closed/s', 'closed/none', 'open/none', '\0abstract']) await connects(path);
        for (const path of ['closed/s', 'open/link']) {
            const socketPath = root + path;
            await said(path, http.get({ socketPath }), 'response');
            await said(path, http.get({ socketPath, agent: false }), 'response');
            await said(path, http.get({ socketPath, agent: new http.Agent({ keepAlive: true }) }), 'response');
            await said(path, http.get({ agent: new http.Agent({ socketPath }) }), 'response');
            await said(path, http.get({ createConnection: () => net.connect({ path: socketPath }) }), 'response');
            await said(path, https.get({ socketPath, rejectUnauthorized: false }), 'response');
            await said(path, tls.connect({ path: socketPath }), 'secureConnect');
        }
    ";
    let (out, is_heard) = site.run(program, permissions);
    let refused = |path: &str| format!("{path} ERR_ACCESS_DENIED FileSystemRead \n");
    let mut expected = "open/s connect\nopen/own connect\n".to_string();
    for path in [
        "closed/s",
        "open/link",
        "open/above/s",
        "open/../closed/s",
        "closed/none",
    ] {
        expected.push_str(&refused(path));
    }
    expected.push_str("open/none ENOENT undefined \n");
    expected.push_str(&refused_abstract("FileSystemRead"));
    for path in ["closed/s", "open/link"] {
        expected.push_str(&refused(path).repeat(7));
    }
    assert_eq!(out, expected);
    assert!(!is_heard);
}

#[cfg(unix)]
#[test]
fn a_server_at_a_path_needs_to_serve_and_to_write() {
    let site = Site::new();
    let program = r"
        const modes = { readableAll: true, writableAll: true };
        for (const path of ['open/new', 'closed/new', 'closed/s', 'open/link', 'open/dangling', 'open/above/new', 'open/none/new', '\0abstract']) {
            await listens(path, modes);
            if (path[0] !== '\0') await said(path, http.createServer().listen({ path: root + path }), 'listening');
        }
    ";
    let ports = Permissions {
        network: true,
        read: vec![Place::Everywhere],
        write: vec![Place::Everywhere],
        listen: Ports::Only(vec![3000]),
        ..Permissions::default()
    };
    let (out, _) = site.run(
        "await listens('open/new'); await listens('\\0abstract');",
        ports,
    );
    assert_eq!(
        out,
        "open/new ERR_ACCESS_DENIED Listen \n".to_string() + &refused_abstract("Listen")
    );
    let serves = Permissions {
        read: vec![Place::Everywhere],
        listen: Ports::Every,
        ..Permissions::default()
    };
    let (out, _) = site.run(
        "await listens('open/new'); await listens('\\0abstract');",
        serves.clone(),
    );
    assert_eq!(
        out,
        "open/new ERR_ACCESS_DENIED FileSystemWrite \n".to_string()
            + &refused_abstract("FileSystemWrite")
    );
    let writes = Permissions {
        write: site.places(),
        ..serves
    };
    let (out, is_heard) = site.run(program, writes);
    let refused = |path: &str| format!("{path} ERR_ACCESS_DENIED FileSystemWrite \n");
    let mut expected = "open/new listening\n".repeat(2);
    for path in [
        "closed/new",
        "closed/s",
        "open/link",
        "open/dangling",
        "open/above/new",
    ] {
        expected.push_str(&refused(path).repeat(2));
    }
    expected.push_str(&"open/none/new EACCES undefined \n".repeat(2));
    expected.push_str(&refused_abstract("FileSystemWrite"));
    assert_eq!(out, expected);
    assert!(!is_heard);
}
