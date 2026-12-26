// Node's `assert`: what holds, and the messages for what does not.
const assert = require("assert");
const { inspect } = require("util");

const attempt = (name, run) => {
  try { run(); console.log(name, "holds"); } catch (error) {
    console.log(name, error.name, error.code, error.generatedMessage, error.operator);
    console.log(error.message);
  }
};
const eventually = async (name, run) => {
  try { await run(); console.log(name, "holds"); } catch (error) { console.log(name, error.name, error.code, error.message); }
};
const lines = (n, change) => Array.from({ length: n }, (_, i) => (change.includes(i) ? `x${i}` : i));

(async () => {
  console.log("## the module");
  console.log(assert === assert.ok, assert.strict.strict === assert.strict, require("assert/strict") === assert.strict, assert.name, assert.strict.equal === assert.strictEqual);
  console.log(assert.AssertionError.name, Object.keys(assert).sort().join(" "));

  console.log("## truth");
  attempt("ok", () => assert(1));
  attempt("ok", () => assert(0));
  attempt("ok", () => assert.ok(typeof 123 === "string", undefined));
  attempt("ok", () => { assert.ok("a)" === 'b;' || (null), null); });
  attempt("ok", () => assert.equal(1, 1) || assert['ok'](false) || 1);
  attempt("ok", () => assert.strict(false /* ) */ && "\t"));
  attempt("ok", () => assert.ok(
    false,
  ));
  attempt("ok", () => assert.ok());
  attempt("ok", () => assert(false, "words"));
  attempt("ok", () => assert(false, new TypeError("own")));

  console.log("## two values");
  const values = [
    [1, 2], [1, "1"], [NaN, NaN], [0, -0], ["a", "b"], ["hello there", "hello world"], ["ab\ncd", "ab\nce"], [null, undefined], [[1, 2], [1, 2]], [[1, 2, 3], [1, 3]], [{ a: 1 }, { a: 1 }],
    [{ a: 1, b: { c: [1] } }, { a: 1, b: { c: [2] } }], [{ a: 1, b: 2 }, { a: 1 }], [{ a: 1 }, 1], [() => {}, () => {}], [new Map([[1, { a: 1 }]]), new Map([[1, { a: 2 }]])],
    [new Set([1]), new Set([2])], [new Date(0), new Date(1)], [/a/g, /a/i], [new Error("a"), new Error("b")], [Symbol.iterator, 1n], [lines(30, [5]), lines(30, [20])], [lines(60, [1]), lines(60, [2, 50, 59])],
    ["x".repeat(90), "x".repeat(89)], [lines(60, []), lines(60, [])], [[1, 2, 3], { 0: 1 }], [Buffer.from("a"), Buffer.from("b")], [Object.create(null), {}], ["a".repeat(600), 1], [{ a: { b: 1 } }, { a: {} }],
  ];
  for (const [actual, expected] of values) {
    console.log("####", ...[actual, expected].map((value) => inspect(value).split("\n")[0].slice(0, 60)));
    for (const name of ["equal", "notEqual", "deepEqual", "notDeepEqual", "strictEqual", "notStrictEqual", "deepStrictEqual", "notDeepStrictEqual", "partialDeepStrictEqual"]) {
      attempt(name, () => assert[name](actual, expected));
    }
  }
  attempt("message", () => assert.strictEqual(1, 2, "own words"));
  attempt("message", () => assert.equal(1, 2, "own words"));
  attempt("message", () => assert.deepStrictEqual([1], [2], new RangeError("own")));
  attempt("arguments", () => assert.equal(1));

  console.log("## fail");
  attempt("fail", () => assert.fail());
  attempt("fail", () => assert.fail("words"));
  attempt("fail", () => assert.fail(new TypeError("own")));
  attempt("fail", () => assert.fail(1, 2));
  attempt("fail", () => assert.fail(1, 2, undefined, ">"));
  attempt("fail", () => assert.fail(1, 2, "words", ">"));

  console.log("## exceptions");
  const thrower = (error = new TypeError("Wrong value")) => () => { throw error; };
  class Mine extends Error {}
  for (const args of [
    [thrower()], [thrower(), TypeError], [thrower(), RangeError], [thrower(), /value/], [thrower(), /nothing/], [thrower(), { message: "Wrong value" }], [thrower(), { message: /value/, name: "TypeError" }],
    [thrower(), { message: "other", code: 1 }], [thrower(), new TypeError("Wrong value")], [thrower(), new Error("Wrong value")], [thrower(), (e) => e instanceof TypeError], [thrower(), () => false], [thrower(), function named() {}],
    [thrower(), {}], [thrower(), "words"], [thrower(), "Wrong value"], [thrower(), 1], [thrower(), "a", "b"], [thrower(), RangeError, "words"], [thrower(), { name: "x" }, "words"],
    [() => {}], [() => {}, "words"], [() => {}, TypeError], [() => {}, TypeError, "words"], [1], [thrower(1), { a: 1 }], [thrower("x"), "x"], [thrower(1), RangeError], [thrower(new Mine("m")), class Mine extends Error {}],
  ]) attempt("throws", () => assert.throws(...args));
  for (const args of [[() => {}], [thrower()], [thrower(), "words"], [thrower(), TypeError], [thrower(), RangeError], [thrower(), /Wrong/, "words"], [thrower(), {}], [1]]) attempt("doesNotThrow", () => assert.doesNotThrow(...args));
  const no = () => Promise.reject(new Error("no"));
  for (const args of [[no], [no()], [no, /no/], [no, /yes/], [async () => {}], [Promise.resolve(), Error, "words"], [() => 1], [1], [thrower()], [no, "no"], [{ then() {}, catch() {} }.x]]) await eventually("rejects", () => assert.rejects(...args));
  for (const args of [[no], [no()], [async () => {}], [no, TypeError], [no, Error, "words"]]) await eventually("doesNotReject", () => assert.doesNotReject(...args));
  for (const value of [null, undefined, 0, "a", new Error("inner"), new TypeError(), { message: "m" }]) attempt("ifError", () => assert.ifError(value));
  for (const args of [["abc", /b/], ["abc", /x/], [1, /x/], ["abc", "b"], ["abc", /x/, "words"], ["abc", /x/, new Error("own")]]) {
    attempt("match", () => assert.match(...args));
    attempt("doesNotMatch", () => assert.doesNotMatch(...args));
  }

  console.log("## AssertionError");
  const error = new assert.AssertionError({ actual: 1, expected: 2, operator: "strictEqual" });
  console.log(error instanceof Error, Object.keys(error), String(error), error.stack.split("\n")[0], { ...error });
  attempt("options", () => new assert.AssertionError("a"));
  for (const options of [{ message: "m" }, { actual: 1, expected: 2, operator: "is" }, { actual: 1, expected: 2 }]) attempt("new", () => { throw new assert.AssertionError(options); });
  const long = new assert.AssertionError({ actual: "a\n".repeat(20), expected: { a: { b: 1 } }, message: "m", operator: "o" });
  long.stack = "stack";
  console.log(inspect(long));

  console.log("## Assert");
  const full = new assert.Assert({ diff: "full" });
  attempt("full", () => full.deepStrictEqual(lines(60, []), lines(60, [30])));
  attempt("strict", () => full.equal(1, "1"));
  attempt("loose", () => new assert.Assert({ strict: false }).equal(1, "1"));
  class A { a = 1; }
  attempt("prototypes", () => new assert.Assert({ skipPrototype: true }).deepEqual(new A(), { a: 1 }));
  attempt("diff", () => new assert.Assert({ diff: "x" }));
  attempt("call", () => assert.Assert());

  console.log("## CallTracker");
  const tracker = new assert.CallTracker();
  const tracked = tracker.calls(function name(a) { return a; }, 2);
  console.log(tracked(1), tracker.getCalls(tracked).map((call) => call.arguments), tracker.report().map(({ stack, ...rest }) => rest));
  attempt("verify", () => tracker.verify());
  tracked(2);
  attempt("verify", () => tracker.verify());
  attempt("tracked", () => tracker.getCalls(1));
})();
