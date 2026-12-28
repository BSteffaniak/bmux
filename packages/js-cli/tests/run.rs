//! The program as a shell sees it: arguments, output, exit codes, limits and pipes.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn program(arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_bmux-js"));
    command
        .args(arguments)
        .env("TZ", "UTC")
        .current_dir(corpus())
        .stdin(Stdio::null());
    command
}

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../js-host/tests/corpus")
}

fn run(arguments: &[&str]) -> (i32, String, String) {
    let Output {
        status,
        stdout,
        stderr,
    } = program(arguments).output().unwrap();
    (
        status.code().unwrap(),
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap(),
    )
}

/// What a script of the corpus prints, whichever line ends a checkout gave the recording.
fn recorded(name: &str) -> String {
    let text = std::fs::read_to_string(corpus().join(name)).unwrap();
    text.replace("\r\n", "\n")
}

#[test]
fn files_run_with_their_arguments() {
    let expected = recorded("process.js.out");
    for arguments in [
        &["process.js", "one", "two three"][..],
        &["run", "process.js", "one", "two three"],
        &["--max-heap", "64", "./process.js", "one", "two three"],
    ] {
        let (code, out, err) = run(arguments);
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (3, expected.as_str(), "")
        );
    }
    let (_, out, _) = run(&[
        "-p",
        "process.argv.slice(1).concat(process.env.TZ, process.cwd().endsWith('corpus'))",
        "a",
        "-b",
    ]);
    assert_eq!(out, "[ 'a', '-b', 'UTC', true ]\n");
}

#[test]
fn typescript_runs() {
    let expected = recorded("typescript.ts.out");
    assert_eq!(run(&["typescript.ts"]), (0, expected, String::new()));
    let (code, out, _) = run(&["-p", "(1 as number) + 1"]);
    assert_eq!((code, out.as_str()), (0, "2\n"));
    let (_, help, _) = run(&["--help"]);
    assert!(help.contains("erased, not checked"), "{help}");
}

#[test]
fn exit_codes_say_how_a_run_ended() {
    for (arguments, expected, report) in [
        (&["-e", "1"][..], 0, ""),
        (&["-e", "process.exit(7)"], 7, ""),
        (
            &["-e", "throw new Error('x')"],
            1,
            "Uncaught Error: x\n    at [eval]:1:7",
        ),
        (&["-e", "Promise.reject(1)"], 1, "Uncaught (in promise) 1"),
        (&["-e", "let let"], 1, "SyntaxError"),
        (&["none.js"], 1, "Cannot run 'none.js'"),
        (
            &["-e", "await new Promise(() => {})"],
            13,
            "top-level await",
        ),
        (
            &["--turn-limit", "0.05", "-e", "for (;;);"],
            124,
            "(0.05 s)",
        ),
        (
            &["--time-limit", "0.05", "-e", "setInterval(() => {}, 1)"],
            124,
            "(0.05 s)",
        ),
        (
            &["--max-heap", "16", "-e", "for (const a = [];;) a.push([])"],
            1,
            "(16 MB)",
        ),
        (&[], 0, ""),
        (&["--nope"], 2, "--nope"),
        (&["--time-limit", "0", "-e", "1"], 2, "--time-limit"),
    ] {
        let (code, out, err) = run(arguments);
        assert_eq!((code, out.as_str()), (expected, ""), "{arguments:?}: {err}");
        assert!(err.contains(report), "{arguments:?}: {err}");
        assert_eq!(err.is_empty(), report.is_empty(), "{arguments:?}: {err}");
    }
    let (code, help, _) = run(&["--help"]);
    assert_eq!(code, 0);
    assert!(help.contains("--max-heap"), "{help}");
}

/// Without a terminal there is no prompt: standard input is the program.
#[test]
fn standard_input_is_a_program() {
    use std::io::Write as _;
    for arguments in [&[][..], &["-", "a"], &["run", "-", "a"]] {
        let mut child = program(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let code = "{ a: 1 }\nconsole.log(process.argv.slice(1)); await null; process.exit(3)";
        child
            .stdin
            .take()
            .unwrap()
            .write_all(code.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let expected = if arguments.is_empty() {
            "[]\n"
        } else {
            "[ 'a' ]\n"
        };
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
        assert!(output.stderr.is_empty(), "{output:?}");
        assert_eq!(output.status.code(), Some(3));
    }
}

#[test]
fn packages_are_installed_from_a_lock_file() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join("install");
    let _ = std::fs::remove_dir_all(&directory);
    let project = directory.join("p");
    std::fs::create_dir_all(&project).unwrap();
    let install = |arguments: &[&str]| {
        let mut command = program(&[]);
        command.args(arguments).current_dir(&project);
        // Nothing of the person's who runs the tests.
        for name in ["HOME", "USERPROFILE", "LOCALAPPDATA"] {
            command.env(name, &directory);
        }
        let output = command.env_remove("XDG_CACHE_HOME").output().unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (
            output.status.code().unwrap(),
            text(output.stdout),
            text(output.stderr),
        )
    };
    std::fs::write(project.join("package.json"), "{}").unwrap();
    let (code, out, err) = install(&["install"]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert!(
        err.starts_with("error: There is no package-lock.json here"),
        "{err}"
    );
    let (code, _, err) = install(&["install", "--omit=all"]);
    assert_eq!(code, 2);
    assert!(
        err.starts_with("error: --omit is dev, optional or peer"),
        "{err}"
    );
    let (code, _, err) = install(&["install", "left-pad"]);
    assert_eq!(code, 2, "{err}");

    let lock = r#"{"lockfileVersion": 3, "packages": {"": {}}}"#;
    std::fs::write(project.join("package-lock.json"), lock).unwrap();
    let expected = (0, "Installed 0 packages\n".to_string(), String::new());
    assert_eq!(install(&["install"]), expected);
    assert!(project.join("node_modules/.package-lock.json").is_file());

    std::fs::write(project.join("install"), "console.log('a script')").unwrap();
    let expected = (0, "a script\n".to_string(), String::new());
    assert_eq!(install(&["run", "install"]), expected);
}

/// A registry on this machine that has one package, whose install script waits for a file: with
/// the program itself, Ctrl-C and a kill in the middle.
#[test]
#[cfg(unix)]
fn install_scripts_end_with_the_install_or_hold_its_lock() {
    use std::io::{Read as _, Write as _};
    use std::time::{Duration, Instant};

    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join("install-scripts");
    let _ = std::fs::remove_dir_all(&directory);
    let project = directory.join("p");
    std::fs::create_dir_all(&project).unwrap();
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/", server.local_addr().unwrap());
    std::fs::write(directory.join(".npmrc"), format!("registry={address}")).unwrap();

    // The program makes the archive and the lock file itself.
    let make = r#"
        const fs = require('fs'), zlib = require('zlib'), crypto = require('crypto');
        const install = 'echo \x1b]0; $$; touch ../../started; ' +
            'while [ ! -e ../../go ]; do sleep 0.1; done; echo x > made';
        const text = Buffer.from(JSON.stringify({ name: 'a', version: '1.0.0', scripts: { install } }));
        const header = Buffer.alloc(512);
        header.write('package/package.json');
        header.write('0000644\0', 100);
        header.write(text.length.toString(8).padStart(11, '0') + '\0', 124);
        header.write('        0', 148);
        const sum = header.reduce((all, byte) => all + byte, 0);
        header.write(sum.toString(8).padStart(6, '0') + '\0 ', 148);
        const tar = Buffer.concat([header, text, Buffer.alloc(2048 - (text.length % 512))]);
        const archive = zlib.gzipSync(tar);
        const integrity = 'sha512-' + crypto.createHash('sha512').update(archive).digest('base64');
        const resolved = process.argv[2] + 'a/-/a-1.0.0.tgz';
        const root = { dependencies: { a: '1.0.0' } };
        const packages = { '': root, 'node_modules/a': { version: '1.0.0', resolved, integrity } };
        fs.writeFileSync('../a.tgz', archive);
        fs.writeFileSync('package.json', JSON.stringify(root));
        fs.writeFileSync('package-lock.json', JSON.stringify({ lockfileVersion: 3, packages }));
    "#;
    std::fs::write(project.join("make.js"), make).unwrap();
    let made = program(&["make.js", &address])
        .current_dir(&project)
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let archive = std::fs::read(directory.join("a.tgz")).unwrap();
    std::thread::spawn(move || {
        for stream in server.incoming() {
            let mut stream = stream.unwrap();
            let mut request = [0; 4096];
            let _ = stream.read(&mut request);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                archive.len()
            );
            let _ = stream.write_all(&[head.as_bytes(), &archive].concat());
        }
    });
    // Only its presence matters: the script is one for `sh`.
    let node = directory.join("node");
    std::fs::write(&node, "#!/bin/sh\n").unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    std::fs::set_permissions(&node, mode).unwrap();
    let path = format!("{}:{}", directory.display(), std::env::var("PATH").unwrap());

    let install = |arguments: &[&str]| {
        let mut command = program(&["install"]);
        command
            .args(arguments)
            .current_dir(&project)
            .env("HOME", &directory)
            .env("PATH", &path)
            .env_remove("XDG_CACHE_HOME")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.spawn().unwrap()
    };
    let started = project.join("started");
    let until_started = || {
        let begin = Instant::now();
        while !started.exists() {
            assert!(begin.elapsed() < Duration::from_secs(60), "no script runs");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::remove_file(&started).unwrap();
    };
    let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();

    let child = install(&["--allow-scripts=a"]);
    until_started();
    let number = child.id().to_string();
    let sent = Command::new("sh")
        .args(["-c", "kill -INT $0", &number])
        .status();
    assert!(sent.unwrap().success());
    let ended = child.wait_with_output().unwrap();
    let error = text(ended.stderr);
    assert_eq!(ended.status.code(), Some(130), "{error}");
    assert!(error.contains("a@1.0.0: > install: echo"), "{error}");
    assert!(!error.contains('\x1b'), "{error}");
    assert!(!project.join("node_modules").exists());

    let mut child = install(&["--allow-scripts=a"]);
    until_started();
    child.kill().unwrap();
    child.wait().unwrap();
    let ended = install(&[]).wait_with_output().unwrap();
    let error = text(ended.stderr);
    assert!(error.contains("or a script that one started"), "{error}");
    // Now the script ends, but nobody is there to say that it did.
    std::fs::write(project.join("go"), "").unwrap();
    let begin = Instant::now();
    let output = loop {
        let ended = install(&[]).wait_with_output().unwrap();
        if ended.status.success() {
            break text(ended.stdout);
        }
        assert!(begin.elapsed() < Duration::from_secs(60), "{ended:?}");
    };
    assert!(
        output.starts_with("Undid an install that broke off\n"),
        "{output}"
    );
    assert!(output.contains("which did not run: a@1.0.0"), "{output}");
    assert!(!project.join("node_modules/a/made").exists());

    let ended = install(&["--allow-scripts=a@1.0.0"])
        .wait_with_output()
        .unwrap();
    assert!(ended.status.success(), "{ended:?}");
    assert!(text(ended.stdout).contains("Ran the install scripts of a@1.0.0"));
    assert!(project.join("node_modules/a/made").exists());
}

#[test]
fn code_imports_from_the_working_directory() {
    let import = "import('./modules/data.json').then((m) => console.log(typeof m.default))";
    for code in [import.to_string(), format!("await 0; {import}")] {
        assert_eq!(run(&["-e", &code]), (0, "object\n".into(), String::new()));
    }
}

/// Recursion ends in a `RangeError` that scripts can catch, not in a crash.
#[test]
fn deep_recursion_is_an_exception() {
    for code in [
        "function f() { return f() + 1 } try { f() } catch (e) { console.log(e.name) }",
        "const f = () => [1].map(f); try { f() } catch (e) { console.log(e.name) }",
        "let a = []; for (let i = 0; i < 1e6; i++) a = [a]; try { JSON.stringify(a) } catch (e) { console.log(e.name) }",
        "const f = { toString() { return `${f}` } }; try { `${f}` } catch (e) { console.log(e.name) }",
    ] {
        let (status, out, err) = run(&["-e", code]);
        assert_eq!((status, out.as_str()), (0, "RangeError\n"), "{code}: {err}");
    }
}

#[test]
fn a_reader_that_goes_away_ends_the_run_quietly() {
    let mut child = program(&["-e", "for (;;) console.log('line')"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0; 5];
    let mut out = child.stdout.take().unwrap();
    out.read_exact(&mut first).unwrap();
    assert_eq!(&first, b"line\n");
    drop(out);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(141));
    assert!(output.stderr.is_empty());
}

#[test]
fn options_restrict_what_a_script_reaches() {
    let load = "try { process.loadEnvFile('modules/data.json'); console.log('read') } catch (e) { console.log(e.code) }";
    assert_eq!(run(&["-e", load]), (0, "read\n".into(), String::new()));
    let (_, out, _) = run(&["--permission", "-e", load]);
    assert_eq!(out, "ERR_ACCESS_DENIED\n");
    for place in ["*", "modules", "./modules/*", "modules/data.json"] {
        let allow = format!("--allow-fs-read={place}");
        let (_, out, err) = run(&["--permission", &allow, "-e", load]);
        assert_eq!((out.as_str(), err.as_str()), ("read\n", ""), "{place}");
    }
    let has = "['net', 'child', 'fs.write'].map((name) => process.permission.has(name)).join()";
    let (_, out, _) = run(&[
        "--permission",
        "--allow-net",
        "--allow-child-process",
        "-p",
        has,
    ]);
    assert_eq!(out, "true,true,false\n");
    let (code, _, err) = run(&["--allow-net", "-p", "1"]);
    assert_eq!(code, 2);
    assert!(err.contains("--allow-net needs --permission"), "{err}");
}

/// Being a server, and asking one, are apart.
#[test]
fn options_say_which_ports_a_script_serves_on() {
    let serve = "const net = require('net'); const server = net.createServer(); \
                 server.on('error', (e) => console.log(e.code, e.message)); \
                 server.listen(Number(process.argv[2]), '127.0.0.1', () => { \
                 console.log('serves', process.permission.has('listen')); \
                 net.connect(server.address().port, '127.0.0.1').on('error', (e) => console.log(e.code)); \
                 server.close(); });";
    let printed = |options: &[&str], port: &str| {
        let arguments = [&["--permission"], options, &["-e", serve, "x", port]].concat();
        let (code, out, err) = run(&arguments);
        assert_eq!((code, err.as_str()), (0, ""), "{options:?}");
        out
    };
    let any = printed(&["--allow-listen"], "0");
    assert_eq!(any, "serves true\nERR_ACCESS_DENIED\n");
    let closed = printed(&["--allow-listen=80", "--allow-net"], "8080");
    assert!(
        closed.starts_with("ERR_ACCESS_DENIED Port 8080 may not be served on")
            && closed.ends_with("To open it: --allow-listen=8080\n"),
        "{closed}"
    );
    let any = printed(&["--allow-listen=80"], "0");
    assert!(any.ends_with("To open it: --allow-listen\n"), "{any}");
    let (code, out, err) = run(&["--permission", "--allow-listen=0", "-p", "1"]);
    assert_eq!((code, out.as_str()), (2, ""));
    assert!(err.contains("--allow-listen: 0 is any free port"), "{err}");
}

/// `fs` and the standard streams.
#[test]
fn standard_input_and_output_are_files() {
    let with_input = |arguments: &[&str], input: &str| {
        let mut child = program(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        std::io::Write::write_all(&mut stdin, input.as_bytes()).unwrap();
        drop(stdin);
        let output = child.wait_with_output().unwrap();
        String::from_utf8(output.stdout).unwrap()
    };
    let read = "const fs = require('fs'); console.log('a'); fs.writeSync(1, fs.readFileSync(0, 'utf8')); console.log('b')";
    for options in [&[][..], &["--permission"]] {
        let arguments = [options, &["-e", read]].concat();
        assert_eq!(with_input(&arguments, "input\n"), "a\ninput\nb\n");
    }
    let long = "x".repeat(300_000);
    let copy = "require('fs').writeFileSync(1, require('fs').readFileSync(0))";
    assert_eq!(with_input(&["-e", copy], &long), long);
}

/// Reading what nobody writes ends with the time limit.
#[test]
#[cfg(unix)]
fn waiting_for_input_can_be_ended() {
    let read = "try { require('fs').readFileSync(0) } finally { console.log('not reached') }";
    let mut child = program(&["--time-limit", "0.3", "-e", read])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Keeps it open.
    let _input = child.stdin.take();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(124), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
}

/// The system writes less than it is given when a file may not grow further.
#[test]
#[cfg(unix)]
fn short_writes_are_continued_or_told() {
    let name = format!("bmux-js-short-{}", std::process::id());
    let file = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let code = "const fs = require('fs'), [file] = process.argv.slice(1), big = Buffer.alloc(1e6);
        const fd = fs.openSync(file, 'w'); const first = fs.writeSync(fd, big); fs.closeSync(fd);
        console.log(first > 0 && first < 1e6, fs.statSync(file).size === first);
        try { fs.writeFileSync(file, big) } catch (e) { console.log(e.code, e.syscall, fs.statSync(file).size === first) }";
    let output = Command::new("sh")
        .args([
            "-c",
            "trap '' XFSZ; ulimit -f 8; exec \"$0\" -e \"$1\" \"$2\"",
        ])
        .args([env!("CARGO_BIN_EXE_bmux-js"), code])
        .arg(&file)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&file);
    let out = String::from_utf8_lossy(&output.stdout);
    assert_eq!(out, "true true\nEFBIG write true\n", "{output:?}");
}

/// Work with files does not hold up timers, nor the end of the program.
#[test]
#[cfg(unix)]
fn waiting_for_input_leaves_the_rest_running() {
    let with_open_input = |options: &[&str], code: &str| {
        let mut child = program(&[options, &["-e", code]].concat())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Keeps it open.
        let _input = child.stdin.take();
        let output = child.wait_with_output().unwrap();
        let out = String::from_utf8(output.stdout).unwrap();
        (output.status.code(), out)
    };
    let read = "const fs = require('fs'); fs.read(0, Buffer.alloc(1), () => console.log('read'));";
    let ends = format!("{read} setTimeout(() => {{ console.log('timer'); process.exit(3) }}, 5)");
    for options in [&[][..], &["--permission"]] {
        assert_eq!(
            with_open_input(options, &ends),
            (Some(3), "timer\n".to_string())
        );
    }
    let (code, out) = with_open_input(&["--time-limit", "0.3"], read);
    assert_eq!((code, out.as_str()), (Some(124), ""));
}

/// What was started before `process.exit` is still done, as in Node.
#[test]
fn work_that_was_started_is_done_at_the_end() {
    let name = format!("bmux-js-end-{}", std::process::id());
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::create_dir_all(&directory).unwrap();
    let code = "const fs = require('fs'), [d] = process.argv.slice(1);
        for (let i = 0; i < 50; i++) fs.mkdir(d + '/' + i, () => console.log('not told'));
        process.exit()";
    let output = program(&["-e", code]).arg(&directory).output().unwrap();
    let count = std::fs::read_dir(&directory).unwrap().count();
    std::fs::remove_dir_all(&directory).unwrap();
    assert!(
        output.status.success() && output.stdout.is_empty(),
        "{output:?}"
    );
    assert_eq!(count, 50);
}

/// What `code` prints after it called `ready()`, when `input` is written to it then. Its input ends
/// there if it `reads` to the end; otherwise it stays open, and the program has to end by itself.
fn with_input(code: &str, input: &[u8], reads: bool) -> (String, bool) {
    use std::io::{BufRead as _, Read as _, Write as _};
    let code = format!("const ready = () => console.log('ready'); {code}");
    let mut child = program(&["-e", &code])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut text = String::new();
    stdout.read_line(&mut text).unwrap();
    let is_ready = text == "ready\n";
    text.clear();
    // It may have ended.
    let _ = stdin.write_all(input);
    let held = (!reads).then_some(stdin);
    stdout.read_to_string(&mut text).unwrap();
    let output = child.wait_with_output().unwrap();
    drop(held);
    assert_eq!(String::from_utf8(output.stderr).unwrap(), "");
    (text, is_ready && output.status.success())
}

#[test]
fn standard_input_is_a_stream() {
    for (code, input, expected) in [
        (
            "let all = ''; process.stdin.setEncoding('utf8').on('data', (text) => { all += text; }).on('end', () => console.log(all, process.stdin.isTTY)); ready();",
            "one\ntwo",
            "one\ntwo undefined\n",
        ),
        (
            "ready(); (async () => { let size = 0; for await (const part of process.stdin) size += part.length; console.log(size, process.stdin.destroyed); })()",
            &"x".repeat(1 << 18),
            "262144 true\n",
        ),
        (
            "process.stdin.pause(); ready(); setTimeout(() => process.stdin.resume().on('data', (part) => console.log(String(part))), 100)",
            "late",
            "late\n",
        ),
        (
            "ready(); process.stdin.pipe(process.stdout)",
            "through",
            "through",
        ),
    ] {
        assert_eq!(
            with_input(code, input.as_bytes(), true),
            (expected.to_string(), true),
            "{code}"
        );
    }
}

/// The other end stays open: only what the script does lets the program end.
#[test]
#[cfg(unix)]
fn a_program_ends_when_nobody_listens_to_its_input() {
    for (code, expected) in [
        ("process.stdin; ready(); console.log('there')", "there\n"),
        (
            "process.stdin.on('data', (part) => { console.log(String(part)); process.stdin.unref(); }); ready();",
            "a\n",
        ),
        (
            "process.stdin.on('data', (part) => { console.log(String(part)); process.stdin.destroy(); }); ready();",
            "a\n",
        ),
        (
            "process.stdin.resume(); setTimeout(() => { process.stdin.pause(); ready(); }, 20)",
            "",
        ),
        (
            "process.stdin.resume(); setTimeout(() => { process.stdin.pause(); process.stdin.resume(); \
             process.stdin.on('data', (part) => { console.log(String(part)); process.exit(); }); ready(); }, 10)",
            "a\n",
        ),
        (
            "ready(); (async () => { for await (const part of process.stdin) { console.log(String(part)); break; } })()",
            "a\n",
        ),
    ] {
        assert_eq!(
            with_input(code, b"a", false),
            (expected.to_string(), true),
            "{code}"
        );
    }
}

/// A script whose input and output are a terminal of 80 by 24, in raw mode when it ends.
#[test]
#[cfg(target_os = "linux")]
fn a_terminal_shows_colors_and_is_as_before() {
    use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
    use rustix::termios::{LocalModes, Winsize, tcgetattr, tcsetwinsize};
    let screen = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap();
    grantpt(&screen).unwrap();
    unlockpt(&screen).unwrap();
    let path = ptsname(&screen, Vec::new()).unwrap();
    let size = Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    tcsetwinsize(&screen, size).unwrap();
    let mut other = std::fs::File::options();
    let other = other.read(true).write(true);
    let other = other.open(path.to_str().unwrap()).unwrap();
    let code = "console.log({ a: 1 }, 'b'); console.log('%s', 'plain'); console.error([null]);
        const { stdin, stdout, stderr } = process, tty = require('tty');
        console.log(stdin.isTTY, stdin.setRawMode(true).isRaw, stdout.isTTY, stdout.columns, stdout.rows, stdout instanceof tty.WriteStream, stderr.hasColors());
        stdin.resume(); setTimeout(() => process.exit(), 10);";
    for (term, number, null) in [
        ("xterm", "\x1b[33m1\x1b[39m", "\x1b[1mnull\x1b[22m"),
        ("dumb", "1", "null"),
    ] {
        let mut command = program(&["-e", code]);
        for name in [
            "TMUX",
            "CI",
            "FORCE_COLOR",
            "NO_COLOR",
            "COLORTERM",
            "TERM_PROGRAM",
        ] {
            command.env_remove(name);
        }
        let status = command
            .env("TERM", term)
            .stdin(other.try_clone().unwrap())
            .stdout(other.try_clone().unwrap())
            .stderr(other.try_clone().unwrap())
            .status()
            .unwrap();
        assert!(status.success());
        let yes = |value: bool| {
            if term == "dumb" {
                value.to_string()
            } else {
                format!("\x1b[33m{value}\x1b[39m")
            }
        };
        let of = |value: &str| number.replace('1', value);
        let colored = term != "dumb";
        let expected = format!(
            "{{ a: {number} }} b\r\nplain\r\n[ {null} ]\r\n{on} {on} {on} {} {} {on} {}\r\n",
            of("80"),
            of("24"),
            yes(colored),
            on = yes(true),
        );
        let mut seen = vec![0; 4096];
        let count = rustix::io::read(&screen, &mut seen).unwrap();
        seen.truncate(count);
        assert_eq!(String::from_utf8(seen).unwrap(), expected);
        let modes = tcgetattr(&other).unwrap().local_modes;
        assert!(modes.contains(LocalModes::ICANON | LocalModes::ECHO));
    }
}

/// Scripts see text, but a program they start gets the bytes there were.
#[test]
#[cfg(unix)]
fn programs_get_variables_that_are_no_text() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    let code = "const { env } = process, { execFileSync } = require('child_process'), stdio = 'inherit';
        execFileSync('sh', ['-c', 'echo \"$ODD $OTHER\"'], { stdio });
        env.OTHER += '!';
        execFileSync('sh', ['-c', 'echo \"$ODD $OTHER\"'], { stdio });
        execFileSync('sh', ['-c', 'echo \"$ODD\"'], { stdio, env: { PATH: env.PATH, ODD: env.ODD } });";
    let output = program(&["-e", code])
        .env("ODD", OsStr::from_bytes(b"a\xffb"))
        .env("OTHER", OsStr::from_bytes(b"\xfe"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let expected = b"a\xffb \xfe\na\xffb \xef\xbf\xbd!\na\xffb\n";
    assert_eq!(output.stdout, expected, "{output:?}");
}
