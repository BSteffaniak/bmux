# bmux_js_host

Runs JavaScript and TypeScript files on [`bmux_js`](../js/README.md) outside a
page: the library behind [`bmux js`](../js-cli/README.md).

```rust,ignore
let status = bmux_js_host::on_script_thread(|| {
    let mut host = Host::new(Rc::new(NativeSystem::new()), &HostOptions { directory, ..Default::default() });
    let result = host.run_file(Path::new("script.js"));
    host.finish(result) // reports errors, returns the exit code
});
```

`Host` runs a program to the end of its event loop. Programs reach the operating
system only through the `System` trait (tests give it a clock and streams of
their own), as far as [`Access`](#access) allows, and run under `Limits`: memory (1 GB unless changed), time for the
whole run, and time for one turn. Every host needs a thread with
`SCRIPT_STACK_BYTES` of stack, which `on_script_thread` provides.

## What scripts have

- `console`: `log`, `info`, `debug`, `warn`, `error`, `trace`, `assert`, `dir`,
  `dirxml`, `table`, `group`, `groupCollapsed`, `groupEnd`, `count`,
  `countReset`, `time`, `timeLog`, `timeEnd`, `clear`, with Node's `%`
  substitutions, and in colors on a terminal that has some or as `FORCE_COLOR` says.
- `setTimeout`, `setInterval`, `setImmediate` and their `clear` functions,
  `queueMicrotask`.
- `performance`: `now`, `timeOrigin`, `mark`, `measure` and what asks for them and removes
  them, and `PerformanceObserver`.
- `process`: `argv`, `env`, `exit()`, `exitCode`, `nextTick()`, `cwd()`,
  `platform`, `arch`, `pid`, and the streams `stdin`, `stdout` and `stderr`.
  `process.env` makes text of what is put there, as in Node. (Unlike there, a text with a NUL is
  not cut off at it, and variables whose name is empty or has a `=` stay.)
- `URL`, `URLSearchParams`, `TextEncoder`, `TextDecoder` (UTF-8 and UTF-16),
  `atob`, `btoa`, `structuredClone`, `DOMException`, `EventTarget`, `Event`,
  `AbortController`, `AbortSignal`, `crypto`, `global`.
- The streams of the web ([`bmux_web_scripts`](../web-scripts/README.md)): `ReadableStream`,
  `WritableStream`, `TransformStream`, their readers, writers, controllers and queuing
  strategies, `TextEncoderStream`, `TextDecoderStream`, `CompressionStream` and
  `DecompressionStream`. They are compiled when a script first asks for one.
- Modules from files: relative, absolute and `file:` specifiers, static and
  dynamic, and JSON modules (with or without `with { type: 'json' }`; other
  attributes are errors, as in Node, also where a module is loaded already).
  `import.meta` has `url`, `filename`, `dirname`, `main` and `resolve()`.
- Packages in `node_modules`, `#` names and a package's own name, found by Node's
  rules ([`bmux_js_resolve`](../js-resolve/README.md)). Nothing is installed.
- CommonJS modules, with `require`, `module`, `exports`, `__filename` and
  `__dirname` (see below).

- Some of Node's own modules (see below).

A file is an ES module when it ends in `.mjs` or `.mts` or the `package.json` of
its package has `"type": "module"`, and a CommonJS module when it ends in `.cjs`
or `.cts` or that says `"commonjs"`. Otherwise it is a CommonJS module unless
only an ES module can contain what it does (`import`, `export`, top-level
`await`).

## CommonJS

`require` finds, runs and keeps modules as Node's does, with `require.resolve`,
`require.cache`, `require.main`, `require.extensions` and Node's error codes.
Code from the command line and prompts have it too.

- `import` of a CommonJS module gives its `module.exports` as `default` (and as
  `"module.exports"`), and the names Node's scanner finds in its source.
- `require` of an ES module runs it at once and gives its namespace. It is
  refused, before anything runs, when the module or one it imports has a
  top-level `await` (`ERR_REQUIRE_ASYNC_MODULE`) or runs already
  (`ERR_REQUIRE_CYCLE_MODULE`).
- Native code (`.node`) cannot be loaded.

What differs from Node: `export * from` in compiled CommonJS is followed for any
number of modules, not only for 255, and reading a name that is missing from the
unfinished `exports` of a cycle warns nobody.

A module that cannot be parsed is an error whose message says where.

## Node's modules

There are `assert`, `async_hooks`, `buffer`, `console`, `constants`, `crypto`,
`cluster`, `dgram`, `diagnostics_channel`, `dns`, `dns/promises`, `domain`, `events`, `fs`, `module`, `os`, `path`, `process`,
`punycode`, `querystring`, `readline`, `readline/promises`, `stream`, `stream/consumers`, `stream/promises`,
`stream/web`, `string_decoder`, `sys`, `test`, `test/reporters`, `timers`, `timers/promises`, `tty`,
`url`, `util`, `vm`, `worker_threads` and
`zlib`, with and without `node:` (`test` and `test/reporters` only with it, as in Node), for `require`, `import` and
`process.getBuiltinModule`. Each is a file in `src/builtins/`, compiled when a
script first asks for it, so scripts that use none pay for none.

They follow Node 24.18.0, and `process.version` and `process.versions.node` say
so: packages choose what they use by that number, and it is the version whose
output the tests hold them to. `process.versions.bmux` tells `bmux js` apart.

Others are there so that programs load that only mention them, but they cannot
act yet: `http2`, `inspector`,
`inspector/promises`, `perf_hooks`, `repl`, `sea`, `trace_events`, `v8` and
`wasi`.
[Their list](#modules-that-cannot-act-yet) says what works.

A function that is missing from a module is
there, but throws when it is called: `ERR_METHOD_NOT_IMPLEMENTED`, "Node's
util.diff() is not available in bmux js". Missing values are `undefined`.
`src/builtins/names.txt` lists the names of Node's.

What else differs from Node:

**`assert`**

- Messages have no colors, not even on a terminal.
- `deepEqual([1], [null])` throws. Node takes `null` in an expected array for
  equal to anything there, a mistake that only the loose comparison has.

**`async_hooks`**

- `AsyncLocalStorage` works as in Node. What runs has ids as there, but not the same numbers: Node
  also numbers what only it knows of. Microtasks have 0, as in Node without hooks. `enable` of a hook
  and `executionAsyncResource()` throw. `asyncWrapProviders` is `undefined`.
- When an exception ends the program, listeners of `exit` run in no store; in
  Node in that of the exception.

**`buffer`**

- A `Buffer` has at most 2^31 bytes, as every buffer of the engine;
  `constants.MAX_LENGTH` says so. Small ones do not share a pool:
  `buffer.buffer` holds the bytes of that buffer alone. The global `Buffer` is
  made when a script first asks for it.
- Searching for UTF-16 text in a buffer with an odd number of bytes finds it or
  gives -1; Node can give a place where it is not.

**`cluster`**

- The primary program opens a port and hands the socket to each worker that asks for it. The
  workers then take connections by themselves, whoever is free first. This is `SCHED_NONE` of
  Node, which has `SCHED_RR` unless it is told otherwise, but for Windows. Who asks for that, by
  `schedulingPolicy` or `NODE_CLUSTER_SCHED_POLICY=rr`, gets it: the primary program takes all
  connections and hands them out in turn, which costs more for each. A worker that is killed
  before it took one does not lose it. One that has `maxConnections` already closes what it gets;
  Node asks the next.
- Servers of `net`, `tls`, `http` and `https` are shared, on Unix also those at a path. On
  Windows, a worker listens at a path by itself, so that only one can.
- A server with `exclusive: true` and sockets of `dgram` are the worker's own: a second worker
  that wants the same port gets `EADDRINUSE`, unless both set `reuseAddr`.
- A worker that leaves serves the connections it has taken, and the others take the rest. One that
  is killed loses its own.
- On Windows, the system gives a connection to the program that began to wait last. As long as one
  worker keeps up, it gets nearly all; the others get some when it is busy.
- A worker can have 1024 ports open that it shares; more are `EMFILE`.
- `cluster.fork` needs the permission to start programs, and a worker is restricted as the
  primary program is. Both check whether they may listen.

**`dgram`**

- What waits for the script is at most 256 datagrams or about 256 KB for each socket. Beyond that nothing
  is read, and the system drops what it has no room for. What waits to be sent counts as memory of the script.
- A restricted script that only sends (it never calls `bind`) hears only those it sent to:
  see [the permissions](#access).
- A socket of `udp6` joins groups of IPv6 only, and `addSourceSpecificMembership` is for IPv4 only
  (`ENOTSUP`). `bind` with `fd`, and `BlockList`, throw.

**`diagnostics_channel`**

- `inspect` of a channel shows no `_index`.

**`dns`**

- `lookup` asks the system, which tells why it knows no address only in words: each error but
  `EAI_AGAIN` is `ENOTFOUND`. `hints` change nothing. `lookupService` throws.
- The `resolve` functions and `reverse` ask the servers of `/etc/resolv.conf` (of its options,
  only `timeout` counts, as in Node), on Windows those of the networks that are up, or those of
  `setServers`. On macOS, servers that are only for some names (as a VPN has them) are not known.
- `reverse` looks into the system's hosts file first. As in Node, the first name there is left
  out: with `127.0.0.1 localhost` it is an empty array.
- Each question has a socket of its own, with a port and a number that are random; at most 64 are
  out at the same time. An answer counts only from the server that was asked, and with the same
  question; one that is too long for a datagram is fetched over TCP. Nothing checks signatures
  (DNSSEC), as in Node.
- Names in answers can hold any byte: `\` is before what means something else, and before the
  three digits of what is no plain character. The texts of `resolveTxt`, `resolveNaptr` and
  `resolveCaa` are as they came, one character for each byte.
- `setServers` refuses a port of 0 or above 65535; Node ends or takes another one.

**`Error`**

- What the call sites of `Error.prepareStackTrace` do not tell is in the README
  of [`bmux_js`](../js/README.md). Node's own frames and those of built-in
  functions are not among them.
- `Error.captureStackTrace(object)` writes the first line of `object.stack` at
  once; Node does when it is first read, with the `message` it has by then. An
  object that is no error gets a plain property, not an accessor.

**`console`**

- What a program puts in place of `process.stdout.write` or `stderr.write` gets
  what is printed, but only one argument. `table` has no colors. What is printed
  just after `stdout.end()` is not lost.
- `profile`, `profileEnd`, `timeStamp`, `context` and `createTask` only show something in a debugger,
  which there is not. `Console`, `context` and `createTask` are accessors until they are first read.
- A `Console` takes any object with `write` for a stream; Node wants `removeListener`, too.

**`child_process`**

- More than three streams and sockets as `stdio` throw.
- `fork` and `spawn` with `'ipc'` work with Node as the other end, too, but not on Windows: there
  they throw for other programs than `bmux js`, and a script that Node started has no
  `process.send`.
- `send` takes a `net.Socket` or a `net.Server`, with `keepOpen`, and what arrives is one. Where this
  differs from Node:
  - What came over a socket and was not read by the script goes along, and what the script wrote
    before is sent first. Node loses the one, and may lose the other. Until the other side of the
    connection took that, later messages wait. If the program at the other end is Node, a socket of
    which something was read already stays here, with an `ERR_INVALID_HANDLE_TYPE`.
  - A server that sent a connection to another program does not wait for its end when it closes,
    nor does `getConnections` count it. A Node that sent it to `bmux js` waits in vain.
  - Sockets of `dgram`, connections that a server of `http` reads by itself, and on Windows
    what has a path cannot be sent. A server of `http` arrives as one of `net`, as in Node.
  - A restricted program gets only what it could open: a server needs the permission to listen at
    its port. For a connection, that for its own port is enough, or that for the network, since the
    system does not say which side opened it. With a path, those for that path count. Of all others
    a warning tells, and the message comes without.
- `fork` passes on the options before the script (`process.execArgv`), such as `--permission` and
  `--max-heap`, but only if `execPath` is `process.execPath`.
- The channel is always a descriptor of its own, whatever the place of `'ipc'` in `stdio`:
  `NODE_CHANNEL_FD` has its number. If that is wrong in a program that is started (0 to 2, not
  open, no socket, not inherited), it says so on standard error and has no `process.send`.
- Of messages that nobody listens for, 16 MB are kept; then the other end has to wait. What was
  sent and has no room yet is memory of the script.
- What is no JSON (or no value, with `serialization: 'advanced'`), or a message of more than 512 MB, closes the channel, and the `ChildProcess`
  or `process` gets it as the event `error`. In Node that is an uncaught exception, and the
  channel is open but dead.
- A `ChildProcess` with a channel always gets the event `close`. In Node it does not when its
  `disconnect` was called.
- `bmux js FILE` does not stand in for `node`: without Node, starting it is an `ENOENT`, whose
  message says so. In scripts of a `package.json` it does
  ([`bmux js run NAME`](../js-cli/README.md#scripts-of-packagejson)), and there
  `process.execPath` is a link called `node`.
- `process.execPath` runs scripts. For `bmux js` it is a link called `bmuxjs` in bmux's data
  directory, made when a script first asks. If it cannot be made, or others can write to that
  directory (a group with the user's own number does not count), it is `bmux` itself: `spawn`
  and `execFile` still start scripts with it, command lines of a shell need `js` after it.
- `detached` gives a program a group of its own, so that Ctrl-C does not reach it and
  `process.kill(-pid)` ends all of it. Node also gives it a session. Without one it keeps the
  terminal, so closing the terminal can end it.
- What `bmux js` was started to ignore, as SIGINT after `&` in a script of a shell, its
  programs ignore, too. Node lets it reach them.
- The streams of a program are `Socket` objects over pipes that go one way: `stdin` is
  only writable, the others are only readable. Node has pairs of sockets there, which hold
  more, so that a program that does not read is noticed (`write` waits) a little earlier here.
  When a program has closed its `stdin`, `write` returns `false` at once only in Node, and
  `bytesWritten` counts what did not arrive only there.
- The buffers of `spawnSync` count as memory of the script, whatever `maxBuffer` says.
- A time limit of the run ends a program that a `Sync` function waits for. Others go on
  when the script ends, as with Node.
- On Windows, `.bat` and `.cmd` files need `shell: true`, as with Node, and a stream of a
  program that is closed early stays open until the program writes or ends. `argv0` does
  nothing there.

**`crypto`**

- There are hashes, HMAC, random values, `timingSafeEqual`, `pbkdf2`, `hkdf`,
  `scrypt`, ciphers, keys and signatures, and in `webcrypto` `getRandomValues`,
  `randomUUID` and `subtle.digest`. Not there yet: Diffie-Hellman,
  `X509Certificate`, primes and `argon2`.
- Ciphers are AES with 128, 192 and 256 bits in CBC, CTR and GCM. All others, as
  ECB, CCM, XTS and ChaCha20-Poly1305, are an `Unknown cipher`, and
  `getCiphers()` does not have them.
- With GCM, what `update()` of a `Decipheriv` gives is not checked yet, as in
  Node: only `final()` knows whether the bytes are those that were encrypted, and
  throws if they are not or if there was no `setAuthTag()`. Use nothing of them
  before that. With one key and start value it encrypts at most 2^39 - 256 bits,
  as the standard says; more is an error.
- Keys with two halves are RSA (512 to 16384 bits), elliptic curves P-256, P-384
  and P-521, and Ed25519. Those of `rsa-pss`, `secp256k1`, X25519, X448, Ed448,
  DSA and Diffie-Hellman are not read, and no curves that a file describes
  itself. `KeyObject.from()` and `toCryptoKey()` throw, and a copy of a key made by
  `structuredClone` or sent to a worker is an empty object.
- `generateKeyPair` makes RSA keys from 1024 bits on, where Node goes down to 512.
  The random bytes for a pair are a ChaCha20 stream that starts with 32 bytes of
  the system.
- `publicEncrypt` and `privateDecrypt` have OAEP and the padding of PKCS #1 1.5.
  With the latter a text that was not encrypted for the key gives bytes that look
  random and no error, the same ones as in Node. `privateEncrypt`,
  `publicDecrypt` and RSA without a padding are not there: signatures are made
  with `sign` and `verify`.
- A key has to fit together: one whose halves belong to different keys, which Node
  takes in some forms, is an error. An RSA key that is read needs two primes of
  about the same length.
- Encrypted private keys are read in the ways of OpenSSL (AES in CBC and GCM,
  3DES; PBKDF2 and scrypt) and of its older versions (`Proc-Type` in the text:
  AES and 3DES in CBC), and written with AES in CBC.
- What cannot be read as a key is always `ERR_OSSL_UNSUPPORTED`, where Node
  sometimes tells what is wrong in the ASN.1, and there is at most one entry in
  `opensslErrorStack`. A text with all its base64 in one line, or with empty lines
  in it, is read, though Node refuses it. Public points are always written
  uncompressed.
- ECDSA signatures of the same data with the same key are the same each time (RFC
  6979), where those of OpenSSL differ. Ed25519 has no `context`. `sign` and
  `verify` with a callback compute at once and call back later.
- RSA is that of the crate `rsa` from 0.10 on, which is made so that the time of an
  operation tells nothing about the key; what 0.9 did is RUSTSEC-2023-0071.
- The hashes are `md5`, `sha1`, SHA-2, SHA-3, SHAKE, `blake2b512` and
  `blake2s256`, with OpenSSL's other names for them; not `ripemd160`, `sm3` and
  `md5-sha1`. They come from the crates of RustCrypto.
- Random bytes come from the operating system only. When it has none, that is an
  error.
- An error about a password or key says what type it has, but never its value;
  Node shows numbers and the like.
- `pbkdf2`, `hkdf` and `scrypt` with a callback run on other threads and hold at
  most 128 MB together, unless one alone needs more. One that a time limit or
  the user stops is computed to its end if bmux itself goes on.
- `constants` has OpenSSL's numbers, though there is no OpenSSL.

**`fs`**

- Not there yet: `openAsBlob`, nor `readableWebStream` of `FileHandle`.
- Functions with callbacks and promises work on up to four other threads, as in
  Node, so slow disks and pipes do not hold up timers. In a restricted run, what
  names a path is done at once instead, and only its callback comes later:
  otherwise a script could make a link of a directory after the path was checked.
- What unfinished `read` and `write` calls hold outside of the script's memory is
  bounded by 16 MB, or one call that needs more; the rest starts as others finish.
  Writes to pipes and the like have as much again for themselves.
  From a pipe or terminal, one `read` with a callback or promise gives 64 KB at most.
- `close` of a `FileHandle` ends while a stream over it that was finished with
  `autoClose: false` is still there; in Node it then never ends. A `WriteStream`
  to which nothing can be written gives up with another message.
- Writing to standard output or error with `fs.write` is done at once, in line
  with `console`.
- At the end of the program (also `process.exit`), work that was started may go on
  for half a second; Node waits until it is done. After a limit or Ctrl-C, only
  what already runs may.
- `cpSync` does what `cp` does: Node's has other errors, does not replace links
  that are there, and copies some links in spite of `dereference`.
- `glob` finds names in another order, asks `exclude` once about each, and throws
  if a restricted run may not look where a pattern leads. `**` and what follows
  something special in a pattern do not go through links, unless `followSymlinks`
  is set; in Node `**/*` goes through one. `?` stands for a whole character, also
  for one of two UTF-16 units.
- `opendir` reads a directory when it is opened, and its errors name the path.
- `watch` with `recursive` tells of everything found in a new directory, also if
  the system told it already, and does not tell of links whose targets change. For
  a path that is not there it throws at once. What it tells is up to the system:
  the calls of Linux are used as in Node, on macOS and Windows the `notify` crate.
- `watchFile` looks at the file once before it returns.
- `stat` with `throwIfNoEntry: false` calls back with `null` alone, not also with
  `undefined`. `rm` without a callback throws at once. `readv` reads
  the buffers one after the other, not in one step, and so does `writev` with
  what is more than 512 KB.
- `mkdtemp` with a callback or promise names `XXXXXX` in its errors, as
  `mkdtempSync` does.
- Errors of promises have no lines `at async` in their `stack`, and
  `util.inspect` shows less of a `FileHandle`.
- Errors of `rmSync` look like the others (`EACCES: permission denied, rm 'a'`,
  `errno` -13); Node's have a form of their own.
- `readdirSync` can give names below as `Buffer`s; Node throws a `TypeError`.
- `rmSync` refuses `.`, `..` and `/` with `EINVAL`.
- A file number is only one that this program opened, or 0 to 2: those it was
  started with besides are `EBADF`. Closing 0 to 2 only ends their use by `fs`.
- Reading a pipe or terminal that has nothing yet waits, but Ctrl-C and the time
  limits end it. Opening a named pipe that no other program opened waits in the
  system, where neither ends it; the functions with callbacks at least do not hold
  up the rest.
- `COPYFILE_FICLONE_FORCE` works only on Linux, and `lchmodSync` nowhere.
- On Windows, `dev` and `ino` of `Stats` are 0, `statfsSync` is not there, and a
  junction is made as a link to a directory.

**`module`**

- Compiled code is not kept (`enableCompileCache()` says it is disabled).
- `stripTypeScriptTypes` erases what [`bmux_ts`](../ts/README.md) does. It has the
  errors of Node, but some of their messages are others, decorators are refused in the
  mode `strip`, a `;` may stand where a member of a class was, code in the mode
  `transform` stays on its lines, and there are no source maps.
- **Source maps**: `findSourceMap`, `SourceMap`, and with `--enable-source-maps`,
  `process.setSourceMapsEnabled(true)` or `setSourceMapsSupport` the places and names of the source
  in stacks, for files that are loaded from then on. Maps with sections work too, and `data:` URLs
  that are not in base64, which Node cannot read. Code that no source is named for keeps its own
  place (Node has the end of the map or a file `null`), and so does that of `eval`, whatever
  `generatedCode` says. What an uncaught error prints has no line of the source, as without maps.
  The last entry of a map has a name or a source only if it says so (in Node it may have the one
  before).
- `register` has its hooks in a thread of their own, which needs the permission
  `worker` in a restricted run, and gets those of the script and its bound for memory.
  They see what `import` and `import.meta.resolve` load, after those of `registerHooks`.
  - The thread that imports waits for them, also at `import()`. So a hook must not
    wait for a message from it. If nothing is left that the hook could wait for, the
    import fails (`ERR_LOADER_CHAIN_INCOMPLETE`); in Node it never ends.
  - Modules of hooks are loaded without the hooks before them, and what a CommonJS module
    requires goes past them all.
  - `process.env` there is a copy.
- `registerHooks` works for `require`, `import`, `require.resolve`,
  `import.meta.resolve` and, from `--require` and `--import`, for the program itself.
  - What a hook loads for itself goes past it, to those that do not run just then. In
    Node such a hook calls itself again. Only a module that waits for that hook cannot be
    required in it (`ERR_REQUIRE_CYCLE_MODULE`).
  - A main `.js` file that proves to be an ES module goes through the hooks once, not
    twice. A relative name that the same directory required before goes through them
    again.
  - `format: 'json'` is JSON for `require` as well, whatever the file is called.
  - Sources are text in UTF-8. There are no hooks for WebAssembly and addons, which
    cannot be loaded without them either.
  - `context.conditions` that a hook changes count for `import` as well.
  - Hooks open nothing: in a restricted run, what they name is read with the permissions
    of the script, and what they give as source has these, too.
  - With `--watch`, files that the default steps read are watched, but not those that a
    hook reads itself.
  - Nothing is asked for modules, and nothing kept, while there are no hooks.

**`os`**

- `cpus()` has times only on Linux.

**`process`**

- It gets most of its properties when a script first asks for one that is not
  there yet, so `Object.keys(process)` is short before that. What
  finds them is one more object in its chain of prototypes.
- Its events are `exit`, `beforeExit`, `uncaughtException`,
  `uncaughtExceptionMonitor`, `unhandledRejection`, `warning` and signals.
- Ctrl-C while the script computes calls its listeners later, as in Node. If they
  still wait 2 seconds after the first, the next one ends the program; with Node,
  only `SIGKILL` does. A script that waits for a program in `execSync` and
  the like is not ended.
- A signal that comes just before the program has nothing left to do can still call its
  listeners; Node ends then. The end of the last program that the script waits for
  can end it before its listeners for `SIGCHLD` are called.
- Signals of one kind that come within less than a few milliseconds can count as one.
- Listeners for `SIGSEGV`, `SIGFPE` and `SIGILL` are kept but never called.
- Signals that are ignored when the program starts, such as `SIGHUP` with `nohup`
  or `SIGINT` with `&` in a shell script, stay ignored until the script listens for
  them, in the programs that it starts too. Node takes them again.
- At the prompt, Ctrl-C clears what is typed or stops what runs, and calls no
  listener.
- After `uncaughtException`, the ticks and microtasks that are left run before
  the next timer (in Node, some come after it).
- `binding`, which Node calls outdated, gives `constants` and `tty_wrap` only.
- `stdout` and `stderr` write at once, to pipes too, and end the program when
  nobody reads `stdout` any longer, as `SIGPIPE` does others. Both get most
  properties when a script first asks for one that is not there yet.
- `stdout` and `stderr` are accessors, as in Node, once it has its other properties; before that
  they are data properties.
- `stdin` is a `Readable` for files and pipes alike, not a `Socket`. While one
  waits for input, the program can take 50 ms longer to end. On Windows, what is
  typed after `pause()` or `unref()` can be lost.
- `cpuUsage()` counts all time as `user`.
- What differs in `permission` is [below](#access).

**`fetch`**

- It asks HTTP/1.1 servers over [`switchy_http`](https://github.com/MoosicBox/MoosicBox);
  one thread works for all requests, and at most four more look up names. Whether
  a program may use the network is asked before each request and each redirect.
- `statusText` is the usual text for the status, not what the server sent. Header
  values with characters outside of ASCII are sent as UTF-8.
- A body that is a stream is read completely before the request is sent.
- `br`, `gzip` and `deflate` are unpacked piece by piece, as the program reads.
  Packed data that ends too early is an error. `zstd` is neither asked for nor unpacked.
- A server has 10 seconds to accept the connection, 5 minutes for the headers and
  as much between two pieces of the body. Headers may have 64 KiB together.
- Proxies count as in Node: only with `NODE_USE_ENV_PROXY=1`, and only as it is
  at the first request.
- Cookies and responses are not kept.
- Redirects stay within `http:` and `https:`, at most 20, also from `https:` to `http:`
  as in Node. To another origin, `Authorization`, `Proxy-Authorization`, `Cookie` and
  `Host` are not sent on.
- Certificates are checked against those of the system; on Linux `SSL_CERT_FILE` and
  `SSL_CERT_DIR` name others, and `NODE_EXTRA_CA_CERTS` more. Without any, only
  `https:` fails. A server that is not trusted gives the codes of Node, such as
  `DEPTH_ZERO_SELF_SIGNED_CERT`.
- `dispatcher` and `EventSource` are not there.

**`WebSocket`**

It connects as `fetch` does: the same permission, proxies, certificates and time to connect.

- Messages are not compressed, and the server is not asked for it.
- Of the option `headers`, those that start with `Sec-WebSocket-`, `Content-Length` and
  `Transfer-Encoding` are not sent.
- Events of the type `error` say in `error` and `message` what is wrong. In Node both are empty.
- A message may have 128 MiB, or as much as the memory of the script if that is less. A longer one
  ends the connection with the code 1009 for the server.
- The next message is read when the listeners of the last have run. What `send` was given waits
  in the script's memory; `bufferedAmount` says how much.
- A server has 30 seconds to answer a close; after that the event `close` has the code 1006. Node
  waits forever.
- `code` of a `CloseEvent` is a number from 0 to 65535.

**`readline`**

- Private methods of Node's have names with `_` here (`_ttyWrite`, `_refreshLine`), for both
  `Interface`s, and not also symbols. There is no `historyManager`.
- A wrong `escapeCodeTimeout` is named in the error, where Node names the default.
- After Ctrl-Z and `fg`, lines come again when `prompt` or `resume` is called, as in Node.

**`stream`**

- Web streams follow the standard where Node differs: `CompressionStream` refuses
  chunks that are no bytes, for one. They cannot be transferred.
- `_readableState` and `_writableState` have the names Node's have, but as plain
  properties, so `inspect` shows more of them.

**`net`**

- A server without a host serves on all addresses, as in Node: other computers
  can reach it. That holds for `http`, too. Name `127.0.0.1` or `localhost` if they should not.
- There are no file
  descriptors, no `localAddress`, `localPort`, `onread` or `reusePort`, no
  `BlockList` and no `SocketAddress`. Each of these throws.
- Sockets with a path are files on Unix (and `\0name` on Linux) and named pipes on Windows. A
  server that closes removes its file only if that is still the one it made. Relative
  paths go from the script's working directory; only outside of Linux does the whole path need to fit
  in the 104 bytes that a socket's path may have.
- Named pipes are for the user who runs the script alone (`readableAll` and `writableAll` throw
  there), and those of other computers cannot be opened. As in Node, a pipe has no two sides: after
  `end`, it closes as soon as nothing came for 50 ms.
- `ref` and `unref` of a socket count for reading. What is being sent is sent
  before the program ends.
- A server takes 128 connections before the script hears of them; more wait in the
  system's queue. If the system has no file handles left, it tries again every
  tenth of a second, without an error.
- The bytes that wait to be sent count as memory of the script.
- `timeout` comes, too, while a long write goes on.

**`http`**

- `setGlobalProxyFromEnv` and proxies of an `Agent` are missing.
- A connection reads and checks requests on another thread, with the
  [`switchy_http_wire`](https://github.com/MoosicBox/MoosicBox) crate. The script
  hears of a request when its head is complete, and of the next one on that
  connection when the answer before it is complete.
- `req.socket` is a `Socket` that is made when it is asked for. Its addresses,
  `setTimeout`, `write`, `end` and `destroy` work, and it closes with the
  connection, but it reads nothing. `setNoDelay` and `setKeepAlive` change nothing;
  answers are never delayed. It is an ordinary socket from the events `upgrade` and
  `connect` on, and from the start if a listener of `connection` listens to its `data` at
  once, or if the server's own listener of `connection` was removed.
- `server.emit('connection', socket)` serves any stream with two sides, such as a socket that
  came from another program, and what `socket.emit('data', bytes)` tells is read, too. Such
  connections have all limits of others: times, sizes, and `maxConnections`, for which they
  count, though not for `getConnections`. In Node those of a server that does not listen
  may take any time. `closeIdleConnections` and `closeAllConnections` close them, too;
  `close` only does if the server listened. Bytes that were put back with `unshift` are read
  first; Node reads them after later ones. This is what packages for sticky sessions do, but
  it was not tried with a real one.
- A request with a body is never an `upgrade`, but an ordinary request.
- What is not HTTP is a `clientError`, or without a listener the answer Node gives.
  The `HPE_` codes tell the same kinds of errors, but `bytesParsed` is 0, there is
  no `rawPacket`, and a second `Content-Length` or one after `Transfer-Encoding`
  can have another code.
- Refused where Node is lenient: requests without a version (HTTP/0.9), more than
  one `Host`, more than 2,000 fields (Node leaves the rest out; `maxHeadersCount`
  does nothing), encodings other than `chunked`, bare line feeds, and trailers or
  chunk extensions that are too long. `insecureHTTPParser` does nothing.
- `headersTimeout`, `requestTimeout` and `keepAliveTimeout` are kept to exactly, so
  `connectionsCheckingInterval` does nothing. Changes count for connections that
  come after them.
- Clients refuse what servers refuse, too: an answer with both `Content-Length` and
  `Transfer-Encoding`, for one. If anything comes over a free connection of an
  `Agent`, it closes, so that it never counts as the next answer.
- A server that is closing ends each connection with its last answer, and not only
  when nothing was asked for a while.
- A server has at most half as many connections as the system allows open files.
- The rest of a body that nobody reads is taken up to 64 KiB; after more, the
  connection closes with the answer.

**`https`**

- What is said of `http` and `tls` counts here, too.
- A connection is handshaken with on another thread. The script hears of it once that is
  done: `connection` comes with `secureConnection`, and with the same `TLSSocket`.
  The socket of a `tlsClientError` is closed already.
- A session is never resumed, so `maxCachedSessions` does nothing.

**`timers`**

- Timers show themselves without the lists Node keeps them in.

**`tls`**

- [`rustls`](https://github.com/rustls/rustls) does the cryptography. It knows TLS 1.2 and
  1.3, AES-GCM and ChaCha20-Poly1305, always with a new key for each connection.
- Certificates and keys are PEM. A key that is encrypted (`passphrase`) and `pfx` are
  refused, and so are `ciphers`, `crl`, `dhparam`, `ecdhCurve`, `sigalgs`,
  `secureOptions`, `secureProtocol`, `pskCallback`, `ALPNCallback` and `enableTrace`:
  each throws, so that nobody believes in a setting that does nothing.
  `honorCipherOrder`, `sessionIdContext`, `ticketKeys` and `sessionTimeout` do nothing.
- Without `ca`, a client trusts whom the system trusts, not a list of its own as Node does;
  `rootCertificates` is empty. The certificates in the file that the variable
  `NODE_EXTRA_CA_CERTS` of the process names are trusted besides, by `fetch`, too.
  `NODE_TLS_REJECT_UNAUTHORIZED` does nothing:
  only the script can say `rejectUnauthorized: false`, for one connection.
- A certificate in `ca` that may sign others counts also if another one signed it. A
  certificate for a server needs its name among the alternative names; the `CN` alone is
  not enough. If more than one thing is wrong, another code than Node's can come. On
  Windows and macOS, a `checkServerIdentity` of the script does not make a name good that
  the system refuses.
- Without `ca`, a server that asks for certificates of clients (`requestCert`) trusts none.
- A client whose certificate is refused is told so. Its server hears that, and not only
  that the connection ended.
- A server closes the connection of a client that is not done after `handshakeTimeout`, once
  `tlsClientError` told of it. Node leaves that to the script.
- `checkServerIdentity` accepts an IPv6 address that the certificate names. Node 24.18 says
  that there is no name in it.
- `getPeerCertificate` tells nothing of the key, and has no `infoAccess` and no
  `ext_key_usage`. `issuerCertificate` is there for what the other side sent.
- There is no resumption of sessions, no renegotiation, and no `exportKeyingMaterial`,
  `getFinished`, `getEphemeralKeyInfo`, `getX509Certificate`, `setKeyCert` or
  `getTicketKeys`. Each of these throws. `getSession` gives `undefined`.

**`tty`**

- `ReadStream` is a `Readable` and `WriteStream` a `Writable`, neither a `Socket`.
- `columns` and `rows` are the size at the moment they are read. `resize` comes up
  to a quarter of a second late, as the size is looked at that often, and only
  while somebody listens.
- `getColorDepth` does not warn when `FORCE_COLOR` overrules `NO_COLOR`, and on
  Windows takes every console for one of today's.
- `setRawMode` ends with the program, also when SIGINT, SIGTERM, SIGHUP or SIGQUIT
  ends that; Node sees to the first two only. On Windows, keys that are no letters
  give nothing.

**`url`**

- `parse` does not refuse host names whose `xn--` labels are none.

**`util`**

- Colors of `inspect` do not follow changes of `inspect.styles`.
- What `parseEnv` reads after `NAME=` is empty, not the next line.

**`vm`**

`vm` is no protection against hostile code, in Node as here: what a context gets from outside leads
out of it, to everything the program may do. To hold a script back, restrict the whole run
([Access](#access)).

- The engine's [README](../js/README.md) says how contexts themselves differ from Node's.
- `import()` with `USE_MAIN_CONTEXT_DEFAULT_LOADER` works in scripts of the program's own globals. In
  other contexts it is refused like one without `importModuleDynamically`.
- There is no `microtaskMode` and no `measureMemory`: both say so. Microtasks of a context run with
  those of the program.
- Compiled code is not given away or taken: `createCachedData` returns an empty `Buffer`,
  `cachedData` is always rejected (`cachedDataRejected`), and `cachedDataProduced` is false.
- The stack of a syntax error begins with the line it is in, as in Node; that of an error when the
  script runs does not. Messages of syntax errors are the engine's own.
- `breakOnSigint` changes nothing: Ctrl-C ends the program.
- `filename` names the script, whatever its `//# sourceURL` says.
- `compileFunction` refuses two parameters of the same name.
- `Module`, `SourceTextModule` and `SyntheticModule` are only there with Node's option
  `--experimental-vm-modules` (`HostOptions::vm_modules`), which also makes
  `importModuleDynamically` work as a function. They say nothing about being experimental.
  - `createCachedData` returns an empty `Buffer`, and `cachedData` is ignored.
  - `evaluate()` again after a timeout gives a rejected promise, and `error` is that error. In Node
    the promise never ends.
  - The steps of a synthetic module have the module as `this`.
  - Modules of a context are freed with it, and those without a context never.
- What `DONT_CONTEXTIFY` makes is never freed. Other contexts are once nothing refers to them.
- Each run of a `Script` has template objects of its own (what a tag gets first), also a second run in
  the same context.

**`zlib`**

- There is DEFLATE (also as gzip, zlib and raw) and Brotli, by the crates
  `zlib-rs` and `brotli`, which are written in Rust. There is no Zstandard: its
  functions and classes are `undefined`, so that programs which look for them see
  that. The `ZSTD_` constants are there.
- What is compressed has other bytes than in Node, but either reads what the
  other wrote. It is about as long, except at `level` 1, where it can be a third
  longer.
- What a compressor or decompressor holds counts as memory of the script, so data
  that unpacks to more than the script may use ends it, unless
  `maxOutputLength` is less: then that is the error it is in Node.
- Of the functions with callbacks, four work at a time; the rest waits. `this` is
  not set in the callbacks.
- After `params`, a stream that has begun compresses with the default strategy,
  whichever it was given; the level is the new one.
- `BROTLI_PARAM_NPOSTFIX` and `BROTLI_PARAM_NDIRECT` do nothing.
- Streams have no `_outBuffer`, and `_handle` has only `close`, `reset` and `params`.

### `worker_threads`

Each `Worker` is a thread with a runtime, an event loop and memory of its own. It frees all of
that, its files, sockets and timers before its 'exit' is told.

What differs from Node:

- There is no `Atomics.waitAsync`. A `SharedArrayBuffer` that can grow takes the memory of its
  maximum at once.
- A worker that reaches the bound of its memory ends alone, with `ERR_WORKER_OUT_OF_MEMORY`; Node
  24 can end the whole program then. The bound is `maxOldGenerationSizeMb` and
  `maxYoungGenerationSizeMb` together, but at least 8 MB and never more than that of the thread that
  starts it, which is also the default. The other `resourceLimits` are only told.
- Messages and output that nobody has taken yet may be as large together, for each channel, as the
  memory of who sends. Then that thread ends as if its memory were full. Node has no bound.
- `terminate()` ends what computes and waits, also `spawnSync`, `execSync`, `readSync` and long
  work of `crypto` and `zlib`. What waits in a call of the system that nothing breaks off, such as
  opening a pipe that nobody writes to, ends later, and so does the promise. The end of the program
  waits for its threads 0.2 seconds at most.
- What a thread writes to 1 and 2 with `fs` goes through its parent, too, not only
  `process.stdout`.
- With `SHARE_ENV`, `process.env` of the thread that starts the worker becomes another object: a
  copy of the reference from before does not see the changes.
- `process.chdir` in the main thread changes nothing for threads that run already.
- Of `execArgv`, `--require` and `--import` act; no other option does or is an error. Without
  `execArgv`, the modules that ran before the main script run in the worker, too.
- The number of an open file is only one for the thread that opened it, but for 0, 1 and 2. In
  others it is `EBADF`.
- `KeyObject`s and `CryptoKey`s cannot be sent.
- `structuredClone` does not mind what was marked with `markAsUncloneable` or
  `markAsUntransferable`.
- `postMessageToThread`, `moveMessagePortToContext`, `locks` and what profiles or measures a worker
  throw `ERR_METHOD_NOT_IMPLEMENTED`.

What belongs to the whole process: signals come to the main thread only, and `chdir`, `abort`,
`umask` with a mask and the functions that change the user throw in a worker, as in Node. The
exit code, `process.title`, the console with its counters, and warnings are those of each thread. A
terminal that a worker set to raw mode is put right when the worker ends.

### Modules that cannot act yet

These have the names of Node's, their constants, and classes that programs can
extend. What would really act, also most classes when an object is made, throws
`ERR_METHOD_NOT_IMPLEMENTED` and names the function. This works:

- **`http2`**: `constants` and `getDefaultSettings`.
- **`perf_hooks`**: `performance` with marks, measures, `timerify` and `PerformanceObserver`s of the
  three. Nothing else is recorded, and `supportedEntryTypes` says so. `nodeTiming` has no
  `uvMetricsInfo`, and its `nodeStart`, `v8Start` and `environment` are 0. `eventLoopUtilization`,
  `monitorEventLoopDelay` and `createHistogram` work, but a histogram cannot be sent to another
  thread.
- **`wasi`**: its class. No module can be started.
- **`node:sqlite`** is the one module that is not there (`ERR_UNKNOWN_BUILTIN_MODULE`): programs that
  can do without it try to load it, and take a package such as `better-sqlite3` if that fails.
- **`inspector`**: `url()` is `undefined`, since no debugger can come. What is told to one
  (`inspector.console`, `Network`) goes nowhere, as in Node when none is there. `open` throws. Of
  what a `Session` can `post` there is only `Profiler.enable`, `disable`, `startPreciseCoverage`,
  `takePreciseCoverage` and `stopPreciseCoverage`, for scripts in files that are compiled after the
  start; the rest is answered as a command that does not exist.
- **`repl`**: `writer`, `isValidSyntax` and `Recoverable`. `start` throws.
- **`trace_events`**: no category is enabled, and none can be.
- **`node:sea`**: `isSea()` is `false`, and there are no assets.
- **Old names** (`_stream_readable`, `_http_agent`, `_tls_wrap` and others) give the parts of
  `stream`, `http` and `tls` that programs used under them. Node's own helpers beside these throw.
- **`v8`**: `takeCoverage` and `stopCoverage`, and `NODE_V8_COVERAGE=DIRECTORY`: the same files as
  Node writes, for `c8` and others, also of workers and of programs that a script starts. Only
  scripts in files are in there, those of TypeScript and JSX with the places of the source, and the
  source maps that files have. Node counts a line that it adds to TypeScript, so there the whole of
  a file is longer than here. A restricted run needs to be allowed to write there, or it does not
  begin. `serialize`, `deserialize` and their four classes, with the same bytes as Node, but for
  what these tell of how V8 keeps a value (an array that had holes once, a whole number where others
  have a fraction). No depth is too much for them, `structuredClone` or messages;
  `startupSnapshot.isBuildingSnapshot`, and `getHeapStatistics` with what scripts hold and may hold
  (`total_heap_size`, `total_physical_size`, `total_available_size`, `used_heap_size` and
  `heap_size_limit`). Its other numbers are not known and 0.

### Domains and measurements

- **`domain`** works, through timers, promises, files, sockets and emitters. Two things differ: timers
  have no `domain` property, and a domain also gets errors of `queueMicrotask`.
- **`process.resourceUsage`**, `cpuUsage` and `threadCpuUsage` give what the system counts. On macOS
  the time of a thread in the system is part of `user`.
- **`process.report`**: `getReport` and `writeReport` tell of the program, the machine, the stack,
  the heap and what was used. There is no `nativeStack`, `workers`, `userLimits` or
  `uvthreadResourceUsage`, and `sharedObjects` only on Linux. Reports are written by themselves with
  `reportOnSignal` and `reportOnUncaughtException` (that one before the error is told), but not with
  options as `--report-on-signal`; turning on `reportOnFatalError` throws. In a restricted run a
  report has no variables of the environment, addresses only with `network`, and shared libraries
  only if everything may be read.

## Access

A script may reach whatever the person who runs it may, as with Node. That
includes the packages it loads: they can read every file of that person and
every environment variable, which often hold passwords and keys, and send them
away with `fetch`.

`HostOptions::access` restricts a run (`Access::Restricted`): then it reaches
only what `Permissions` lists. [`bmux js`](../js-cli/README.md#access) has
options and settings for it. The names and errors are those of Node's permission
model.

| Permission      | Needed for                                                                                                                           |
| --------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| `read`          | `require`, `import`, `process.loadEnvFile`, `process.chdir`, what `fs` reads                                                         |
| `write`         | what `fs` changes                                                                                                                    |
| `network`       | `fetch`, `WebSocket`, connections of `net` and `http`, sending with `dgram`, asking for names (`localhost` is free for `dns.lookup`) |
| `listen`        | servers of `net` and `http`, `bind` of `dgram`: each port, or all                                                                    |
| `child_process` | programs of `child_process`, `process.kill` of others, `os.setPriority`                                                              |
| `worker`        | `Worker` of `worker_threads`                                                                                                         |

- **Datagrams** (`dgram`) need `network` to be sent, also as an answer: anybody can write another's address
  on what they send. `bind` needs `listen` for its port, and for all ports if the system picks it.
  A script that only sends needs no `listen`, but its socket then hears only the last 1024 addresses
  (with their ports) that it sent to. What others send is dropped unseen, also the answers of
  one that is no longer among the 1024, and those to a question to a group or a whole network, which come from
  other addresses: so mDNS needs `listen`. Joining a group needs `network`, and `listen` for the port of
  the socket.
- **A socket with a path** (`net`, `socketPath` of `http`) needs `network`, and `read` and `write`
  for that path: whoever speaks with a server can have it do things. None of the three opens it alone.
  With `network` and all files, a script does reach every server of the machine that the person may,
  such as Docker's (`/var/run/docker.sock`), which can do anything. To serve at a path needs
  `listen` for all ports, and `write` for the path. What is no file (named pipes of Windows, `\0name` of
  Linux) is in no directory, so it needs `read` and `write` of everything.
- Such a path counts where it leads, too, and somebody who puts a link there right after the check
  gains nothing: on Linux, what was checked is opened first, and that is connected to. Elsewhere it is
  looked at again after connecting, and the connection closed before anything is sent if it is
  another. What is left there: whoever changes a path there and back in that time can have a script
  connect to a socket outside, or leave the file of a server there.
- `child_process` opens everything to the programs that are started: nothing restricts
  them, and a script can have them do what it may not. `child_process` warns of it when it is
  loaded.
- A started `bmux js` or Node is restricted as the script is. As in Node, `NODE_OPTIONS` in its
  environment says so, unless that or the arguments have a `--permission` already. Paths there are
  absolute. What Node 24 does not know (`--allow-net`, `--allow-listen`) is in `BMUX_JS_OPTIONS`.
- A worker may do what the thread that starts it may, nothing more: its file has to be open, and
  `env` and `execArgv` change nothing.
- What is refused throws `ERR_ACCESS_DENIED`, with `permission` and `resource`
  as in Node, and a message that names the option and the setting that open it:
  for modules the project or package, not each file. It does not tell where a
  link leads or what is in a closed directory.
- The program's own file can always be read. Its `package.json` counts for what
  kind of module it is and where its names lead, but scripts cannot read it.
- A path counts where it leads: a link in an open directory to a file outside
  is refused, and what is then read is the path that was checked. What acts on a
  link itself (`lstat`, `readlink`, `unlink`, `rm`, `rename`) goes by the place of
  the link. A script may make links to anywhere, but not use them to get there.
- Hard links to a file cannot be told from the file: one that is in an open
  directory opens it. So making one needs both permissions for the file.
- On Windows, paths with a name that not every kind of path takes for the same
  file are refused: `nul`, `a:b`, `in/../out` after `\\?\`, and every name with a
  point or blank at its end (`a.`, but not `.` and `..`).
  A drive's share (`\\localhost\C$`) is another place than the drive.
- `process.permission.has(scope, reference)` answers as Node's; without a
  restriction there is no `process.permission`.

**A restricted run still sees all of `process.env`**, what `os` tells about the
machine and the user, and its own arguments and input. Start it with a clean
environment (`env -i`) if it must not.

This limits what scripts ask for. It is no sandbox: it does not protect against
a flaw in the engine, and not against another process that changes a link
between the check and the use. Run code you do not trust in a container or a
virtual machine as well.

What differs from Node:

- `process.kill` and `os.setPriority` need a permission.
- `fs.symlinkSync` needs `write` for the link only, Node both for everything.
- `fs.fchmodSync`, `fchownSync` and `futimesSync` need `write` for the file; Node
  refuses the first two always.
- `fs.accessSync` with `W_OK` needs `write` too.
- A module that may not be read is `ERR_ACCESS_DENIED` also when `require` looks
  for it as a package of the program's project; a package that is found nowhere
  stays `MODULE_NOT_FOUND`, and the message says which directories were left
  out.
- The errors of `import` have a `code` but no `permission` and `resource`.
- In `process.permission.has`, a relative path starts from the working
  directory; Node says `false`. There are scopes `net` and `listen`, which is
  whether every port is open.

## TypeScript

The types of `.ts`, `.mts` and `.cts` files are erased, not checked:
[`bmux_ts`](../ts/README.md) describes what it reads, what it turns into code
(enums, namespaces, parameter properties, decorators).
Imported names that only types use are dropped. Of `tsconfig.json`, only the
settings for JSX and decorators count, and only for files that have them.

Lines and columns in errors and stack traces are those of the source.

Code from the command line and inputs of a prompt are read as TypeScript when
they are not JavaScript. So `a<b>(c)` is two comparisons there, but a call in a
`.ts` file.

Imports name files as in Node, with their extension. When there is no such file,
TypeScript, the command line and prompts also find what bundlers and compilers
mean:

| Import             | Finds                                                      |
| ------------------ | ---------------------------------------------------------- |
| `./a.js`           | `./a.ts` or `./a.tsx`                                      |
| `./a.mjs`, `a.jsx` | `./a.mts`, `./a.tsx`                                       |
| `./a`              | `./a.ts`, `.tsx`, `.js` or `.jsx`, or such a `./a/index.*` |

JavaScript files have to name files as they are, except `.jsx` files. As in
Node, packages cannot
have TypeScript files; those of a workspace, which `node_modules` only links to,
can.

### Decorators

A `.ts` or `.tsx` file with decorators gets what the nearest `tsconfig.json` or
`jsconfig.json` says about classes, with what that `extends`, as TypeScript 5
reads it:

- `experimentalDecorators` for the legacy ones, and `emitDecoratorMetadata` for
  types in their metadata (which `strict` and `strictNullChecks` change). Otherwise
  decorators are those of JavaScript.
- `useDefineForClassFields`. Without it, fields are defined if `target` is `es2022`
  or later, and set if it is older or missing, unless `module` is `node16`,
  `node18`, `node20` or `nodenext`. Packages like mobx, lit and typeorm need fields
  that are set with legacy decorators.

What is said below of these files for JSX goes for this too. All classes of the
file get what they say. In files without decorators the settings
are not read, and fields are always defined, as Node does. So they are for files
with decorators when there is no `tsconfig.json`, in code from the command line,
and in prompts; those have the decorators of JavaScript.

Nothing adds `Symbol.metadata` or `Reflect.metadata`: import a package that
does,
like `reflect-metadata`, first. [`bmux_ts`](../ts/README.md) says what differs from
TypeScript, and what the metadata of types can know.

In `.js` and `.jsx` files decorators are an error, as in Node.

### JSX

`.tsx` files are TypeScript with JSX, `.jsx` files JavaScript with it. What the
elements call says the nearest `tsconfig.json` or `jsconfig.json`, with what it
`extends`:

- `jsx`: `react` calls `React.createElement`, `react-jsx` and `react-jsxdev`
  import `react/jsx-runtime` and `react/jsx-dev-runtime`. `preserve` and
  `react-native` leave JSX to another program, so they are errors.
- `jsxFactory`, `jsxFragmentFactory` and `jsxImportSource`.

Comments at the start of a file go before that: `/** @jsxImportSource preact
*/`,
`@jsxRuntime`, `@jsx` and `@jsxFrag`. Where nothing says it, elements call
`React.createElement`, as with esbuild, tsx and Deno, and `React` has to be
imported.

`references` and `include` of a `tsconfig.json` are not followed. A restricted
program gets the settings of its own project without more permissions, but a
file
they extend has to be readable. Packages can have `.jsx` files, for which no
settings count.

JSX in `.js` files, on the command line and in prompts is an error.

## Prompts

`Host::run_input` runs the inputs of an interactive prompt one after the other:
they share their declarations, may await, print their value, and report errors
without ending the program. `Host::is_unfinished` tells when an input needs
another line, `Host::next_due` and `Host::run_due` run timers in between, and
`Host::interrupt_handle` stops what runs. `Host::complete` says how the name
before the cursor can go on, without calling a getter or a trap of a proxy; for
the globals that the host makes when they are first used, call
`Host::open_prompt` before any script runs.

## Inspecting values

`inspect` writes a value the way Node's `util.inspect` does, with its options:
its rules for lines, columns, references and errors follow Node's
`lib/internal/util/inspect.js` (MIT licensed, © Node.js contributors). It
differs where a script could reach the terminal: names, symbols, regular
expressions, tags and stack traces have their control characters escaped too,
not only strings. (`console.log` of a plain string prints it as it is, as Node
does.) Proxies are shown as their target without running a trap. Objects with a
method `Symbol.for('nodejs.util.inspect.custom')` show themselves.

## Tests

`tests/corpus/` holds scripts and modules whose recorded output (`NAME.out`) is
Node's (v24.18), so changes are held to it; the tests do not need Node. After
adding one, record it with

```sh
cd packages/js-host/tests/corpus
TZ=UTC NODE_NO_WARNINGS=1 node --experimental-transform-types NAME one 'two three' > NAME.out
```

`BMUX_JS_GC_STRESS=1024` makes these tests collect after every so many bytes,
which turns a value the host forgot to root into a failure (skip `limits_end`,
which fills a heap; `--release` keeps it to seconds).

`tests/golden/` holds what is meant to differ from Node: escaping and stack
traces, recorded from this host.

What scripts may do on the machine goes through `Machine` (`src/machine.rs`),
the only holder of the `System`: `clippy.toml` refuses the functions of `std`
that would go around it, and a test calls each of its methods with everything
closed.

## Notices

Parts of `src/builtins/` and of `inspect` follow the source of Node.js:
`licenses/NODE_LICENSE`.
