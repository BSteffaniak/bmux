// Node's `util`, but for `inspect`.
const util = require("node:util");
const attempt = (f) => {
  try { return f(); } catch (error) { return `${error.name} ${error.code}: ${error.message}`; }
};
const show = (...fs) => { for (const f of fs) console.log(attempt(f)); };

// Text.
console.log(util.format("%s %d %i %f %j %o %O %% %c.", "a", 1.5, 2.7, "3.5", { a: 1 }, [1], { b: { c: {} } }, "css"), util.format("a", "b", 1), util.format(1, "2"));
console.log(util.formatWithOptions({ compact: false }, "%s %O", "x", { a: 1 }));
const plain = { validateStream: false };
const styled = (format, text) => JSON.stringify(util.styleText(format, text, plain));
console.log(styled("red", "a"), styled(["bold", "red"], "a"), styled("red", `a${util.styleText("blue", "b", plain)}c`), styled("#ff8000", "x"), styled("none", "a"));
console.log(styled("bold", `a${util.styleText("dim", "b", plain)}c`), styled("red", `c${util.styleText("green", "q", plain)}`));
show(() => util.styleText("red", 1, plain), () => util.styleText("nope", "a", plain).length);
console.log(JSON.stringify(util.stripVTControlCharacters("\u001b[31ma\u001b]8;;http://x\u0007link\u001b]8;;\u0007\u009b1mb\u001b(Bx")), util.toUSVString("a\ud800b"));
console.log(util.parseEnv("A=1\nexport B = \"x\\ny\" # c\n#z\nC='a b'\nD=a # b\nE=`q\"q`\nF=\nG\nH=\"multi\nline\"\nI=a=b\nM='x\\ny'\r\nN:y"));

// Functions.
function Old() {}
function Parent() {}
Parent.prototype.hello = () => "hello";
util.inherits(Old, Parent);
console.log(new Old().hello(), Old.super_ === Parent, new Old() instanceof Parent);
show(() => util.inherits(Old, null), () => util.inherits(Old, () => {}), () => util.promisify(1), () => util.callbackify(1), () => util.callbackify(async () => {})(1));

const later = function later(a, callback) { setTimeout(() => (a < 0 ? callback(new Error("negative")) : callback(null, a * 2, "more")), 0); };
later.extra = 1;
const promised = util.promisify(later);
console.log(promised.name, promised.length, promised.extra, util.promisify(promised) === promised, util.promisify.custom);
const own = () => {};
own[util.promisify.custom] = async () => "own";

const back = util.callbackify(async function twice(a) { if (a) return a * 2; throw null; });
console.log(back.name, back.length);

(async () => {
  console.log(await promised(4), await util.promisify(own)());
  await promised(-1).catch((error) => console.log(error.message));
  console.log(await util.promisify(setTimeout)(1, "value"), await util.promisify(setImmediate)("now"));
  const stop = new AbortController();
  const waiting = util.promisify(setTimeout)(10_000, "", { signal: stop.signal });
  stop.abort();
  await waiting.catch((error) => console.log(error.name, error.code, error.message));
  back(3, (error, value) => console.log(error, value));
  back(0, (error) => console.log(error.code, error.message, error.reason));
  const signal = AbortSignal.abort();
  console.log(await util.aborted(signal, {}));
})();

// Equality.
const same = (a, b) => util.isDeepStrictEqual(a, b);
const loop = () => { const o = { a: 1 }; o.self = o; return o; };
console.log(same({ a: [1, { b: 2 }] }, { a: [1, { b: 2 }] }), same([1, , 3], [1, undefined, 3]), same(0, -0), same(NaN, NaN), same(loop(), loop()), same(1, "1"));
console.log(same(new Set([{ a: 1 }, 2]), new Set([2, { a: 1 }])), same(new Map([[{ a: 1 }, 1]]), new Map([[{ a: 1 }, 2]])), same(new Date(1), new Date(1)), same(/a/g, /a/));
console.log(same(new Uint8Array([1, 2]), new Uint8Array([1, 2])), same(new Error("a"), new Error("b")), same(Object(1), Object(1)), same([], {}), same(new Old(), {}));

// Kinds of objects.
const samples = {
  args: (function () { return arguments; })(), buffer: new ArrayBuffer(1), shared: new SharedArrayBuffer(1), async: async () => {}, generator: function* () {}, asyncGenerator: async function* () {},
  running: (function* () {})(), big: Object(1n), bool: Object(true), number: Object(1), string: Object("a"), symbol: Object(Symbol()), date: new Date(), map: new Map(), set: new Set(),
  mapIterator: new Map().keys(), setIterator: new Set().values(), error: new TypeError(), fake: Object.create(Error.prototype), promise: Promise.resolve(), proxy: new Proxy({}, {}), regexp: /a/,
  weakMap: new WeakMap(), weakSet: new WeakSet(), view: new DataView(new ArrayBuffer(1)), bytes: new Uint8Array(1), clamped: new Uint8ClampedArray(1), floats: new Float32Array(1), bigs: new BigInt64Array(1), plain: {}, none: null,
};
for (const [name, value] of Object.entries(samples)) console.log(name, Object.keys(util.types).filter((is) => util.types[is](value)).sort().join(" "));
console.log(require("util/types") === util.types, require("sys") === util, util.isArray([]));

// Errors of the system.
console.log(util.getSystemErrorName(-2), util.getSystemErrorMessage(-13), util.getSystemErrorMap().size, util.convertProcessSignalToExitCode("SIGINT"));
show(() => util.getSystemErrorName(5), () => util.getSystemErrorName("x"), () => util.convertProcessSignalToExitCode("x").length);
const failed = util._errnoException(-2, "open", "x");
console.log(failed.message, Object.entries(failed), Object.entries(util._exceptionWithHostPort(-111, "connect", "h", 80, "more")));

// Command lines.
const options = { a: { type: "boolean", short: "a" }, b: { type: "string", short: "b" }, m: { type: "string", multiple: true }, d: { type: "string", default: "x" } };
const parse = (args, more) => show(() => JSON.stringify(util.parseArgs({ args, options, ...more })));
parse(["-ab", "x", "--m=1", "--m", "2"]);
parse(["p"]);
parse(["--z"]);
parse(["-zy"], { allowPositionals: true });
parse(["--a=1"]);
parse(["--b"]);
parse(["-b", "-a"]);
parse(["--b", "--a"]);
parse(["--no-a", "--", "--b"], { allowNegative: true, allowPositionals: true, tokens: true });
parse(["--no-b"], { allowNegative: true });
parse(["-abfoo", "-z1", "--q=1", "--no-a", "--b", "v"], { strict: false, tokens: true });
parse(["-b=1", "-"], { allowPositionals: true, tokens: true });
parse(["--__proto__"], { strict: false });
parse(1);
parse([], { options: { a: { type: "x" } } });
parse([], { options: { a: { type: "string", short: "ab" } } });
parse([], { options: { a: { type: "string", default: 1 } } });
parse([], { options: { a: { type: "string", multiple: true, default: "x" } } });
parse(undefined, { allowPositionals: true });

const log = util.debuglog("never");
log("not shown");
console.log(log.enabled, util.debuglog === util.debug);
