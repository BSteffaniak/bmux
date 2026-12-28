// What a program gives an error as its stack: it is not listed.
const told = (error, stack) => { error.stack = stack; console.log(Object.keys(error), error.stack, JSON.stringify(error), { ...error }); };
told(new Error("a"), "text");
told(new TypeError("a"), 5);
told(new Error("a"), undefined);
const read = new Error("a");
read.stack;
told(read, "after reading");
class Own extends Error { constructor() { super("own"); this.stack = "from the constructor"; this.code = "OWN"; } }
console.log(Object.keys(new Own()), new Own().stack);
told(Object.assign(new Error("a"), { code: 1 }), "with a code");
for (const key in Object.assign(new Error("a"), { stack: "x", more: 1 })) console.log(key);
console.log(require("util").isDeepStrictEqual(Object.assign(new Error("a"), { stack: "1" }), Object.assign(new Error("a"), { stack: "2" })));
