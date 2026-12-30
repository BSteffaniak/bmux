//! The names of Node's own modules.

/// The names of Node's modules, but for those that need `node:`.
pub const NAMES: &[&str] = &[
    "_http_agent",
    "_http_client",
    "_http_common",
    "_http_incoming",
    "_http_outgoing",
    "_http_server",
    "_stream_duplex",
    "_stream_passthrough",
    "_stream_readable",
    "_stream_transform",
    "_stream_wrap",
    "_stream_writable",
    "_tls_common",
    "_tls_wrap",
    "assert",
    "assert/strict",
    "async_hooks",
    "buffer",
    "child_process",
    "cluster",
    "console",
    "constants",
    "crypto",
    "dgram",
    "diagnostics_channel",
    "dns",
    "dns/promises",
    "domain",
    "events",
    "fs",
    "fs/promises",
    "http",
    "http2",
    "https",
    "inspector",
    "inspector/promises",
    "module",
    "net",
    "os",
    "path",
    "path/posix",
    "path/win32",
    "perf_hooks",
    "process",
    "punycode",
    "querystring",
    "readline",
    "readline/promises",
    "repl",
    "stream",
    "stream/consumers",
    "stream/promises",
    "stream/web",
    "string_decoder",
    "sys",
    "timers",
    "timers/promises",
    "tls",
    "trace_events",
    "tty",
    "url",
    "util",
    "util/types",
    "v8",
    "vm",
    "wasi",
    "worker_threads",
    "zlib",
];

/// Those that need `node:`, since packages have these names too. `sqlite` is not here, as nothing
/// here can open a database: who tries it takes a package if that fails.
pub const WITH_SCHEME: &[&str] = &["sea", "test", "test/reporters"];

/// Whether `name` alone is one of Node's modules.
pub fn is_builtin(name: &str) -> bool {
    NAMES.contains(&name)
}

/// Whether `node:` and `name` is one of Node's modules.
pub fn is_builtin_with_scheme(name: &str) -> bool {
    is_builtin(name) || WITH_SCHEME.contains(&name)
}
