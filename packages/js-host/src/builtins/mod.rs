//! Node's own modules: JavaScript in this directory, over a few functions of the host.
//!
//! A module's file is a function `(natives, require, process)` that returns what the module
//! exports. It is compiled when something first asks for the module, so scripts that use none
//! pay for none. `names.txt` lists what Node's modules export. What ours lack of that throws
//! when it is called, and says so.

pub mod buffer;
mod children;
mod ciphers;
pub mod contexts;
mod crypto;
mod datagrams;
pub mod files;
mod keys;
mod natives;
mod network;
mod ports;
mod resolving;
mod serve;
mod sockets;
pub mod terminals;
pub mod threads;
mod tls;
mod web_sockets;
mod zlib;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::rc::Rc;
use std::time::Duration;

use bmux_js::host::{HostProperty, Rooted};
use bmux_js::module::ModuleFailure;
use bmux_js::value::{Gc, Throw};
use bmux_js::{JsResult, Runtime, Value};
use bmux_js_resolve::Code as ErrorCode;

use crate::commonjs::quoted;
use crate::console;
use crate::host::{State, define_clock, define_next_tick};
use crate::inspect::{Compact, Getters, InspectOptions, Sorted};
use crate::modules::exception;
use crate::schedule;

/// The files of the modules, by name.
const SOURCES: &[(&str, &str)] = &[
    ("assert", include_str!("assert.js")),
    ("async_hooks", include_str!("async_hooks.js")),
    ("buffer", include_str!("buffer.js")),
    ("child_process", include_str!("child_process.js")),
    ("console", include_str!("console.js")),
    ("internal/consoles", include_str!("internal/consoles.js")),
    ("constants", include_str!("constants.js")),
    (
        "diagnostics_channel",
        include_str!("diagnostics_channel.js"),
    ),
    ("crypto", include_str!("crypto.js")),
    ("dns", include_str!("dns.js")),
    ("dns/promises", include_str!("dns-promises.js")),
    ("events", include_str!("events.js")),
    ("fs", include_str!("fs.js")),
    ("fs/promises", include_str!("fs-promises.js")),
    ("cluster", include_str!("cluster.js")),
    ("dgram", include_str!("dgram.js")),
    ("domain", include_str!("domain.js")),
    ("inspector", include_str!("inspector.js")),
    ("repl", include_str!("repl.js")),
    ("sea", include_str!("sea.js")),
    ("trace_events", include_str!("trace_events.js")),
    ("wasi", include_str!("wasi.js")),
    ("inspector/promises", include_str!("inspector-promises.js")),
    ("internal/old-names", include_str!("internal/old-names.js")),
    ("internal/report", include_str!("internal/report.js")),
    ("http", include_str!("http.js")),
    ("http2", include_str!("http2.js")),
    ("https", include_str!("https.js")),
    (
        "internal/assertion-error",
        include_str!("internal/assertion-error.js"),
    ),
    (
        "internal/assertion-message",
        include_str!("internal/assertion-message.js"),
    ),
    (
        "internal/async-context",
        include_str!("internal/async-context.js"),
    ),
    ("internal/any-case", include_str!("internal/any-case.js")),
    ("internal/broadcast", include_str!("internal/broadcast.js")),
    ("internal/compare", include_str!("internal/compare.js")),
    ("internal/copy", include_str!("internal/copy.js")),
    ("internal/crossing", include_str!("internal/crossing.js")),
    ("internal/cursor", include_str!("internal/cursor.js")),
    ("internal/deprecate", include_str!("internal/deprecate.js")),
    ("internal/directory", include_str!("internal/directory.js")),
    (
        "internal/emitter-resource",
        include_str!("internal/emitter-resource.js"),
    ),
    ("internal/errors", include_str!("internal/errors.js")),
    (
        "internal/file-streams",
        include_str!("internal/file-streams.js"),
    ),
    ("internal/files", include_str!("internal/files.js")),
    ("internal/glob", include_str!("internal/glob.js")),
    (
        "internal/http-client",
        include_str!("internal/http-client.js"),
    ),
    (
        "internal/http-server",
        include_str!("internal/http-server.js"),
    ),
    ("internal/histogram", include_str!("internal/histogram.js")),
    ("internal/inspect", include_str!("internal/inspect.js")),
    ("internal/channel", include_str!("internal/channel.js")),
    (
        "internal/performance",
        include_str!("internal/performance.js"),
    ),
    ("internal/wire", include_str!("internal/wire.js")),
    ("internal/ciphers", include_str!("internal/ciphers.js")),
    ("internal/key-pairs", include_str!("internal/key-pairs.js")),
    ("internal/keys", include_str!("internal/keys.js")),
    ("internal/lines", include_str!("internal/lines.js")),
    ("internal/leaving", include_str!("internal/leaving.js")),
    ("internal/look-up", include_str!("internal/look-up.js")),
    ("internal/resolver", include_str!("internal/resolver.js")),
    ("internal/messages", include_str!("internal/messages.js")),
    (
        "internal/parse-args",
        include_str!("internal/parse-args.js"),
    ),
    (
        "internal/stream-tools",
        include_str!("internal/stream-tools.js"),
    ),
    ("internal/stand-ins", include_str!("internal/stand-ins.js")),
    (
        "internal/certificates",
        include_str!("internal/certificates.js"),
    ),
    ("internal/secure", include_str!("internal/secure.js")),
    ("internal/sockets", include_str!("internal/sockets.js")),
    (
        "internal/small-globals",
        include_str!("internal/small-globals.js"),
    ),
    ("internal/standard", include_str!("internal/standard.js")),
    ("internal/streams", include_str!("internal/streams.js")),
    ("internal/system", include_str!("internal/system.js")),
    ("internal/terminal", include_str!("internal/terminal.js")),
    ("internal/timers", include_str!("internal/timers.js")),
    (
        "internal/shared-variables",
        include_str!("internal/shared-variables.js"),
    ),
    (
        "internal/vm-modules",
        include_str!("internal/vm-modules.js"),
    ),
    (
        "internal/variable-text",
        include_str!("internal/variable-text.js"),
    ),
    (
        "internal/watch-mode",
        include_str!("internal/watch-mode.js"),
    ),
    (
        "internal/module-hooks",
        include_str!("internal/module-hooks.js"),
    ),
    (
        "internal/hooks-thread",
        include_str!("internal/hooks-thread.js"),
    ),
    (
        "internal/sent-errors",
        include_str!("internal/sent-errors.js"),
    ),
    ("internal/watching", include_str!("internal/watching.js")),
    ("internal/webcrypto", include_str!("internal/webcrypto.js")),
    (
        "internal/web-adapters",
        include_str!("internal/web-adapters.js"),
    ),
    ("internal/worker", include_str!("internal/worker.js")),
    ("internal/web-fetch", include_str!("internal/web-fetch.js")),
    (
        "internal/web-sockets",
        include_str!("internal/web-sockets.js"),
    ),
    (
        "internal/web-streams",
        include_str!("internal/web-streams.js"),
    ),
    (
        "internal/source-maps",
        include_str!("internal/source-maps.js"),
    ),
    (
        "internal/test/contexts",
        include_str!("internal/test/contexts.js"),
    ),
    (
        "internal/test/coverage",
        include_str!("internal/test/coverage.js"),
    ),
    (
        "internal/test/failure",
        include_str!("internal/test/failure.js"),
    ),
    (
        "internal/test/files",
        include_str!("internal/test/files.js"),
    ),
    (
        "internal/test/places",
        include_str!("internal/test/places.js"),
    ),
    (
        "internal/test/mocks",
        include_str!("internal/test/mocks.js"),
    ),
    (
        "internal/test/options",
        include_str!("internal/test/options.js"),
    ),
    (
        "internal/test/report",
        include_str!("internal/test/report.js"),
    ),
    (
        "internal/test/runner",
        include_str!("internal/test/runner.js"),
    ),
    (
        "internal/test/snapshots",
        include_str!("internal/test/snapshots.js"),
    ),
    (
        "internal/test/timers",
        include_str!("internal/test/timers.js"),
    ),
    ("internal/test/wire", include_str!("internal/test/wire.js")),
    ("module", include_str!("module.js")),
    ("net", include_str!("net.js")),
    ("os", include_str!("os.js")),
    ("path", include_str!("path.js")),
    ("perf_hooks", include_str!("perf_hooks.js")),
    ("process", include_str!("process.js")),
    ("punycode", include_str!("punycode.js")),
    ("querystring", include_str!("querystring.js")),
    ("readline", include_str!("readline.js")),
    ("readline/promises", include_str!("readline-promises.js")),
    ("stream", include_str!("stream.js")),
    ("stream/consumers", include_str!("stream-consumers.js")),
    ("stream/promises", include_str!("stream-promises.js")),
    ("stream/web", include_str!("stream-web.js")),
    ("string_decoder", include_str!("string_decoder.js")),
    ("test", include_str!("test.js")),
    ("test/reporters", include_str!("test-reporters.js")),
    ("timers", include_str!("timers.js")),
    ("timers/promises", include_str!("timers-promises.js")),
    ("tls", include_str!("tls.js")),
    ("tty", include_str!("tty.js")),
    ("url", include_str!("url.js")),
    ("util", include_str!("util.js")),
    ("util/types", include_str!("util-types.js")),
    ("v8", include_str!("v8.js")),
    ("vm", include_str!("vm.js")),
    ("worker_threads", include_str!("worker_threads.js")),
    ("zlib", include_str!("zlib.js")),
];

/// Modules that are a part of another: `(name, module, property)`, or all of it.
const PARTS: &[(&str, &str, &str)] = &[
    ("_http_agent", "internal/old-names", "_http_agent"),
    ("_http_client", "internal/old-names", "_http_client"),
    ("_http_common", "internal/old-names", "_http_common"),
    ("_http_incoming", "internal/old-names", "_http_incoming"),
    ("_http_outgoing", "internal/old-names", "_http_outgoing"),
    ("_http_server", "internal/old-names", "_http_server"),
    ("_stream_duplex", "stream", "Duplex"),
    ("_stream_passthrough", "stream", "PassThrough"),
    ("_stream_readable", "stream", "Readable"),
    ("_stream_transform", "stream", "Transform"),
    ("_stream_wrap", "internal/old-names", "_stream_wrap"),
    ("_stream_writable", "stream", "Writable"),
    ("_tls_common", "internal/old-names", "_tls_common"),
    ("_tls_wrap", "internal/old-names", "_tls_wrap"),
    ("assert/strict", "assert", "strict"),
    ("path/posix", "path", "posix"),
    ("path/win32", "path", "win32"),
    ("sys", "util", ""),
];

/// What Node's modules export: a line `module: names`, with `()` after functions.
const NAMES: &str = include_str!("names.txt");

/// The modules a script used, and what they are made with.
#[derive(Default)]
pub struct Builtins {
    exports: BTreeMap<String, Rooted>,
    natives: Option<Rooted>,
    require: Option<Rooted>,
    /// The functions under `crypto`.
    crypto: Option<Rooted>,
    /// The functions under `fetch`.
    network: Option<Rooted>,
    /// The functions under `WebSocket`.
    web_sockets: Option<Rooted>,
    /// The functions under `child_process`.
    children: Option<Rooted>,
    /// The functions under `vm`.
    contexts: Option<Rooted>,
    /// The functions under `net`.
    sockets: Option<Rooted>,
    /// The functions under `worker_threads`.
    threads: Option<Rooted>,
    /// The functions under `zlib` and the compression streams.
    zlib: Option<Rooted>,
}

/// The names Node's module `name` exports, if there is one here.
pub fn names(name: &str) -> Option<&'static str> {
    if !SOURCES.iter().any(|(known, _)| *known == name)
        && !PARTS.iter().any(|(known, ..)| *known == name)
    {
        return None;
    }
    NAMES
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
}

/// The bytes of a value cannot be reached.
pub struct Unreachable;

impl Unreachable {
    pub fn thrown(rt: &mut Runtime) -> Throw {
        Throw::Value(rt.new_error("TypeError", "The bytes of a value cannot be reached"))
    }
}

/// The bytes of a view or buffer. A view that lost its part of the buffer has none, as scripts
/// see it. What else has no bytes here must not pass for empty.
fn reach<'a>(rt: &'a Runtime, value: Option<&Value>) -> Result<Cow<'a, [u8]>, Unreachable> {
    let value = value.ok_or(Unreachable)?;
    match rt.bytes_of(value) {
        Some(bytes) => Ok(bytes),
        None if rt.is_lost_view(value) => Ok(Cow::Borrowed(&[])),
        None => Err(Unreachable),
    }
}

/// A copy of them.
fn copied(rt: &mut Runtime, value: Option<&Value>) -> JsResult<Vec<u8>> {
    let bytes = reach(rt, value).map(Cow::into_owned);
    bytes.map_err(|_| Unreachable::thrown(rt))
}

/// The error for a module of Node's that is not here.
pub fn missing(name: &str) -> ModuleFailure {
    ModuleFailure {
        class: "Error",
        message: format!("Node's '{name}' module is not available in bmux js"),
        code: Some(ErrorCode::UnknownBuiltin.as_str()),
    }
}

/// The exports of a module of Node's that are made when somebody asks for them: a module that
/// imports others spares them.
pub fn costly(name: &str) -> &'static [&'static str] {
    match name {
        "buffer" => &["Blob", "File", "resolveObjectURL"],
        "events" => &["EventEmitterAsyncResource"],
        "fs" => &[
            "Dir",
            "FileReadStream",
            "FileWriteStream",
            "ReadStream",
            "WriteStream",
            "promises",
        ],
        "crypto" => &[
            "Cipheriv",
            "Decipheriv",
            "Sign",
            "Verify",
            "subtle",
            "webcrypto",
        ],
        "_http_agent" => &["Agent", "globalAgent"],
        "_http_client" => &["ClientRequest"],
        "_http_incoming" => &["IncomingMessage"],
        "_http_outgoing" => &["OutgoingMessage"],
        "_http_server" => &["Server", "ServerResponse"],
        "http" => &[
            "Agent",
            "ClientRequest",
            "CloseEvent",
            "IncomingMessage",
            "MessageEvent",
            "OutgoingMessage",
            "Server",
            "ServerResponse",
            "WebSocket",
            "globalAgent",
        ],
        "http2" => &["Http2ServerRequest", "Http2ServerResponse", "constants"],
        "https" => &["Agent", "Server", "globalAgent"],
        "net" => &["Server", "Socket", "Stream"],
        "test" => &["mock", "snapshot"],
        "tls" => &["SecureContext", "Server", "TLSSocket"],
        "tty" => &["ReadStream", "WriteStream"],
        "worker_threads" => &[
            "BroadcastChannel",
            "MessageChannel",
            "MessagePort",
            "receiveMessageOnPort",
        ],
        _ => &[],
    }
}

/// The source of the ES module that exports `names` of a module of Node's, but not those
/// `without`.
pub fn as_module(names: &str, without: &[&str]) -> String {
    let mut source = "const v=import.meta.builtin".to_string();
    let mut list = "v as default".to_string();
    let names = names.split_ascii_whitespace();
    let names = names.map(|name| name.trim_end_matches("()"));
    for (at, name) in names.filter(|name| !without.contains(name)).enumerate() {
        let name = quoted(name);
        let _ = write!(source, ",v{at}=v[{name}]");
        let _ = write!(list, ",v{at} as {name}");
    }
    format!("{source};export{{{list}}};")
}

impl State {
    /// What Node's module `name` exports.
    pub fn builtin(self: &Rc<Self>, rt: &mut Runtime, name: &str) -> JsResult<Value> {
        let known = self.builtins.borrow().exports.get(name).map(Rooted::value);
        if let Some(known) = known {
            return Ok(known);
        }
        let roots = rt.root_table();
        let exports = if let Some((_, whole, part)) = PARTS.iter().find(|(part, ..)| *part == name)
        {
            let whole = self.builtin(rt, whole)?;
            if part.is_empty() {
                whole
            } else {
                let key = rt.key(part);
                rt.get_v(&whole, key)?
            }
        } else {
            let Some((_, source)) = SOURCES.iter().find(|(known, _)| *known == name) else {
                return Err(exception(rt, &missing(name)));
            };
            let file = format!("node:{name}");
            rt.hide_in_stacks(&file);
            let natives = self.natives(rt)?;
            let require = self.internal_require(rt);
            let module = match rt.eval_script(source, &file) {
                Ok(module) => roots.root(module),
                Err(error) => return Err(self.thrown(rt, error)),
            };
            let process = rt.get_global("process")?;
            rt.call(
                &module.value(),
                &Value::Undefined,
                &[natives.value(), require.value(), process],
            )?
        };
        let exports = roots.root(exports);
        complete(rt, name, &exports.value())?;
        self.builtins
            .borrow_mut()
            .exports
            .insert(name.to_string(), exports.clone());
        Ok(exports.value())
    }

    /// The function modules get other modules with.
    fn internal_require(self: &Rc<Self>, rt: &mut Runtime) -> Rooted {
        if let Some(require) = &self.builtins.borrow().require {
            return require.clone();
        }
        let state = Rc::clone(self);
        let require = rt.create_function("require", 1, move |rt, _, args| {
            let name = text(rt, args, 0)?;
            state.builtin(rt, &name)
        });
        let require = rt.root_table().root(require);
        self.builtins.borrow_mut().require = Some(require.clone());
        require
    }

    /// Defines a function that gives those that `make` makes, the same ones each time.
    fn define_kept(
        self: &Rc<Self>,
        rt: &mut Runtime,
        object: Gc,
        name: &str,
        make: fn(&mut Runtime, &Rc<Self>) -> Value,
        kept: fn(&mut Builtins) -> &mut Option<Rooted>,
    ) {
        let state = Rc::clone(self);
        rt.define_function(object, name, 0, move |rt, _, _| {
            let held = kept(&mut state.builtins.borrow_mut()).clone();
            let functions = held.unwrap_or_else(|| {
                let functions = make(rt, &state);
                let functions = rt.root_table().root(functions);
                *kept(&mut state.builtins.borrow_mut()) = Some(functions.clone());
                functions
            });
            Ok(functions.value())
        });
    }

    /// The functions of the host that modules use.
    fn natives(self: &Rc<Self>, rt: &mut Runtime) -> JsResult<Rooted> {
        if let Some(natives) = &self.builtins.borrow().natives {
            return Ok(natives.clone());
        }
        let natives = Value::Object(rt.new_object());
        let natives = rt.root_table().root(natives);
        define_inspect(rt, self, &natives);
        if let Value::Object(object) = natives.value() {
            rt.define_function(object, "buffers", 1, |rt, _, args| {
                Ok(buffer::functions(
                    rt,
                    &args.first().cloned().unwrap_or_default(),
                ))
            });
            let state = Rc::clone(self);
            rt.define_function(object, "wire", 3, move |rt, _, args| {
                Ok(crate::copies::functions(rt, &state, args))
            });
            let state = Rc::clone(self);
            rt.define_function(object, "files", 0, move |rt, _, _| {
                Ok(files::functions(rt, &state))
            });
            self.define_kept(rt, object, "crypto", crypto::functions, |all| {
                &mut all.crypto
            });
            self.define_kept(rt, object, "zlib", zlib::functions, |all| &mut all.zlib);
            self.define_kept(rt, object, "network", network::functions, |all| {
                &mut all.network
            });
            self.define_kept(rt, object, "webSockets", web_sockets::functions, |all| {
                &mut all.web_sockets
            });
            self.define_kept(rt, object, "children", children::functions, |all| {
                &mut all.children
            });
            self.define_kept(rt, object, "vm", contexts::functions, |all| {
                &mut all.contexts
            });
            self.define_kept(rt, object, "sockets", sockets::functions, |all| {
                &mut all.sockets
            });
            self.define_kept(rt, object, "threads", threads::functions, |all| {
                &mut all.threads
            });
            // The functions of the scripts that pages and programs share.
            for (name, file, source) in [
                (
                    "webStreams",
                    "node:internal/web-streams",
                    bmux_web_scripts::STREAMS,
                ),
                (
                    "webFetch",
                    "node:internal/web-fetch",
                    bmux_web_scripts::FETCH,
                ),
            ] {
                let state = Rc::clone(self);
                rt.define_function(object, name, 0, move |rt, _, _| {
                    rt.hide_in_stacks(file);
                    let made = rt.eval_script(source, file);
                    made.map_err(|error| state.thrown(rt, error))
                });
            }
            natives::define(rt, self, object);
            ports::define(rt, self, object);
            terminals::define(rt, self, object);
            schedule::define(rt, self, object);
            define_clock(rt, self, object);
            define_next_tick(rt, self, object);
        }
        for (name, function) in [
            ("listenersOf", &self.listeners_of),
            ("later", &self.later),
            ("extendClones", &self.extend_clones),
            ("clone", &self.clone_with),
            ("told", &self.described),
            ("countOf", &self.count_of),
            ("copyOf", &self.copy_of),
            ("show", &self.show),
        ] {
            let property = HostProperty {
                value: function.borrow().as_ref().map(Rooted::value),
                ..HostProperty::default()
            };
            rt.define_host_property(&natives.value(), name, property)?;
        }
        self.builtins.borrow_mut().natives = Some(natives.clone());
        Ok(natives)
    }
}

/// Adds the functions a module of ours lacks: each says so when it is called.
fn complete(rt: &mut Runtime, module: &str, exports: &Value) -> JsResult<()> {
    let Value::Object(object) = exports else {
        return Ok(());
    };
    for name in names(module).unwrap_or_default().split_ascii_whitespace() {
        let Some(name) = name.strip_suffix("()") else {
            continue;
        };
        let key = rt.key(name);
        if rt.has_property(*object, key)? {
            continue;
        }
        let failure = ModuleFailure {
            class: "Error",
            message: format!("Node's {module}.{name}() is not available in bmux js"),
            code: Some("ERR_METHOD_NOT_IMPLEMENTED"),
        };
        rt.define_function(*object, name, 0, move |rt, _, _| {
            Err(exception(rt, &failure))
        });
    }
    Ok(())
}

fn text(rt: &mut Runtime, args: &[Value], at: usize) -> JsResult<String> {
    let text = rt.to_string(&args.get(at).cloned().unwrap_or_default())?;
    Ok(rt.string_text(text))
}

/// The functions about showing values.
fn define_inspect(rt: &mut Runtime, state: &Rc<State>, natives: &Rooted) {
    let Value::Object(object) = natives.value() else {
        return;
    };
    // `(value, options)`, where the options are complete.
    let own = Rc::clone(state);
    rt.define_function(object, "inspect", 2, move |rt, _, args| {
        let options = options(rt, args.get(1))?;
        let value = args.first().cloned().unwrap_or_default();
        let text = own.inspect(rt, &value, &options)?;
        Ok(rt.string_value(&text))
    });
    // `(options, ...values)`.
    let own = Rc::clone(state);
    rt.define_function(object, "format", 2, move |rt, _, args| {
        let options = match args.first() {
            None | Some(Value::Undefined) => own.shown_as(),
            given => options(rt, given)?,
        };
        let text = console::format_with(rt, &own, args.get(1..).unwrap_or_default(), &options)?;
        Ok(rt.string_value(&text))
    });
    let own = Rc::clone(state);
    rt.define_function(object, "showAs", 1, move |rt, _, args| {
        let mut options = options(rt, args.first())?;
        options.given = None;
        *own.shown_as.borrow_mut() = options;
        Ok(Value::Undefined)
    });
    // The table that `console.table(value, columns)` prints of an object.
    let own = Rc::clone(state);
    rt.define_function(object, "table", 2, move |rt, _, args| {
        let text = console::table(rt, &own, args)?.unwrap_or_default();
        Ok(rt.string_value(&text))
    });
    // How `console.timeEnd` tells a number of milliseconds.
    rt.define_function(object, "took", 1, |rt, _, args| {
        let ms = match args.first() {
            Some(Value::Number(ms)) => *ms,
            _ => 0.0,
        };
        let took = Duration::try_from_secs_f64(ms / 1000.0).unwrap_or_default();
        Ok(rt.string_value(&console::duration_text(took)))
    });
    // The class of an object; `''` for primitives.
    rt.define_function(object, "typeOf", 1, |rt, _, args| {
        let name = args.first().map_or("", |value| rt.object_type(value));
        Ok(rt.string_value(name))
    });
}

fn options(rt: &mut Runtime, given: Option<&Value>) -> JsResult<InspectOptions> {
    let mut options = InspectOptions::default();
    if let Some(given @ Value::Object(_)) = given {
        read_options(rt, given, &mut options)?;
        options.given = Some(rt.root_table().root(given.clone()));
    }
    Ok(options)
}

/// Reads the options of Node's `inspect` that `given` has into `options`.
pub fn read_options(rt: &mut Runtime, given: &Value, options: &mut InspectOptions) -> JsResult<()> {
    /// A size, which is unlimited if `null`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Saturates.
    fn size(rt: &mut Runtime, value: &Value) -> JsResult<usize> {
        Ok(match value {
            Value::Null => usize::MAX,
            value => rt.to_number(value)? as usize,
        })
    }
    let get = |rt: &mut Runtime, name: &str| {
        let key = rt.key(name);
        let value = rt.get_v(given, key)?;
        Ok((!value.is_undefined()).then_some(value))
    };
    if let Some(value) = get(rt, "depth")? {
        #[allow(clippy::cast_possible_truncation)] // Saturates.
        let depth = match value {
            Value::Null => i64::MAX,
            value => rt.to_number(&value)?.floor() as i64,
        };
        options.depth = depth;
    }
    if let Some(value) = get(rt, "maxArrayLength")? {
        options.max_entries = size(rt, &value)?;
    }
    if let Some(value) = get(rt, "maxStringLength")? {
        options.max_string = size(rt, &value)?;
    }
    if let Some(value) = get(rt, "breakLength")? {
        options.break_length = size(rt, &value)?;
    }
    if let Some(value) = get(rt, "compact")? {
        options.compact = match value {
            Value::Bool(true) => Compact::All,
            Value::Bool(false) => Compact::Levels(0),
            value => Compact::Levels(size(rt, &value)?),
        };
    }
    for (name, place) in [
        ("colors", &mut options.colors),
        ("showHidden", &mut options.show_hidden),
        ("showProxy", &mut options.show_proxy),
        ("customInspect", &mut options.custom),
        ("numericSeparator", &mut options.separators),
    ] {
        if let Some(value) = get(rt, name)? {
            *place = rt.truthy(&value);
        }
    }
    if let Some(value) = get(rt, "sorted")? {
        options.sorted = if rt.is_callable(&value) {
            Sorted::By(rt.root_table().root(value))
        } else if rt.truthy(&value) {
            Sorted::ByText
        } else {
            Sorted::No
        };
    }
    if let Some(value) = get(rt, "getters")? {
        options.getters = match &value {
            Value::String(text) => match rt.string_text(*text).as_str() {
                "get" => Getters::Alone,
                "set" => Getters::WithSetter,
                _ => Getters::None,
            },
            value if rt.truthy(value) => Getters::All,
            _ => Getters::None,
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{PARTS, SOURCES, as_module, names};

    #[test]
    fn the_names_of_every_module_are_known() {
        let modules = SOURCES.iter().map(|(name, _)| *name);
        for name in modules.chain(PARTS.iter().map(|(name, ..)| *name)) {
            let known = names(name).is_some();
            assert_eq!(known, !name.starts_with("internal/"), "{name}");
        }
        // Each that names lead to is here.
        for name in bmux_js_resolve::NAMES
            .iter()
            .chain(bmux_js_resolve::WITH_SCHEME)
        {
            assert!(names(name).is_some(), "{name}");
        }
        assert_eq!(names("none"), None);
        assert_eq!(names("internal/errors"), None);
    }

    #[test]
    fn imports_take_the_values_a_module_has() {
        assert_eq!(
            as_module("sep new join()", &["new"]),
            "const v=import.meta.builtin,v0=v[\"sep\"],v1=v[\"join\"];\
             export{v as default,v0 as \"sep\",v1 as \"join\"};"
        );
    }
}
