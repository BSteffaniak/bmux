//! The command of a plugin installed from a repository, without a server.
//!
//! `plugins/js-plugin` is packaged, offered by a repository in a folder and
//! installed from there into an empty bmux home. Its command then has to act
//! like a program of its own: on the caller's streams, directory and exit
//! code, with every argument as it was typed, and without a server.
#![cfg(all(unix, feature = "bundled-plugin-marketplace"))]
#[path = "support/packaging.rs"]
mod packaging;
#[allow(dead_code)] // Reuse isolated directories and binary selection only.
mod support;

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

const PLUGIN: &str = "bmux.js";

/// An isolated bmux whose server address answers nobody.
struct Home {
    root: support::TempDirGuard,
}

impl Home {
    fn new() -> Self {
        let root = support::TempDirGuard::new("installed-command");
        for directory in ["config", "data", "state", "logs", "runtime", "work"] {
            let mut builder = std::fs::DirBuilder::new();
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            builder
                .create(root.path().join(directory))
                .expect("create directory");
        }
        Self { root }
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(support::bmux_binary());
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("BMUX_") {
                command.env_remove(key);
            }
        }
        for (key, directory) in [
            ("HOME", ""),
            ("BMUX_CONFIG_DIR", "config"),
            ("BMUX_DATA_DIR", "data"),
            ("BMUX_STATE_DIR", "state"),
            ("BMUX_LOG_DIR", "logs"),
            ("BMUX_RUNTIME_DIR", "runtime"),
        ] {
            command.env(key, self.root.path().join(directory));
        }
        command
            .env("BMUX_NO_BASE_CONFIG", "1")
            .current_dir(self.root.path().join("work"))
            .args(arguments);
        command
    }

    /// Runs with `input` as standard input.
    fn run(&self, arguments: &[&str], input: &str) -> Output {
        let mut child = self
            .command(arguments)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run bmux");
        let mut stdin = child.stdin.take().expect("standard input");
        // A command that does not read its input may be gone already.
        let _ = stdin.write_all(input.as_bytes());
        drop(stdin);
        child.wait_with_output().expect("wait for bmux")
    }

    /// Checks what a run leaves: its output, nothing else on its error output, its exit code.
    fn expect(&self, arguments: &[&str], input: &str, output: &str, code: i32) {
        let result = self.run(arguments, input);
        let text = support::combined_output(&result);
        assert_eq!(
            String::from_utf8_lossy(&result.stdout),
            output,
            "{arguments:?}: {text}"
        );
        assert!(result.stderr.is_empty(), "{arguments:?}: {text}");
        assert_eq!(result.status.code(), Some(code), "{arguments:?}: {text}");
    }

    fn plugin(&self, arguments: &[&str]) -> String {
        let output = self.run(&[&["plugin"], arguments].concat(), "");
        support::assert_success(&output, &format!("{arguments:?}"));
        support::combined_output(&output)
    }
}

/// Offers the plugin packaged in `packaged` in a repository at `folder`; returns the
/// fingerprint of the key that signed it.
async fn publish(packaged: &Path, folder: &Path) -> String {
    let key = bmux_plugin_repository::SecretKey::generate();
    let fingerprint = bmux_plugin_repository::fingerprint(&key.public());
    bmux_plugin_repository::publish(
        bmux_plugin_repository::PublishOptions {
            output: folder.to_owned(),
            sources: vec![bmux_plugin_repository::PublishSource {
                install_root: packaged.to_owned(),
                target: bmux_plugin::HOST_TARGET.to_owned(),
                compatibility: bmux_plugin::HOST_BUILD.to_owned(),
            }],
            name: "Test plugins".to_owned(),
            description: "What this test publishes".to_owned(),
            publisher: "The test".to_owned(),
            resources: Vec::new(),
            check: None,
            revision: None,
            lifetime: Duration::from_hours(1),
            successor: None,
            featured: vec![PLUGIN.to_owned()],
            keep: bmux_plugin_repository::Keep::Nothing,
            clock: bmux_plugin_repository::Clock::default(),
        },
        vec![key],
    )
    .await
    .expect("publish");
    fingerprint
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_installed_command_runs_like_a_program_without_a_server() {
    let home = Home::new();
    let packaged = home.root.path().join("packaged");
    let folder = home.root.path().join("repository");
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .join("plugins/js-plugin/Cargo.toml");
    let part = packaging::package_plugin_component_with(
        &manifest,
        "js-dylib",
        "frontend",
        &[],
        Some(&packaged),
    );
    assert!(part.starts_with(&packaged), "{}", part.display());
    let key = publish(&packaged, &folder).await;

    // Whoever connects to a server would do it here, and is counted.
    let endpoint = bmux_config::ConfigPaths::new(
        home.root.path().join("config"),
        home.root.path().join("runtime"),
        home.root.path().join("data"),
        home.root.path().join("state"),
    )
    .server_socket();
    let folder = folder.display().to_string();
    home.plugin(&["repository", "add", &folder, "--key", &key]);
    let installed = home.plugin(&["install", PLUGIN, "--yes"]);
    assert!(installed.contains("no running server"), "{installed}");
    let listener = UnixListener::bind(&endpoint).expect("take the server's address");
    listener.set_nonblocking(true).expect("nonblocking");

    runs_like_a_program(&home);
    ends_like_a_program(&home);
    keeps_to_the_settings(&home);
    starts_itself(&home);
    is_node_for_scripts_of_a_package(&home);

    let contacted = listener.accept();
    assert!(
        contacted.is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock),
        "the command contacted the server"
    );
    drop(listener);
    std::fs::remove_file(&endpoint).expect("free the server's address");
    assert!(
        !home.root.path().join("runtime/server-meta.json").exists(),
        "a server was started"
    );

    home.plugin(&["remove", PLUGIN, "--yes"]);
    let gone = home.run(&["js", "-p", "1"], "");
    assert!(!gone.status.success(), "{gone:?}");

    // The library alone does as well, named from where the person is.
    let name = format!("js.{}", std::env::consts::DLL_EXTENSION);
    let library = std::fs::read_dir(&part)
        .expect("read the packaged plugin")
        .map(|entry| entry.expect("read entry").path())
        .find(|path| path.extension() == Some(std::env::consts::DLL_EXTENSION.as_ref()))
        .expect("a library");
    std::fs::copy(library, home.root.path().join("work").join(&name)).expect("copy the library");
    let installed = home.plugin(&["install", &name, "--yes"]);
    assert!(installed.contains("not signed"), "{installed}");
    home.expect(&["js", "-p", "1"], "", "1\n", 0);
    // Whoever wants signatures only gets no such plugin.
    std::fs::write(
        home.root.path().join("config/bmux.toml"),
        "[plugins.settings.\"bmux.marketplace\"]\nsigned_only = true\n",
    )
    .expect("write the configuration");
    let refused = home.run(&["plugin", "install", &name, "--yes"], "");
    let text = support::combined_output(&refused);
    assert!(!refused.status.success(), "{text}");
    assert!(text.contains("only signed"), "{text}");
}

/// Streams, directory and arguments.
fn runs_like_a_program(home: &Home) {
    let work = home.root.path().join("work");
    std::fs::write(
        work.join("args.js"),
        "console.log(JSON.stringify(process.argv.slice(2)))",
    )
    .expect("write script");
    home.expect(&["js", "-p", "6 * 7"], "", "42\n", 0);
    home.expect(&["js"], "console.log('from input')", "from input\n", 0);
    home.expect(&["js", "args.js"], "", "[]\n", 0);
    // Also what bmux itself, or the parser before the command, could take for its own.
    home.expect(
        &[
            "js",
            "args.js",
            "--help",
            "-v",
            "--config",
            "none.toml",
            "--runtime=",
            "--",
            "-x",
            "",
        ],
        "",
        "[\"--help\",\"-v\",\"--config\",\"none.toml\",\"--runtime=\",\"--\",\"-x\",\"\"]\n",
        0,
    );
    let help = home.run(&["js", "--help"], "");
    support::assert_success(&help, "help");
    let help = String::from_utf8_lossy(&help.stdout).into_owned();
    assert!(help.contains("--turn-limit"), "{help}");
    let wrong = home.run(&["js", "--nonsense"], "");
    assert_eq!(wrong.status.code(), Some(2), "{wrong:?}");
}

/// Scripts start others with `process.execPath`, which is bmux by another name.
fn starts_itself(home: &Home) {
    let work = home.root.path().join("work");
    std::fs::write(
        work.join("again.js"),
        "const { execFileSync, execSync } = require('child_process'), { execPath } = process;
         console.log(require('path').basename(execPath), execPath === process.argv[0]);
         const start = (...all) => execFileSync(execPath, all, { encoding: 'utf8' }).trim();
         console.log(start('args.js', 'bench', '-v', '--config', 'none.toml'));
         console.log(start('-p', 'process.execPath') === execPath);
         console.log(execSync(`\"${execPath}\" -p 'process.argv.length'`, { encoding: 'utf8' }).trim());",
    )
    .expect("write script");
    // A script with the name of a mode of bmux.
    std::fs::write(work.join("bench"), "console.log('a script')").expect("write script");
    let expected = "bmuxjs true\n[\"bench\",\"-v\",\"--config\",\"none.toml\"]\ntrue\n1\n";
    home.expect(&["js", "again.js"], "", expected, 0);
    home.expect(
        &[
            "js",
            "-p",
            "String(require('child_process').execFileSync(process.execPath, ['bench'])).trim()",
        ],
        "",
        "a script\n",
        0,
    );
}

/// `node` in scripts of a `package.json` is bmux by that name, and so is `npm` without another.
fn is_node_for_scripts_of_a_package(home: &Home) {
    let work = home.root.path().join("work");
    std::fs::write(
        work.join("package.json"),
        r#"{"scripts": {"node": "node who.js", "who": "node args.js bench"}}"#,
    )
    .expect("write package.json");
    std::fs::write(
        work.join("who.js"),
        "const path = require('path'), { execPath, argv, versions } = process;
         console.log(path.basename(execPath), execPath === argv[0], versions.bmux.length > 0);
         const npm = path.join(path.dirname(execPath), '../managers/npm');
         const run = ['run', '--silent', 'who', '--', '--config', 'x'];
         process.stdout.write(require('child_process').execFileSync(npm, run));",
    )
    .expect("write script");
    let expected = "\n> node\n> node who.js\n\nnode true true\n[\"bench\",\"--config\",\"x\"]\n";
    home.expect(&["js", "run", "node"], "", expected, 0);
}

/// The settings of `bmux.toml` hold without a server, and options only add to them.
fn keeps_to_the_settings(home: &Home) {
    let config = home.root.path().join("config/bmux.toml");
    std::fs::create_dir_all(config.parent().expect("directory")).expect("create directory");
    let before = std::fs::read_to_string(&config).unwrap_or_default();
    let set = |settings: &str| {
        let text = format!("{before}\n[plugins.settings.\"bmux.js\"]\n{settings}\n");
        std::fs::write(&config, text).expect("write settings");
    };
    let work = home.root.path().join("work");
    std::fs::write(work.join("some.env"), "A=1").expect("write file");
    let load = "try { process.loadEnvFile('some.env'); console.log('read') } \
                catch (e) { console.log(e.code, e.message.includes('allow_fs_read = [')) }";

    home.expect(&["js", "-e", load], "", "read\n", 0);
    set("access = \"restricted\"");
    home.expect(&["js", "-e", load], "", "ERR_ACCESS_DENIED true\n", 0);
    home.expect(&["js", "--allow-fs-read=.", "-e", load], "", "read\n", 0);
    set("access = \"restricted\"\nallow_fs_read = [\"~/work\"]");
    home.expect(&["js", "-e", load], "", "read\n", 0);
    // Nothing runs when a setting is not understood.
    for wrong in ["acces = \"restricted\"", "access = \"closed\""] {
        set(wrong);
        let refused = home.run(&["js", "-e", "console.log('ran')"], "");
        assert!(!refused.status.success(), "{refused:?}");
        assert!(refused.stdout.is_empty(), "{refused:?}");
        let error = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(error.contains("bmux.toml"), "{error}");
    }
    // Only the person allows install scripts. The setting is wrong, so that it shows who read it.
    let allow = "install_allow_scripts = [\"a\"]";
    let install = |code: i32, why: &str| {
        let refused = home.run(&["js", "install"], "");
        let error = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert_eq!(refused.status.code(), Some(code), "{error}");
        assert!(error.contains(why), "{error}");
    };
    set(allow);
    install(2, "'a' has no version");
    std::fs::write(&config, &before).expect("restore settings");
    let project = work.join("bmux.toml");
    let text = format!("[plugins.settings.\"bmux.js\"]\n{allow}\n");
    std::fs::write(&project, text).expect("write the project's settings");
    install(1, "/work/package.json");
    std::fs::remove_file(&project).expect("remove the project's settings");
    std::fs::write(&config, before).expect("restore settings");
}

/// Exit codes, a closed pipe and Ctrl-C.
fn ends_like_a_program(home: &Home) {
    for code in [0, 1, 127, 255] {
        home.expect(
            &["js", "-e", &format!("process.exit({code})")],
            "",
            "",
            code,
        );
    }
    let failed = home.run(&["js", "-e", "throw new Error('odd')"], "");
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert!(String::from_utf8_lossy(&failed.stderr).contains("odd"));

    let endless = "for (;;) console.log('line')";
    let mut child = home
        .command(&["js", "-e", endless])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run bmux");
    let mut line = [0; 5];
    let mut output = child.stdout.take().expect("output");
    output.read_exact(&mut line).expect("a line");
    drop(output);
    let closed = child.wait_with_output().expect("wait for bmux");
    assert!(closed.stderr.is_empty(), "{closed:?}");

    let mut command = home.command(&["js", "-e", "console.log('ready'); for (;;);"]);
    // SAFETY: only makes a system call. A shell that runs the tests in the background has them
    // ignore Ctrl-C, which every child inherits.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            Ok(())
        });
    }
    let mut child = command.stdout(Stdio::piped()).spawn().expect("run bmux");
    let mut output = child.stdout.take().expect("output");
    output.read_exact(&mut [0; 6]).expect("ready");
    let id = i32::try_from(child.id()).expect("process id");
    // SAFETY: signals the child this test started and has not waited for.
    assert_eq!(unsafe { libc::kill(id, libc::SIGINT) }, 0);
    let status = child.wait().expect("wait for bmux");
    assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
}
