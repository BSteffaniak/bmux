// Arrays: element reads and writes on packed and holey arrays, push / pop /
// shift, indexOf, splice, sort, typed arrays, and Map / Set lookups, written
// for this harness.
(function () {
  var total = 0;
  var a = [];
  for (var i = 0; i < 200000; i++) a.push(i & 1023);
  for (var round = 0; round < 10; round++) {
    var s = 0;
    for (var i = 0; i < a.length; i++) s += a[i];
    total += s;
    for (var i = 0; i < a.length; i += 2) a[i] = (a[i] + round) & 1023;
  }
  var holey = new Array(50000);
  for (var i = 0; i < holey.length; i += 3) holey[i] = i;
  for (var i = 0; i < holey.length; i++) if (holey[i] !== undefined) total += holey[i] & 3;
  var stack = [];
  for (var i = 0; i < 100000; i++) { stack.push(i); if (i % 3 === 0) total += stack.pop(); }
  var queue = [];
  for (var i = 0; i < 20000; i++) queue.push(i);
  while (queue.length > 10000) total += queue.shift();
  total += queue.indexOf(15000) + queue.lastIndexOf(19999);
  queue.splice(100, 50, -1, -2, -3);
  total += queue.length;
  var nums = [];
  for (var i = 0; i < 30000; i++) nums.push((i * 2654435761) % 100003);
  nums.sort(function (x, y) { return x - y; });
  total += nums[15000];
  var f64 = new Float64Array(100000);
  for (var i = 0; i < f64.length; i++) f64[i] = i * 0.5;
  var fs = 0;
  for (var round = 0; round < 5; round++) for (var i = 0; i < f64.length; i++) fs += f64[i];
  total += Math.floor(fs);
  var u8 = new Uint8Array(65536);
  for (var i = 0; i < u8.length; i++) u8[i] = i * 31;
  var us = 0;
  for (var i = 0; i < u8.length; i++) us += u8[i];
  total += us;
  var map = new Map(), set = new Set();
  for (var i = 0; i < 30000; i++) { map.set('k' + (i % 5000), i); set.add(i % 7000); }
  for (var i = 0; i < 30000; i++) { total += map.get('k' + (i % 5000)) & 1; if (set.has(i)) total++; }
  return String(total);
})();
