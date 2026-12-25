// Getters that take away what is being shown, and make garbage so that it is collected.
const churn = () => { let keep = []; for (let i = 0; i < 3000; i++) keep = [keep.length, `x${i}`, {}]; };
const taking = (take) => new (class { get [Symbol.toStringTag]() { take(); churn(); return 'Taking'; } })();
class Tagged { get [Symbol.toStringTag]() { this.take?.(); churn(); return 'T'; } }
const fresh = (i) => ({ id: `value ${i}`, list: [i, `${i}`] });
class TaggedMap extends Map { get [Symbol.toStringTag]() { this.clear(); churn(); return 'M'; } }
console.log(new TaggedMap([[fresh(1), fresh(2)], ['k', fresh(3)]]));
class TaggedSet extends Set { get [Symbol.toStringTag]() { this.clear(); churn(); return 'S'; } }
console.log(new TaggedSet([fresh(1), fresh(2)]));
const holder = { a: taking(() => { holder.b = holder.c = null; }), b: fresh(4), c: 1 };
console.log(holder);
const list = [new Tagged(), fresh(5), fresh(6)];
Object.defineProperty(list[0], 'take', { value: () => { list.length = 0; } });
console.log(list);
const map = new Map([[new Tagged(), fresh(7)], [fresh(8), fresh(9)]]);
Object.defineProperty([...map.keys()][0], 'take', { value: () => map.clear() });
console.table(map);
function Gone() {}
Object.defineProperty(Gone, 'name', { get() { delete Gone.prototype.constructor; churn(); return 'Gone'; } });
let gone = new Gone();
Gone.prototype.constructor = Gone;
console.log(gone);
const error = new Error('message');
Object.defineProperty(error, 'cause', { get() { churn(); return new Error(`cause ${1}`); }, configurable: true });
console.log(String(error), error.cause.message);
