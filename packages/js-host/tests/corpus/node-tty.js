// `tty` without a terminal, and the standard streams of `process`.
const tty = require("tty");
const { inspect } = require("util");
const { Readable, Writable } = require("stream");

const attempt = (name, act) => {
  try { console.log(name, act()); } catch (error) { console.log(name, error.name, error.code, error.message, inspect(error.info)); }
};
attempt("names", () => Object.keys(tty));
attempt("isatty", () => [-1, 1.5, "1", undefined, 99, 2 ** 40].map((fd) => tty.isatty(fd)));
attempt("lengths", () => [tty.isatty.length, tty.ReadStream.length, tty.WriteStream.length]);
for (const Class of [tty.ReadStream, tty.WriteStream]) {
  for (const fd of [-1, "a", 1.5, undefined]) attempt(Class.name, () => new Class(fd));
}
const none = require("fs").openSync(require("os").devNull);
attempt("no terminal", () => new tty.ReadStream(none));
attempt("no terminal", () => tty.WriteStream(none));

const screen = { write(text, callback) { console.log(JSON.stringify(text), typeof callback); return "written"; } };
const { prototype } = tty.WriteStream;
attempt("prototype", () => [prototype.isTTY, ...["getColorDepth", "hasColors", "_refreshSize", "cursorTo", "moveCursor", "clearLine", "clearScreenDown", "getWindowSize"].map((name) => prototype[name].length)]);
const callback = () => {};
for (const [name, ...args] of [
  ["cursorTo", 1, 2], ["cursorTo", 1], ["cursorTo", 1, callback], ["cursorTo", 1, 2, callback], ["cursorTo", NaN], ["cursorTo", 1, NaN], ["cursorTo", "a"], ["cursorTo", "a", 1], ["cursorTo", 1, 1, 1],
  ["moveCursor", 1, -2], ["moveCursor", 0, 0], ["moveCursor", -1, 2, callback], ["moveCursor", 1, 1, 1],
  ["clearLine", -1], ["clearLine", 0], ["clearLine", 1], ["clearLine", 1, 1], ["clearScreenDown"], ["clearScreenDown", callback], ["clearScreenDown", 1],
]) attempt(name, () => prototype[name].apply(screen, args));
attempt("size", () => prototype.getWindowSize.call({ columns: 1, rows: 2 }));
for (const args of [[300], [256], [1], ["x"], [16, { TERM: "xterm" }], [17, { TERM: "xterm" }], [{ TERM: "xterm" }], [{ TERM: "dumb" }], [undefined, { TERM: "xterm" }]]) {
  attempt("hasColors", () => prototype.hasColors.apply({ getColorDepth: (env) => (env ? prototype.getColorDepth(env) : 8) }, args));
}
const environments = [{},{FORCE_COLOR:''},{FORCE_COLOR:'0'},{FORCE_COLOR:'1'},{FORCE_COLOR:'2'},{FORCE_COLOR:'3'},{FORCE_COLOR:'true'},{FORCE_COLOR:'x'},{FORCE_COLOR:'false'},{NO_COLOR:'1',TERM:'xterm'},{NO_COLOR:'',TERM:'xterm'},{NODE_DISABLE_COLORS:'1',TERM:'xterm'},{NODE_DISABLE_COLORS:'',TERM:'xterm'},{TERM:'dumb',COLORTERM:'truecolor'},{TMUX:'1'},{TMUX:''},{TMUX:'1',TERM:'dumb'},{TF_BUILD:'1',AGENT_NAME:'a'},{TF_BUILD:'1'},{CI:'1'},{CI:'',TRAVIS:''},...['APPVEYOR','BUILDKITE','CIRCLECI','DRONE','GITEA_ACTIONS','GITHUB_ACTIONS','GITLAB_CI','TRAVIS'].map(n=>({CI:'1',[n]:'1'})),{CI:'1',CI_NAME:'codeship'},{CI:'1',TERM:'xterm'},{CI:'1',GITHUB_ACTIONS:'1',TRAVIS:'1'},{GITHUB_ACTIONS:'1'},
...['9.0.1','9.1','9.0','9.05','10.0','8.9','10','9','x','9.10.2'].map(v=>({TEAMCITY_VERSION:v})),{TERM_PROGRAM:'iTerm.app'},{TERM_PROGRAM:'iTerm.app',TERM_PROGRAM_VERSION:'2.9'},{TERM_PROGRAM:'iTerm.app',TERM_PROGRAM_VERSION:'3.1'},{TERM_PROGRAM:'iTerm.app',TERM_PROGRAM_VERSION:'10.1'},{TERM_PROGRAM:'HyperTerm'},{TERM_PROGRAM:'MacTerm'},{TERM_PROGRAM:'Apple_Terminal'},{TERM_PROGRAM:'x'},{COLORTERM:'truecolor'},{COLORTERM:'24bit'},{COLORTERM:'yes'},{COLORTERM:'',TERM:'q'},{COLORTERM:'1',TERM:'q'},{COLORTERM:'1',TERM:'xterm-256color'},
...['xterm','XTERM','xterm-256color','xterm-truecolor','xterm-kitty','screen','screen-256color','tmux-256color','tmux','con80x25','con80','conx1','condor','console','cons25','eterm','eterm-color','cygwin','dtterm','gnome','hurd','jfbterm','konsole','kterm','mlterm','mosh','putty','st','st-256color','rxvt','rxvt-unicode','rxvt-unicode-24bit','terminator','alacritty','linux','vt100','vt220','vt52','ansi','myansi','xterm-direct','foot','wezterm','ghostty','xterm-ghostty','a-vt100'].map(TERM=>({TERM}))];
for (const env of environments) console.log(JSON.stringify(env), prototype.getColorDepth.call({}, env));

const { stdout, stdin } = process;
attempt("stdout", () => [stdout.fd, stdout._isStdio, stdout.isTTY, "isTTY" in stdout, stdout.columns, stdout.writable, stdout instanceof Writable, stdout.writableHighWaterMark, stdout.writableLength]);
attempt("the same", () => [stdout === process.stdout, stdin === process.stdin]);
attempt("stdin", () => [stdin.fd, stdin.isTTY, stdin.readable, stdin.readableFlowing, stdin.isRaw, typeof stdin.setRawMode, stdin.isPaused(), stdin instanceof Readable]);
attempt("write", () => [stdout.write("a\n"), stdout.write("YQ==", "base64"), stdout.write(Buffer.from("b\n"), () => console.log("written")), stdout.write(new Uint8Array([99, 10]))]);
for (const args of [[1], [], [null], ["x", "nope"]]) attempt("write", () => stdout.write(...args));

const steps = {
  async cork() {
    stdout.cork();
    stdout.write("one ");
    stdout.write("two ");
    process.stderr.write("");
    stdout.uncork();
    await new Promise((resolve) => { stdout.write("three\n", "utf8", resolve); });
  },
  async piped() {
    const from = Readable.from(["piped ", "in\n"]);
    from.pipe(stdout);
    await new Promise((resolve) => { from.on("end", resolve); });
  },
  // What a program puts in its place gets what the console prints.
  replaced() {
    const { write } = stdout, seen = [];
    stdout.write = (text) => { seen.push(text); return true; };
    console.log("one", { a: 1 });
    console.group();
    console.info("two");
    console.groupEnd();
    process.stdout.write("three");
    stdout.write = () => { throw new Error("lost"); };
    console.log("four");
    stdout.write = function (...args) { return write.apply(this, [`> ${args[0]}`, ...args.slice(1)]); };
    console.log("five");
    stdout.write = write;
    console.log(seen);
  },
  replacedError() {
    const { write } = process.stderr;
    process.stderr.write = (text) => { console.log("error", text); };
    console.error("a %s", "b");
    process.stderr.write = write;
  },
  // Nobody can close it.
  async ended() {
    const heard = [];
    for (const name of ["finish", "close"]) stdout.on(name, () => { heard.push(name); });
    stdout.end("the end\n");
    await new Promise((resolve) => { setTimeout(resolve, 20); });
    console.log("after", heard, stdout.write("more\n"), stdout.destroyed, stdout.writableEnded);
    stdout.destroy();
    console.log("still there");
  },
};
(async () => { for (const step of Object.values(steps)) await step(); })();
