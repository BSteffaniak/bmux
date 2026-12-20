// Property access: monomorphic and polymorphic named loads and stores,
// prototype-chain method lookups, getters and setters, computed keys,
// objects built in constructors and literals, `in` and delete, written for
// this harness.
(function () {
  function Point(x, y) { this.x = x; this.y = y; }
  Point.prototype.norm2 = function () { return this.x * this.x + this.y * this.y; };
  class Point3 {
    constructor(x, y, z) { this.x = x; this.y = y; this.z = z; }
    get sum() { return this.x + this.y + this.z; }
    set first(v) { this.x = v; }
  }
  var shapes = [];
  for (var i = 0; i < 1000; i++) {
    switch (i % 4) {
      case 0: shapes.push({ x: i, y: 1 }); break;
      case 1: shapes.push({ y: 2, x: i }); break;
      case 2: shapes.push(new Point(i, 3)); break;
      default: shapes.push({ x: i, y: 4, z: 5 }); break;
    }
  }
  var total = 0;
  var p = new Point(1, 2);
  for (var i = 0; i < 300000; i++) {
    p.x = p.x + 1;
    total += p.norm2() & 7;
  }
  for (var round = 0; round < 200; round++) {
    for (var i = 0; i < shapes.length; i++) total += shapes[i].x + shapes[i].y;
  }
  var q = new Point3(1, 2, 3);
  for (var i = 0; i < 200000; i++) {
    q.first = i;
    total += q.sum & 3;
  }
  var keys = ['alpha', 'beta', 'gamma', 'delta'];
  var bag = { alpha: 1, beta: 2, gamma: 3, delta: 4 };
  for (var i = 0; i < 200000; i++) {
    var k = keys[i & 3];
    bag[k] = bag[k] + 1;
    if ('gamma' in bag) total += 1;
  }
  var records = [];
  for (var i = 0; i < 20000; i++) {
    var r = { id: i, label: 'r' + i, done: false };
    if (i % 3 === 0) r.extra = i;
    if (i % 5 === 0) delete r.done;
    records.push(r);
  }
  for (var i = 0; i < records.length; i++) total += records[i].id + (records[i].extra || 0) + (records[i].done ? 1 : 0);
  return String(total + bag.alpha);
})();
