//! The generated author API across the dylib boundary, in a real server.
//!
//! Packages `examples/counter-plugin` (a provider written against the
//! BPDL-generated traits) and `examples/watcher-plugin` (a consumer using the
//! generated clients) as dynamic libraries straight from their own crates (no
//! wrapper), loads both into one isolated
//! server, and checks that the watcher's typed calls reach the counter through
//! the host's checked codec, and that the watcher's event subscription sees
//! the counter's changes. The same contract runs bundled and as dylibs under
//! `TestHost` in `examples/watcher-plugin/tests/both_modes.rs`.
#![cfg(unix)]
#[path = "support/packaging.rs"]
mod packaging;
#[allow(dead_code)] // Reuse isolated paths and binary selection only.
mod support;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const READY_TIMEOUT: Duration = support::HANG_GUARD;
const STOP_TIMEOUT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(100);

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

/// Package one example crate as a dylib: the crate exports its own entry
/// (`plugin!` + `dynamic-backend`); no wrapper crate is generated.
fn build_cdylib(example: &str) -> PathBuf {
    packaging::package_plugin_dylib(
        &workspace_root().join(format!("examples/{example}/Cargo.toml")),
        &format!("author-api-{example}"),
    )
}

struct Sandbox {
    env: support::ServerEnv,
    server: Option<Child>,
    /// What the server's environment has besides.
    server_env: Vec<(&'static str, &'static str)>,
}

impl Sandbox {
    fn new(plugins: &[(&str, &Path)]) -> Self {
        let env = support::ServerEnv::new("author-api-dylib");
        std::fs::set_permissions(env.root(), std::fs::Permissions::from_mode(0o700))
            .expect("make sandbox root private");
        for dir in ["home", "tmp", "cache"] {
            std::fs::create_dir_all(env.root().join(dir)).expect("create sandbox dir");
        }
        for (id, library) in plugins {
            let dir = env.root().join("plugins").join(id);
            std::fs::create_dir_all(&dir).expect("create plugin dir");
            std::fs::write(dir.join("plugin.toml"), packaging::sidecar(library))
                .expect("write sidecar");
        }
        let enabled = plugins
            .iter()
            .map(|(id, _)| format!("{id:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        env.write_config(&format!(
            "[plugins]\nenabled = [{enabled}]\nsearch_paths = [{:?}]\n",
            env.root().join("plugins").display().to_string()
        ));
        Self {
            env,
            server: None,
            server_env: Vec::new(),
        }
    }

    /// A sandbox whose plugins are copied directories (a process plugin's
    /// manifest and entry script) rather than packaged libraries.
    fn with_plugin_dirs(plugins: &[(&str, &Path)]) -> Self {
        let sandbox = Self::new(&[]);
        for (id, source) in plugins {
            sandbox.add_plugin_dir(id, source);
        }
        sandbox.enable(&plugins.iter().map(|(id, _)| *id).collect::<Vec<_>>());
        sandbox
    }

    /// Install a copy of the files in `source` as the plugin `id`.
    fn add_plugin_dir(&self, id: &str, source: &Path) {
        let dir = self.env.root().join("plugins").join(id);
        std::fs::create_dir_all(&dir).expect("create plugin dir");
        for entry in std::fs::read_dir(source).expect("read plugin source") {
            let entry = entry.expect("plugin source entry");
            if entry.file_type().expect("entry type").is_file() {
                std::fs::copy(entry.path(), dir.join(entry.file_name())).expect("copy plugin file");
            }
        }
    }

    /// Enable just these of the installed plugins.
    fn enable(&self, plugins: &[&str]) {
        self.env.write_config(&format!(
            "[plugins]\nenabled = {plugins:?}\nsearch_paths = [{:?}]\n",
            self.env.root().join("plugins").display().to_string()
        ));
    }

    /// The first presentation `plugin_id` publishes, as a streaming client
    /// receives it (replayed when it was published before the client connected).
    fn published_presentation(
        &self,
        plugin_id: &str,
    ) -> bmux_plugin::surface::PublishedPresentation {
        let paths = bmux_config::ConfigPaths::new(
            self.env.config_dir.clone(),
            self.env.runtime_dir.clone(),
            self.env.data_dir.clone(),
            self.env.state_dir.clone(),
        );
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let kind = bmux_plugin::surface::presentation_event_kind(plugin_id);
        runtime.block_on(async {
            let client = bmux_client::BmuxClient::connect_with_paths_and_timeout(
                &paths,
                "presentation-test",
                support::HANG_GUARD,
            )
            .await
            .expect("connect");
            let mut client =
                bmux_client::StreamingBmuxClient::from_client(client).expect("streaming client");
            client.enable_event_push().await.expect("enable event push");
            loop {
                let event = switchy_async::time::timeout(
                    support::HANG_GUARD,
                    client.event_receiver().recv(),
                )
                .await
                .expect("the retained presentation is replayed")
                .expect("event stream open");
                if let bmux_client::ServerEvent::PluginBusEvent {
                    kind: event_kind,
                    payload,
                } = event
                    && event_kind == kind
                {
                    break serde_json::from_slice(&payload).expect("a published presentation");
                }
            }
        })
    }

    fn command(&self, args: &[&str]) -> Command {
        let env = &self.env;
        let mut command = env.command(args);
        command
            .env_clear()
            // Executable digests are proofs shared by the run, not configuration.
            .envs(
                std::env::var_os("BMUX_EXECUTABLE_DIGEST_CACHE")
                    .map(|cache| ("BMUX_EXECUTABLE_DIGEST_CACHE", cache)),
            )
            .current_dir(env.root())
            .env("PATH", callers_path_first())
            .env("HOME", env.root().join("home"))
            .env("TMPDIR", env.root().join("tmp"))
            .env("XDG_CONFIG_HOME", &env.config_dir)
            .env("XDG_RUNTIME_DIR", &env.runtime_dir)
            .env("XDG_DATA_HOME", &env.data_dir)
            .env("XDG_STATE_HOME", &env.state_dir)
            .env("XDG_CACHE_HOME", env.root().join("cache"))
            .env("BMUX_CONFIG_DIR", &env.config_dir)
            .env("BMUX_RUNTIME_DIR", &env.runtime_dir)
            .env("BMUX_DATA_DIR", &env.data_dir)
            .env("BMUX_STATE_DIR", &env.state_dir)
            .env("BMUX_LOG_DIR", &env.log_dir)
            .env("BMUX_CONFIG", env.config_dir.join("bmux.toml"))
            .env("BMUX_NO_BASE_CONFIG", "1")
            .env("BMUX_RUNTIME_NAME", "default")
            .env("BMUX_TARGET", "local")
            .env("TERM", "xterm-256color")
            .env("LC_ALL", "C")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("run sandboxed bmux")
    }

    fn server_log(&self, name: &str) -> String {
        std::fs::read_to_string(self.env.root().join(name)).unwrap_or_default()
    }

    fn evidence(&self) -> String {
        let stderr = self.server_log("server.stderr");
        let tail = stderr.lines().rev().take(40).collect::<Vec<_>>();
        format!(
            "root={}\nserver stderr (tail):\n{}",
            self.env.root().display(),
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        )
    }

    fn start(&mut self) {
        let stdout = std::fs::File::create(self.env.root().join("server.stdout")).unwrap();
        let stderr = std::fs::File::create(self.env.root().join("server.stderr")).unwrap();
        let child = self
            .command(&["server", "start", "--foreground-internal"])
            // Plugins' `info` records reach the server's logger.
            .env("BMUX_LOG_LEVEL", "info")
            .envs(self.server_env.iter().copied())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .expect("spawn sandboxed server");
        self.server = Some(child);
        let deadline = Instant::now() + READY_TIMEOUT;
        while Instant::now() < deadline {
            if self.run(&["server", "status"]).status.success() {
                return;
            }
            let exited = self
                .server
                .as_mut()
                .and_then(|child| child.try_wait().expect("inspect server"));
            assert!(exited.is_none(), "server exited early: {}", self.evidence());
            std::thread::sleep(POLL);
        }
        panic!("server not ready: {}", self.evidence());
    }

    /// Stop the server as a user does, and start another one.
    fn restart(&mut self) {
        support::assert_success(&self.run(&["server", "stop"]), "stop the server");
        let mut server = self.server.take().expect("a started server");
        let deadline = Instant::now() + READY_TIMEOUT;
        while server.try_wait().expect("inspect server").is_none() {
            assert!(Instant::now() < deadline, "{}", self.evidence());
            std::thread::sleep(POLL);
        }
        self.start();
    }

    /// Everything the server logged: its stderr and its log files.
    fn server_logs(&self) -> String {
        let mut logs = self.server_log("server.stderr");
        let mut pending = vec![self.env.log_dir.clone()];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if let Ok(text) = std::fs::read_to_string(&path) {
                    logs.push_str(&text);
                }
            }
        }
        logs
    }

    /// Poll the server's logs until one line holds every expected part.
    fn wait_for_log_line(&self, parts: &[&str]) {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            if self
                .server_logs()
                .lines()
                .any(|line| parts.iter().all(|part| line.contains(part)))
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "server never logged a line with {parts:?}: {}",
                self.evidence()
            );
            std::thread::sleep(POLL);
        }
    }

    /// Poll the server's stderr until every expected line appears.
    fn wait_for_log(&self, expected: &[&str]) {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            let stderr = self.server_log("server.stderr");
            if expected.iter().all(|line| stderr.contains(line)) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "server never logged {expected:?}: {}",
                self.evidence()
            );
            std::thread::sleep(POLL);
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        if let Some(mut child) = self.server.take() {
            // A passing test retires the server, releasing the fixture root; a
            // failing one only stops it, keeping the root for diagnosis.
            if !std::thread::panicking() {
                match self.env.retire_spawned(&mut child) {
                    Ok(()) => return,
                    Err(error) => eprintln!(
                        "sandbox retirement unconfirmed at {}: {error}",
                        self.env.root().display()
                    ),
                }
            }
            let _ = self.run(&["server", "stop"]);
            let deadline = Instant::now() + STOP_TIMEOUT;
            while child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                std::thread::sleep(POLL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn generated_clients_reach_a_generated_provider_across_dylibs() {
    let counter = build_cdylib("counter-plugin");
    let watcher = build_cdylib("watcher-plugin");
    let mut sandbox = Sandbox::new(&[("example.counter", &counter), ("example.watcher", &watcher)]);
    sandbox.start();

    // The watcher's server-side activation calls the counter through the
    // host's checked codec, dylib to dylib, then streams from it: the
    // counter's streaming `count` frames cross the server's streaming route
    // and the plug-rt stream table into the watcher, in order, before the
    // final value.
    sandbox.wait_for_log(&[
        "watcher: activation bumped to 2, read back 2",
        "watcher: activation bumped to 5, read back 5",
        "watcher: activation followed 2 streamed values to 7",
    ]);

    // The watcher's log records, made inside its dynamic library, reach the
    // server's logger with their level, target and fields, attributed to the
    // plugin; its `trace` record is filtered out as a bundled one would be.
    sandbox.wait_for_log_line(&[
        "INFO",
        "bmux_example_watcher_plugin",
        "watcher.activation.bumped",
        "bumped=5",
        "example.watcher",
    ]);
    assert!(
        !sandbox.server_logs().contains("watcher.activation.traced"),
        "{}",
        sandbox.evidence()
    );

    // A fresh CLI invocation runs the command, not the watcher's service lifecycle.
    let watch = sandbox.run(&["plugin", "run", "example.watcher", "watch", "--by", "4"]);
    let stderr = String::from_utf8_lossy(&watch.stderr);
    assert!(!stderr.contains("watcher: activation"), "{stderr}");
    // Server activation 2 + 3 and a stream to 7, then the command's 4.
    support::assert_success(&watch, "watch command body");
    let stdout = String::from_utf8_lossy(&watch.stdout);
    assert!(
        stdout.contains("watcher: bumped to 11, read back 11"),
        "{}\n{}",
        support::combined_output(&watch),
        sandbox.evidence()
    );

    // The server-side watcher follows the counter's retained change channel
    // through its generated `subscribe_changed()`: the counter (a dylib)
    // publishes on the host bus and the watcher's activation-owned task (a
    // dylib) receives it, including the change the CLI caused.
    sandbox.wait_for_log(&["watcher: observed 11"]);

    // The separate CLI bumps the same server-owned counter.
    let bump = sandbox.run(&["plugin", "run", "example.counter", "bump", "--by", "1"]);
    support::assert_success(&bump, "counter bump");
    assert!(
        String::from_utf8_lossy(&bump.stdout).contains("counter: 12"),
        "{}\n{}",
        support::combined_output(&bump),
        sandbox.evidence()
    );
    sandbox.wait_for_log(&["watcher: observed 12"]);
}

/// `bmux plugin invoke` reaches a generated provider with JSON: the CLI reads
/// the contract from the dylib's own manifest, converts the request to the
/// checked frame the operation expects (defaults, tags and strictness
/// included) and prints the answer as JSON; what the contract refuses never
/// reaches the server.
#[test]
fn plugin_invoke_converts_json_through_the_dylib_contract() {
    let counter = build_cdylib("counter-plugin");
    let mut sandbox = Sandbox::new(&[("example.counter", &counter)]);
    sandbox.start();
    let invoke = |args: &[&str]| {
        let mut argv = vec!["plugin", "invoke", "example.counter"];
        argv.extend_from_slice(args);
        sandbox.run(&argv)
    };
    let json = |output: &Output| -> serde_json::Value {
        support::assert_success(output, "plugin invoke");
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{error}: {}", support::combined_output(output)))
    };

    let incr = invoke(&["counter-commands/v1", "incr", r#"{"by": 3}"#]);
    assert_eq!(json(&incr), serde_json::json!(3), "{}", sandbox.evidence());
    let get = invoke(&["counter-state/v1", "get"]);
    assert_eq!(json(&get), serde_json::json!(3));

    let filed = invoke(&[
        "counter-notes/v1",
        "annotate",
        r#"{"note": {"text": "peak", "anchor": {"kind": "span", "from": 2, "to": 8}, "meta": {"k": [1, null]}}}"#,
    ]);
    assert_eq!(
        json(&filed),
        serde_json::json!({"status": "stored", "detail": {"id": 1, "value": 2, "note": {
            "text": "peak",
            "anchor": {"kind": "span", "from": 2, "to": 8, "step": 1},
            "meta": {"k": [1, null]},
            "labels": ["counter"],
            "priority": 0,
        }}})
    );

    let payload = sandbox.env.root().join("note.json");
    std::fs::write(&payload, r#"{"note": {"text": "from a file"}}"#).expect("write payload");
    let from_file = invoke(&[
        "counter-notes/v1",
        "annotate",
        "--payload-file",
        payload.to_str().expect("UTF-8 path"),
    ]);
    assert_eq!(json(&from_file)["detail"]["value"], serde_json::json!(3));

    let refused = invoke(&[
        "counter-notes/v1",
        "annotate",
        r#"{"note": {"text": "x", "smuggled": true}}"#,
    ]);
    assert!(
        !refused.status.success(),
        "{}",
        support::combined_output(&refused)
    );
    assert!(
        support::combined_output(&refused).contains("unknown field `smuggled`"),
        "{}",
        support::combined_output(&refused)
    );
    let unknown = invoke(&["counter-notes/v1", "forget", "null"]);
    assert!(!unknown.status.success());
    assert!(
        support::combined_output(&unknown).contains("no operation `forget`"),
        "{}",
        support::combined_output(&unknown)
    );

    // Refused requests were never filed: ids continue from the accepted ones.
    let last = invoke(&[
        "counter-notes/v1",
        "annotate",
        r#"{"note": {"text": "last"}}"#,
    ]);
    assert_eq!(json(&last)["detail"]["id"], serde_json::json!(3));
}

/// A process plugin (a Python script speaking the stdio protocol) publishes its
/// presentation while answering activation; the server forwards it to
/// streaming clients like any plugin's.
#[test]
fn a_process_plugin_presentation_reaches_streaming_clients() {
    let source = workspace_root().join("examples/process-plugin-python");
    let mut sandbox = Sandbox::with_plugin_dirs(&[("example.process.python", &source)]);
    sandbox.start();
    let published = sandbox.published_presentation("example.process.python");
    assert_eq!(published.layouts.len(), 1);
    assert_eq!(published.surfaces.len(), 1);
    let surfaces = bmux_plugin::surface::PluginSurfaceRegistry::new(8);
    surfaces
        .publish(
            "example.process.python",
            bmux_plugin::surface::PluginSurfaceSnapshot {
                revision: published.revision,
                surfaces: published.surfaces,
            },
        )
        .expect("the plugin's own surfaces");
}

/// A process plugin written with the Python plugin UI SDK runs long and
/// describes its UI: a client that asks for it gets the description (which
/// attach clients run with the Rust UI runtime), and a handler firing it sends
/// back on `<stream>/input` reaches the app, whose new description follows.
#[test]
fn a_python_ui_describes_itself_and_takes_its_handlers_back() {
    let source = workspace_root().join("examples/process-plugin-python-ui");
    let mut sandbox = Sandbox::with_plugin_dirs(&[("example.python-ui", &source)]);
    // The plugin ships the SDK next to itself.
    let sdk = workspace_root().join("packages/plugin-ui-python/bmux_ui");
    let shipped = sandbox.env.root().join("plugins/example.python-ui/bmux_ui");
    std::fs::create_dir_all(&shipped).expect("create sdk dir");
    for entry in std::fs::read_dir(&sdk).expect("read sdk") {
        let entry = entry.expect("sdk entry");
        if entry
            .path()
            .extension()
            .is_some_and(|extension| extension == "py")
        {
            std::fs::copy(entry.path(), shipped.join(entry.file_name())).expect("copy sdk");
        }
    }
    sandbox.start();
    let paths = bmux_config::ConfigPaths::new(
        sandbox.env.config_dir.clone(),
        sandbox.env.runtime_dir.clone(),
        sandbox.env.data_dir.clone(),
        sandbox.env.state_dir.clone(),
    );
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let stream = bmux_plugin_ui::described::ui_description_kind("example.python-ui");
    runtime.block_on(async {
        let client = bmux_client::BmuxClient::connect_with_paths_and_timeout(
            &paths,
            "stream-test",
            support::HANG_GUARD,
        )
        .await
        .expect("connect");
        let mut client =
            bmux_client::StreamingBmuxClient::from_client(client).expect("streaming client");
        client.enable_event_push().await.expect("enable event push");
        let next_description = async |client: &mut bmux_client::StreamingBmuxClient| loop {
            let event =
                switchy_async::time::timeout(support::HANG_GUARD, client.event_receiver().recv())
                    .await
                    .expect("a description arrives")
                    .expect("event stream open");
            if let bmux_client::ServerEvent::PluginBusEvent { kind, payload } = event
                && kind == stream
            {
                break bmux_plugin_sdk::decode_service_message::<
                    bmux_plugin_ui::described::Description,
                >(&payload)
                .expect("a description");
            }
        };
        let texts = |description: &bmux_plugin_ui::described::Description| -> Vec<String> {
            let [surface] = &description.surfaces[..] else {
                panic!("one surface");
            };
            let bmux_plugin_ui::described::NodeKind::Column(children) = &surface.root.kind else {
                panic!("a column");
            };
            children
                .iter()
                .filter_map(|child| match &child.kind {
                    bmux_plugin_ui::described::NodeKind::Text { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        // Joining, a client asks for the UI.
        client
            .emit_on_plugin_bus(format!("{stream}/resync"), Vec::new())
            .await
            .expect("resync request");
        let description = next_description(&mut client).await;
        assert!(texts(&description).contains(&" clicked 0 times ".to_owned()));
        // " [ + ] " (the third element) fires its click, as a client does.
        let fired = bmux_plugin_ui::described::Fired {
            surface: "main".into(),
            input: bmux_plugin_ui::described::DescribedInput::Click { id: "/2".into() },
        };
        client
            .emit_on_plugin_bus(
                bmux_plugin::surface::stream_input_kind(&stream),
                bmux_plugin_sdk::encode_service_message(&fired).expect("encode input"),
            )
            .await
            .expect("send input");
        let description = next_description(&mut client).await;
        assert!(texts(&description).contains(&" clicked 1 times ".to_owned()));
    });
}

/// A process plugin written for a test: its id, its script and the manifest
/// lines of its own.
fn write_process_plugin(root: &Path, id: &str, script: &str, manifest: &str) {
    let dir = root.join(id);
    std::fs::create_dir_all(&dir).expect("create plugin dir");
    std::fs::write(dir.join("plugin.py"), script).expect("write plugin script");
    std::fs::write(
        dir.join("plugin.toml"),
        format!(
            r#"
id = "{id}"
name = "{id}"
version = "0.1.0"
runtime = "process"
entry = "python3"
entry_args = ["plugin.py"]
process_persistent_worker = true

[plugin_api]
minimum = "1.0"

[native_abi]
minimum = "1.0"

{manifest}
"#
        ),
    )
    .expect("write plugin manifest");
}

/// A plugin that hangs in its first event does not keep the server from
/// starting, nor other plugins from their events. One that crashes comes back
/// by itself: it is activated again, and so shows its UI again, before any
/// client asks.
#[test]
fn a_hanging_and_a_crashing_plugin_concern_only_themselves() {
    let sources = support::TempDirGuard::new("process-plugins");
    let sdk = workspace_root().join("packages/plugin-ui-python");
    let import = format!("import sys\nsys.path.insert(0, {:?})\n", sdk.display());
    write_process_plugin(
        sources.path(),
        "example.hangs",
        &format!(
            "{import}{}",
            r#"
import time
from bmux_ui import protocol

while (payload := protocol.read_frame(sys.stdin.buffer)) is not None:
    request = protocol.decode_request(payload)
    if request.name == "Event":
        protocol.log("hangs in " + request.fields["event"]["kind"])
        time.sleep(600)
    protocol.write_frame(
        sys.stdout.buffer, protocol.lifecycle_response(request.fields["invocation_id"])
    )
"#
        ),
        "",
    );
    write_process_plugin(
        sources.path(),
        "example.crashes",
        &format!(
            "{import}{}",
            r#"
import os
from bmux_ui import run, split, text

class App:
    def view(self):
        return text(str(os.getpid()), key="crash", on_click="crash")

    def update(self, msg):
        os._exit(1)

run(App(), layout=split("right", 22))
"#
        ),
        r#"
[[event_publications]]
delivery = "stream"
forward_to_streaming_clients = true
kind = "example.crashes/ui"
"#,
    );
    let dirs = ["example.hangs", "example.crashes"].map(|id| (id, sources.path().join(id)));
    let plugins = dirs.each_ref().map(|(id, dir)| (*id, dir.as_path()));
    let mut sandbox = Sandbox::with_plugin_dirs(&plugins);
    sandbox.start();
    sandbox.wait_for_log_line(&["example.hangs", "hangs in bmux.core/server_starting"]);
    sandbox.wait_for_log_line(&["did not handle an event", "example.hangs"]);

    let paths = bmux_config::ConfigPaths::new(
        sandbox.env.config_dir.clone(),
        sandbox.env.runtime_dir.clone(),
        sandbox.env.data_dir.clone(),
        sandbox.env.state_dir.clone(),
    );
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let stream = bmux_plugin_ui::described::ui_description_kind("example.crashes");
    runtime.block_on(async {
        let client = bmux_client::BmuxClient::connect_with_paths_and_timeout(
            &paths,
            "crash-test",
            support::HANG_GUARD,
        )
        .await
        .expect("connect");
        let mut client =
            bmux_client::StreamingBmuxClient::from_client(client).expect("streaming client");
        client.enable_event_push().await.expect("enable event push");
        // The process id the plugin shows.
        let shown = async |client: &mut bmux_client::StreamingBmuxClient| loop {
            let event =
                switchy_async::time::timeout(support::HANG_GUARD, client.event_receiver().recv())
                    .await
                    .expect("a description arrives")
                    .expect("event stream open");
            if let bmux_client::ServerEvent::PluginBusEvent { kind, payload } = event
                && kind == stream
            {
                let description: bmux_plugin_ui::described::Description =
                    bmux_plugin_sdk::decode_service_message(&payload).expect("a description");
                let bmux_plugin_ui::described::NodeKind::Text { text, .. } =
                    &description.surfaces[0].root.kind
                else {
                    panic!("a text");
                };
                break text.clone();
            }
        };
        client
            .emit_on_plugin_bus(format!("{stream}/resync"), Vec::new())
            .await
            .expect("resync request");
        let first = shown(&mut client).await;
        let fired = bmux_plugin_ui::described::Fired {
            surface: "main".into(),
            input: bmux_plugin_ui::described::DescribedInput::Click { id: "crash".into() },
        };
        client
            .emit_on_plugin_bus(
                bmux_plugin::surface::stream_input_kind(&stream),
                bmux_plugin_sdk::encode_service_message(&fired).expect("encode input"),
            )
            .await
            .expect("send input");
        let second = shown(&mut client).await;
        assert_ne!(first, second, "another process shows the UI");
    });
}

/// The start of a test plugin's script, which can import `bmux_ui`.
fn sdk_import() -> String {
    let sdk = workspace_root().join("packages/plugin-ui-python");
    format!("import sys\nsys.path.insert(0, {:?})\n", sdk.display())
}

/// A sandbox with process plugins given as id, script and manifest lines.
fn process_plugins(plugins: &[(&str, &str, &str)]) -> Sandbox {
    let sources = support::TempDirGuard::new("process-plugins");
    let dirs: Vec<(&str, PathBuf)> = plugins
        .iter()
        .map(|(id, script, manifest)| {
            let script = format!("{}{script}", sdk_import());
            write_process_plugin(sources.path(), id, &script, manifest);
            (*id, sources.path().join(id))
        })
        .collect();
    let dirs: Vec<(&str, &Path)> = dirs.iter().map(|(id, dir)| (*id, dir.as_path())).collect();
    Sandbox::with_plugin_dirs(&dirs)
}

async fn connect(sandbox: &Sandbox, name: &str) -> bmux_client::BmuxClient {
    let env = &sandbox.env;
    let paths = bmux_config::ConfigPaths::new(
        env.config_dir.clone(),
        env.runtime_dir.clone(),
        env.data_dir.clone(),
        env.state_dir.clone(),
    );
    bmux_client::BmuxClient::connect_with_paths_and_timeout(&paths, name, support::HANG_GUARD)
        .await
        .expect("connect")
}

/// The plugins the server runs, of those written for a test.
async fn running(client: &mut bmux_client::BmuxClient) -> Vec<String> {
    use bmux_plugin_sdk::host_points::{host_plugins_state, host_plugins_types::RunningPlugin};
    let answer = client
        .invoke_service_raw(
            "bmux.plugins.read",
            bmux_ipc::InvokeServiceKind::Query,
            host_plugins_state::INTERFACE_ID_STR,
            host_plugins_state::OP_RUNNING.as_str(),
            bmux_plugin_sdk::encode_service_message(&()).unwrap(),
        )
        .await
        .expect("running plugins");
    let plugins: Vec<RunningPlugin> =
        bmux_plugin_sdk::decode_service_message(&answer).expect("running plugins");
    let ids = plugins.into_iter().map(|plugin| plugin.id);
    ids.filter(|id| id.starts_with("example.")).collect()
}

/// What the server says is wrong with its plugins.
async fn problems(
    client: &mut bmux_client::BmuxClient,
) -> Vec<bmux_plugin_sdk::host_points::host_plugin_problems::PluginProblem> {
    use bmux_plugin_sdk::host_points::host_plugin_problems;
    let answer = client
        .invoke_service_raw(
            "bmux.plugins.read",
            bmux_ipc::InvokeServiceKind::Query,
            host_plugin_problems::INTERFACE_ID_STR,
            host_plugin_problems::OP_PROBLEMS.as_str(),
            bmux_plugin_sdk::encode_service_message(&()).unwrap(),
        )
        .await
        .expect("plugin problems");
    bmux_plugin_sdk::decode_service_message(&answer).expect("plugin problems")
}

/// Answers every request, except as `on_activate` and `on_event` say.
fn answering(on_activate: &str, on_event: &str) -> String {
    format!(
        r#"
import os, time
from bmux_ui import protocol

while (payload := protocol.read_frame(sys.stdin.buffer)) is not None:
    request = protocol.decode_request(payload)
    id = request.fields["invocation_id"]
    if request.name == "Event":
        {on_event}
        answer = protocol.event_response(id)
    else:
        if "deactivate" not in request.fields["symbol"]:
            {on_activate}
        answer = protocol.lifecycle_response(id)
    protocol.write_frame(sys.stdout.buffer, answer)
"#
    )
}

/// The server starts without a process plugin that crashes, hangs or fails in
/// its activation, and without those that need it, and says why.
#[test]
fn a_process_plugin_that_does_not_activate_is_left_out() {
    let needs = |id: &str| {
        format!("[[dependencies]]\nplugin_id = {id:?}\nversion_req = \"^0.1\"\nrequired = true\n")
    };
    let mut sandbox = process_plugins(&[
        ("example.crashes", &answering("os._exit(3)", "pass"), ""),
        ("example.hangs", &answering("time.sleep(600)", "pass"), ""),
        (
            "example.refuses",
            r#"
from bmux_ui import run, split

class App:
    def view(self):
        raise ValueError("nothing to show")

run(App(), layout=split("right", 22))
"#,
            "",
        ),
        (
            "example.needs-one",
            &answering("pass", "pass"),
            &needs("example.crashes"),
        ),
        (
            "example.needs-another",
            &answering("pass", "pass"),
            &needs("example.needs-one"),
        ),
        ("example.works", &answering("pass", "pass"), ""),
    ]);
    // Enough for a plugin that answers on a busy machine.
    sandbox.server_env = vec![("BMUX_PROCESS_PLUGIN_TIMEOUT_MS", "10000")];
    sandbox.start();
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        let mut client = connect(&sandbox, "left-out-test").await;
        assert_eq!(running(&mut client).await, ["example.works"]);
        let problems = problems(&mut client).await;
        for (id, reason) in [
            ("example.crashes", "ended without answering"),
            ("example.hangs", "timed out"),
            ("example.refuses", "nothing to show"),
            ("example.needs-one", "it needs 'example.crashes'"),
            ("example.needs-another", "it needs 'example.needs-one'"),
        ] {
            assert!(
                problems
                    .iter()
                    .any(|problem| problem.id == id && problem.reason.contains(reason)),
                "{id}: {problems:#?}"
            );
        }
    });
}

/// A plugin that hangs in an event, with a deadline far beyond the test's, can
/// be replaced while the server goes on serving, and does not keep it from
/// stopping. That its new instance does not handle being started is one of the
/// problems the server tells of.
#[test]
fn a_hung_process_plugin_delays_neither_the_server_nor_its_stop() {
    use bmux_plugin_sdk::host_points::{host_plugins_commands, host_plugins_types::Change};
    /// The waits for events (three times 5 s) and for calls (5 s and
    /// 1 s), and as much again for a busy machine.
    const BOUND: Duration = Duration::from_secs(60);
    /// Much less than any of these waits, were one to hold the server up.
    const RESPONSIVE: Duration = Duration::from_secs(4);

    let mut sandbox = process_plugins(&[(
        "example.hangs",
        &answering("pass", "protocol.log('hangs'); time.sleep(3600)"),
        "",
    )]);
    let manifest = sandbox.env.root().join("plugins/example.hangs/plugin.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, format!("live_reload = true\n{text}")).unwrap();
    sandbox.server_env = vec![("BMUX_PROCESS_PLUGIN_TIMEOUT_MS", "3600000")];
    sandbox.start();
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    runtime.block_on(async {
        let mut changing = connect(&sandbox, "changing").await;
        let mut watching = connect(&sandbox, "watching").await;
        let started = Instant::now();
        let request = host_plugins_commands::client::SyncRequest {
            plugin_id: "example.hangs".to_string(),
            reload: true,
        };
        let sync = host_plugins_commands::OP_SYNC;
        let change = switchy_async::time::timeout(
            BOUND,
            changing.invoke_service_raw(
                "bmux.plugins.manage",
                bmux_ipc::InvokeServiceKind::Command,
                host_plugins_commands::INTERFACE_ID_STR,
                sync.as_str(),
                bmux_plugin_sdk::encode_service_message(&request).unwrap(),
            ),
        );
        switchy_async::pin!(change);
        let mut slowest = Duration::ZERO;
        let change = loop {
            switchy_async::select! {
                change = &mut change => break change,
                () = switchy_async::time::sleep(POLL) => {
                    let asked = Instant::now();
                    running(&mut watching).await;
                    slowest = slowest.max(asked.elapsed());
                }
            }
        };
        let change: Change = bmux_plugin_sdk::decode_service_message(
            &change
                .unwrap_or_else(|_| panic!("still changing after {:?}", started.elapsed()))
                .expect("sync"),
        )
        .expect("a change");
        assert!(slowest < RESPONSIVE, "an answer took {slowest:?}");
        assert_eq!(change, Change::Replaced);
        let problems = problems(&mut watching).await;
        assert!(
            matches!(&problems[..], [problem] if problem.id == "example.hangs"
                && problem.reason.contains("server_starting")
                && problem.reason.contains("server_started")),
            "{problems:?}"
        );
        assert_eq!(running(&mut watching).await, ["example.hangs"]);
    });
    drop(runtime);

    let stopping = Instant::now();
    let _ = sandbox.run(&["server", "stop"]);
    let mut server = sandbox.server.take().expect("the server");
    while server.try_wait().expect("inspect server").is_none() {
        if stopping.elapsed() > BOUND {
            let _ = server.kill();
            let _ = server.wait();
            panic!("the server did not stop: {}", sandbox.evidence());
        }
        std::thread::sleep(POLL);
    }
}

/// A dylib plugin draws attach UI by publishing its presentation as retained
/// state: the server forwards it to streaming clients (replayed to a client
/// that connects after it was published), and the snapshot it sends lowers
/// into the same layout and surface registries attach clients draw from.
#[test]
fn a_dylib_plugin_presentation_reaches_streaming_clients() {
    let presentation = build_cdylib("presentation-plugin");
    let mut sandbox = Sandbox::new(&[("example.presentation", &presentation)]);
    sandbox.start();
    sandbox.wait_for_log(&["presentation: published"]);

    let paths = bmux_config::ConfigPaths::new(
        sandbox.env.config_dir.clone(),
        sandbox.env.runtime_dir.clone(),
        sandbox.env.data_dir.clone(),
        sandbox.env.state_dir.clone(),
    );
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let (published, clicked) = runtime.block_on(async {
        let client = bmux_client::BmuxClient::connect_with_paths_and_timeout(
            &paths,
            "presentation-test",
            support::HANG_GUARD,
        )
        .await
        .expect("connect");
        let mut client =
            bmux_client::StreamingBmuxClient::from_client(client).expect("streaming client");
        client.enable_event_push().await.expect("enable event push");
        let kind = bmux_plugin::surface::presentation_event_kind("example.presentation");
        async fn next_presentation(
            client: &mut bmux_client::StreamingBmuxClient,
            kind: &str,
        ) -> bmux_plugin::surface::PublishedPresentation {
            loop {
                let event = switchy_async::time::timeout(
                    support::HANG_GUARD,
                    client.event_receiver().recv(),
                )
                .await
                .expect("the presentation arrives")
                .expect("event stream open");
                if let bmux_client::ServerEvent::PluginBusEvent {
                    kind: event_kind,
                    payload,
                } = event
                    && event_kind == kind
                {
                    break serde_json::from_slice(&payload).expect("a published presentation");
                }
            }
        }
        let published = next_presentation(&mut client, &kind).await;
        // A click on the button, forwarded as an attach client does: through
        // the generated attach input client, at the capability the
        // presentation's endpoint names.
        let endpoint = published.input.clone().expect("the panel takes input");
        assert!(bmux_attach_input_protocol::is_endpoint(&endpoint));
        let event = bmux_plugin::AttachInputEvent {
            event_kind: "pointer".into(),
            phase: "down".into(),
            button: Some("left".into()),
            target: Some(bmux_plugin::AttachInputTarget {
                surface: "panel".into(),
                region: "button".into(),
                revision: 0,
                key: None,
            }),
            ..bmux_plugin::AttachInputEvent::default()
        };
        let result: bmux_plugin::AttachInputResult =
            bmux_attach_input_protocol::attach_input::client::handle_input(
                &mut client,
                &bmux_plugin_sdk::CapabilityId::from_owned(endpoint.capability),
                (&event).into(),
            )
            .await
            .expect("the plugin takes the click")
            .into();
        assert!(result.consumed);
        (published, next_presentation(&mut client, &kind).await)
    });
    let shows = |presentation: &bmux_plugin::surface::PublishedPresentation, text: &str| {
        presentation.surfaces[0].items.iter().any(|item| {
            matches!(&item.item, bmux_plugin::RenderLayerItem::Op(bmux_plugin::RenderOp::TextRun {
                text: shown, ..
            }) if shown == text)
        })
    };
    assert!(shows(&published, " clicked 0 "));
    assert!(shows(&clicked, " clicked 1 "), "the click is counted");
    assert!(clicked.revision > published.revision);
    let layouts = bmux_plugin::layout::PluginLayoutRegistry::new(8);
    layouts
        .publish(
            "example.presentation",
            bmux_plugin::layout::PluginLayoutSnapshot {
                revision: published.revision,
                requests: published.layouts.clone(),
            },
        )
        .expect("the plugin's own layout");
    let surfaces = bmux_plugin::surface::PluginSurfaceRegistry::new(8);
    surfaces
        .publish(
            "example.presentation",
            bmux_plugin::surface::PluginSurfaceSnapshot {
                revision: published.revision,
                surfaces: published.surfaces.clone(),
            },
        )
        .expect("the plugin's own surfaces");
    let resolved = bmux_plugin::layout::resolve_plugin_layout(
        bmux_plugin::ExtensionRect::new(0, 0, 80, 24),
        (1, 1),
        &layouts.requests(),
    )
    .expect("layout resolves");
    assert_eq!(
        resolved.allocations[0].rect,
        bmux_plugin::ExtensionRect::new(62, 0, 18, 24)
    );
    assert!(
        published.surfaces[0]
            .interactive_regions
            .iter()
            .any(|region| region.local_id == "button")
    );
}

/// A dylib plugin's command runs a terminal of its own (a program session) and
/// publishes a presentation embedding the terminal's content, sized as the
/// terminal is.
#[test]
fn a_dylib_plugin_embeds_a_terminal_it_runs() {
    let panel = build_cdylib("terminal-panel-plugin");
    let sandbox_plugin = [("example.terminal_panel", panel.as_path())];
    let mut sandbox = Sandbox::new(&sandbox_plugin);
    sandbox.start();
    let open = sandbox.run(&[
        "plugin",
        "run",
        "example.terminal_panel",
        "open",
        "--program",
        "cat",
    ]);
    support::assert_success(&open, "open the panel");
    let stdout = String::from_utf8_lossy(&open.stdout);
    let pane = stdout
        .lines()
        .find_map(|line| line.strip_prefix("showing cat ("))
        .and_then(|rest| rest.strip_suffix(')'))
        .and_then(|id| id.parse::<switchy_uuid::Uuid>().ok())
        .unwrap_or_else(|| panic!("the terminal's pane id: {stdout}\n{}", sandbox.evidence()));
    let published = sandbox.published_presentation("example.terminal_panel");
    let embed = published.surfaces[0]
        .items
        .iter()
        .find_map(|item| match &item.item {
            bmux_plugin::RenderLayerItem::Embed(embed) => Some(*embed),
            _ => None,
        })
        .expect("the panel embeds the terminal");
    assert_eq!(embed.content, pane);
    assert_eq!(embed.rect, bmux_plugin::ExtensionRect::new(0, 1, 48, 16));
    let surfaces = bmux_plugin::surface::PluginSurfaceRegistry::new(8);
    surfaces
        .publish(
            "example.terminal_panel",
            bmux_plugin::surface::PluginSurfaceSnapshot {
                revision: published.revision,
                surfaces: published.surfaces,
            },
        )
        .expect("a valid presentation");
}

/// `PATH` for the server, the caller's directories first: the system's own `python3` on macOS
/// is older than the SDK takes (3.10).
fn callers_path_first() -> std::ffi::OsString {
    let mut path = std::env::var_os("PATH").unwrap_or_default();
    path.push(":");
    path.push(support::system_path());
    path
}

/// Put the Python SDK beside a plugin, as an installed one ships it.
fn ship_python_sdk(plugin: &Path) {
    for package in ["bmux_ui", "bmux_plugin"] {
        let source = workspace_root()
            .join("packages/plugin-ui-python")
            .join(package);
        let shipped = plugin.join(package);
        std::fs::create_dir_all(&shipped).expect("create sdk dir");
        for entry in std::fs::read_dir(&source).expect("read sdk") {
            let path = entry.expect("sdk entry").path();
            if path.extension().is_some_and(|extension| extension == "py") {
                std::fs::copy(&path, shipped.join(path.file_name().expect("file name")))
                    .expect("copy sdk");
            }
        }
    }
}

const PYTHON_SERVICES: &str = "examples/process-plugin-python-services";

/// `examples/process-plugin-python-services` in a real server: a Rust plugin
/// calls the operations it serves and follows its stream, it switches the tab
/// of the client that asks for it, and its values outlive the server.
#[test]
fn a_python_plugin_serves_contracts_switches_tabs_and_keeps_values() {
    let watcher = build_cdylib("watcher-plugin");
    let mut sandbox = Sandbox::new(&[("example.watcher", &watcher)]);
    let example = workspace_root().join(PYTHON_SERVICES);
    sandbox.add_plugin_dir("example.python-counter", &example);
    ship_python_sdk(&sandbox.env.root().join("plugins/example.python-counter"));
    sandbox.enable(&["example.python-counter", "example.watcher"]);
    sandbox.start();
    sandbox.wait_for_log(&[
        "watcher: activation bumped to 2, read back 2",
        "watcher: activation bumped to 5, read back 5",
        "watcher: activation followed 2 streamed values to 7",
    ]);
    sandbox.wait_for_log_line(&["the counter starts at 0", "example.python-counter"]);

    support::assert_success(&sandbox.run(&["new-session", "desk"]), "create a session");
    for name in ["left", "right"] {
        let created = sandbox.run(&["new-tab", "--session", "desk", "--name", name]);
        support::assert_success(&created, "create a tab");
    }
    let runtime = switchy_async::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    let manifest = std::fs::read_to_string(example.join("plugin.toml")).expect("manifest");
    let service = bmux_plugin_schema::json_bridge::manifest_service(&manifest, "goto-commands/v1")
        .expect("contract");
    let goto = async |client: &mut bmux_client::BmuxClient, target: &str| {
        let request = service
            .schema
            .encode_request("goto-tab", &serde_json::json!({ "target": target }))
            .expect("request");
        let answer = client
            .invoke_service_raw(
                "example.python-counter.goto",
                bmux_ipc::InvokeServiceKind::Command,
                "goto-commands/v1",
                "goto-tab",
                bmux_plugin_sdk::service_contract::encode(
                    "goto-commands/v1",
                    &service.contract,
                    &request,
                )
                .expect("frame"),
            )
            .await
            .expect("goto-tab");
        let accepted =
            bmux_plugin_sdk::service_contract::decode_response(&answer).expect("accepted");
        service
            .schema
            .decode_response("goto-tab", accepted)
            .expect("response")
    };
    runtime.block_on(async {
        let mut client = connect(&sandbox, "goto-test").await;
        for (target, before) in [
            ("left", serde_json::Value::Null),
            ("right", "left".into()),
            ("left", "right".into()),
        ] {
            assert_eq!(
                goto(&mut client, target).await,
                serde_json::json!({ "Ok": before }),
                "{}",
                sandbox.evidence()
            );
            let tabs = bmux_tabs_plugin_api::tabs_state::client::list_tabs(&mut client, None)
                .await
                .expect("tabs");
            let active: Vec<&str> = tabs
                .iter()
                .filter(|tab| tab.active)
                .map(|tab| tab.name.as_str())
                .collect();
            assert_eq!(active, [target], "{tabs:?}");
        }
        let missing = goto(&mut client, "no-such-tab").await;
        assert!(missing.get("Err").is_some(), "{missing}");
    });

    sandbox.restart();
    sandbox.wait_for_log_line(&["the counter starts at 7", "example.python-counter"]);
}

/// Does what `incr` asks for by number, with modules of the example's.
const TRICKS: &str = r#"
import os
import counter_commands, counter_state, tabs_commands
from bmux_plugin import HostError, Plugin

class Commands(counter_commands.Service):
    def incr(self, call, by):
        if by == 1:
            tabs_commands.Client(call).switch_tab("other")
        if by == 2:
            State.dies = True
            counter_state.Client(call).get()
        if by == 3:
            return counter_state.Client(call).get() + by
        if by == 4:
            with counter_commands.Client(call).count(0) as events:
                return next(iter(events)) + by
        return by

    def count(self, call, to):
        try:
            while True:
                to += 1
                yield to
        finally:
            print("trick: its stream ended")

class State(counter_state.Service):
    dies = False

    def get(self, call):
        if self.dies:
            os._exit(3)
        return 100

plugin = Plugin()

@plugin.on_activate
def activate(call):
    try:
        counter_state.Client(call).get()
    except HostError as error:
        print(f"trick: its activation got no answer: {error}")

plugin.provide(Commands())
plugin.provide(State())
plugin.run()
"#;

/// What a Python plugin's calls come to when they do not simply succeed: one it
/// did not declare is refused and the refusal names the capability, one that
/// comes back to the plugin is answered, a stream its caller leaves is
/// cancelled, and one in which the plugin dies fails for its caller, while the
/// next one is served by a new process.
#[test]
fn a_python_plugins_calls_are_refused_answered_cancelled_and_survived() {
    use bmux_plugin_schema::{ir, manifest};
    let schema = |source: &str| ir::lower(&bmux_plugin_schema::compile(source).expect("schema"));
    let mut set = ir::PackageSet::new();
    set.insert(schema(
        &std::fs::read_to_string(
            workspace_root().join("examples/counter-plugin-api/bpdl/counter.bpdl"),
        )
        .expect("counter schema"),
    ));
    let package = schema(
        "plugin example.tricks version 1; import counter = example.counter;
         world tricks { provide counter.counter-commands; provide counter.counter-state; }
         component { name \"Tricks\"; }",
    );
    let manifest = manifest::generate_process(
        &set,
        &package,
        &manifest::Release {
            version: "0.1.0".into(),
        },
        &manifest::ProcessEntry {
            entry: "python3".into(),
            args: vec!["plugin.py".into()],
        },
    )
    .expect("manifest");

    let mut sandbox = Sandbox::new(&[]);
    sandbox.add_plugin_dir("example.tricks", &workspace_root().join(PYTHON_SERVICES));
    let plugin = sandbox.env.root().join("plugins/example.tricks");
    std::fs::write(plugin.join("plugin.toml"), manifest).expect("write manifest");
    std::fs::write(plugin.join("plugin.py"), TRICKS).expect("write script");
    ship_python_sdk(&plugin);
    sandbox.enable(&["example.tricks"]);
    sandbox.start();
    let command = |by: u64| {
        let request = format!("{{\"by\": {by}}}");
        sandbox.command(&[
            "plugin",
            "invoke",
            "example.tricks",
            "counter-commands/v1",
            "incr",
            &request,
        ])
    };
    let answers = |by: u64, expected: &str| {
        let output = command(by).output().expect("invoke");
        support::assert_success(&output, "plugin invoke");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    };
    let fails = |by: u64, reason: &str| {
        let output = command(by).output().expect("invoke");
        let text = support::combined_output(&output);
        assert!(!output.status.success() && text.contains(reason), "{text}");
    };
    fails(1, "bmux.tabs.write");
    answers(3, "103");

    answers(4, "5");
    sandbox.wait_for_log_line(&["trick: its stream ended"]);
    answers(5, "5");

    sandbox.wait_for_log_line(&[
        "trick: its activation got no answer",
        "still being activated",
    ]);

    fails(2, "ended without answering");
    answers(5, "5");
}
