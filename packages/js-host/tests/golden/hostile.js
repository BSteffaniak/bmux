// Whatever a script names or throws, inspecting it sends no control character to the terminal.
const esc = '\x1b]0;title\x07\x9b1m\r';
console.log([esc, esc.repeat(2)], { [esc]: 1, [Symbol(esc)]: 2 }, Symbol(esc));
console.log(new RegExp(esc), { [esc]() {} }, { get [esc]() { return 1; } });
class Evil { static name = esc; get [Symbol.toStringTag]() { return esc; } }
console.log(new Evil(), Evil, Object(esc), Object(Symbol(esc)));
const error = new Error(esc);
error.name = esc;
console.log(error);
error.stack = `${esc}\n    at ${esc}`;
console.log([error], new Map([[esc, esc]]), new Set([esc]));
console.log(new URLSearchParams({ [esc]: esc }));
console.table([{ [esc]: esc }]);
console.table({ [esc]: 1 });
console.log('%O %o', esc, { esc });
const traps = new Proxy({}, new Proxy({}, { get(_, trap) { throw new Error(`trap ${String(trap)} ran`); } }));
console.log(traps, [traps]);
const throwing = { get [Symbol.toStringTag]() { throw new Error('tag'); }, get constructor() { throw new Error('constructor'); }, a: 1 };
console.log(throwing);
const bad = new Error('bad');
for (const name of ['name', 'message', 'stack']) Object.defineProperty(bad, name, { get() { throw 1; } });
console.log(bad);
let deep = null;
for (let i = 0; i < 100000; i++) deep = { deep };
console.dir(deep, { depth: 1 });
let chain = null;
for (let i = 0; i < 5000; i++) chain = Object.create(chain);
console.log(chain);
