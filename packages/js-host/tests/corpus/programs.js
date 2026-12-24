// Small programs using much of the language.
'use strict';
function* primes() { const found = []; for (let n = 2; ; n++) if (found.every((p) => n % p)) { found.push(n); yield n; } }
const take = (n, it) => { const out = []; for (const v of it) { if (out.length === n) break; out.push(v); } return out; };
console.log(take(15, primes()));
class Tokenizer {
  static #pattern = /\s*(?:(?<number>\d+(?:\.\d+)?)|(?<operator>[-+*\/()]))/y;
  constructor(text) { this.text = text; }
  *[Symbol.iterator]() {
    const pattern = Tokenizer.#pattern; pattern.lastIndex = 0;
    for (let m; pattern.lastIndex < this.text.length && (m = pattern.exec(this.text));) yield { ...m.groups };
  }
}
function evaluate(text) {
  const tokens = [...new Tokenizer(text)]; let at = 0;
  const peek = () => tokens[at]?.operator;
  const atom = () => { const t = tokens[at++]; if (t.number) return +t.number; if (t.operator === '-') return -atom(); const v = sum(); at++; return v; };
  const product = () => { let v = atom(); while (peek() === '*' || peek() === '/') v = tokens[at++].operator === '*' ? v * atom() : v / atom(); return v; };
  const sum = () => { let v = product(); while (peek() === '+' || peek() === '-') v = tokens[at++].operator === '+' ? v + product() : v - product(); return v; };
  return sum();
}
for (const e of ['1 + 2 * 3', '(1 + 2) * -3', '10 / 4 - 1.5']) console.log(e, '=', evaluate(e));
console.log([...new Tokenizer('1+(2)')]);
const people = [{ name: 'Ann', team: 'a', age: 31 }, { name: 'Bob', team: 'b', age: 25 }, { name: 'Cy', team: 'a', age: 42 }];
console.log(Object.groupBy(people, (p) => p.team));
console.log(people.toSorted((x, y) => x.age - y.age).map(({ name, ...rest }) => `${name}: ${JSON.stringify(rest)}`));
const memo = new Map(); const fib = (n) => n < 2n ? n : memo.get(n) ?? (memo.set(n, fib(n - 1n) + fib(n - 2n)), memo.get(n));
console.log(fib(150n), memo.size);
label: for (let i = 0; i < 3; i++) for (let j = 0; j < 3; j++) { if (j === 2) continue label; if (i === 2) break label; console.log(i, j); }
const tag = (s, ...v) => ({ raw: s.raw, v }); console.log(tag`a${1}\n${2}`);
console.log([3, 1, 2].sort(), [..."h\u00e9llo"].reverse().join(''), 'abc'.replace(/(?<=a)b/, (m) => m.toUpperCase()), 'x'.padStart(3, 'ab'));
console.log(JSON.stringify({ a: [1, { b: 2 }], d: new Date(0), u: undefined }, null, 2));
const view = new DataView(new ArrayBuffer(8)); view.setFloat32(0, 1.5); console.log(view.getUint32(0).toString(16));
const wm = new WeakMap(); const key = {}; wm.set(key, 1); console.log(wm.get(key), wm.has({}));
console.log([1, [2, [3, [4]]]].flat(Infinity), Array.from('abc', (c, i) => c + i), 0.1 + 0.2, (25).toString(2), 1e21, 1 / 3);
console.log(new Date(Date.UTC(2024, 1, 29)).toISOString(), new Intl.NumberFormat('en-US').format(1234567.891));
(async () => {
  async function* chunks() { for (const c of ['a', 'b']) { await null; yield c; } }
  for await (const c of chunks()) console.log(c);
  console.log(await Promise.allSettled([Promise.resolve(1), Promise.reject(new TypeError('no').message)]));
  console.log(await Promise.any([Promise.reject(1), 2]), await Promise.race([new Promise((r) => setTimeout(r, 50, 'slow')), 'fast']));
})();
