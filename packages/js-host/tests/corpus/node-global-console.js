// The global `console` before anything asks for the module.
const names = Object.keys(console);
console.log(names.join());
for (const name of names) {
  const { enumerable, configurable } = Object.getOwnPropertyDescriptor(console, name);
  if (!enumerable || !configurable || typeof console[name] !== "function") console.log("wrong", name);
}
console.log(Object.getOwnPropertyDescriptor(console, "log"), Object.keys({ ...console }).length);
console.log(Object.getOwnPropertyDescriptor(globalThis, "console").enumerable);
console.log(console._stdout === process.stdout, console._stderr === process.stderr, names.includes("_stdout"));

const { Console } = console;
console.log(Console.name, console instanceof Console, {} instanceof Console);
const text = [];
const own = new Console({ write: (one) => text.push(one), removeListener() {}, on() {}, once() {}, listenerCount: () => 0 });
own.log("to %s", "own", { a: 1 });
console.log(text, own instanceof Console);
console.log(console.createTask("x").run(() => 5), console.profile(), console.profileEnd(), console.timeStamp());

const former = globalThis.console;
globalThis.console = { log() {} };
former.log(require("console") === former, require("node:console").Console === Console);
globalThis.console = former;

// What is put there stays.
console.Console = 1;
console.createTask = 2;
console.log(console.Console, console.createTask, Object.keys(console).join() === names.join());

// Colors without a terminal.
for (const name of ["NO_COLOR", "NODE_DISABLE_COLORS", "FORCE_COLOR"]) delete process.env[name];
console.log({ plain: 1 });
for (const wanted of ["", "1", "true", "2", "3", "0", "false", "x"]) {
  process.env.FORCE_COLOR = wanted;
  console.log(wanted, { a: "b" }, [1, null, undefined]);
}
console.log("%o %O %j %d", 1, { b: 2 }, { c: 3 }, 4);
delete process.env.FORCE_COLOR;
process.env.NO_COLOR = "1";
console.log({ plain: 2 });
