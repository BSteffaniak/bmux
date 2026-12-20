// Closures and calls: closure creation, captured variables, higher-order
// array methods (map, filter, reduce, forEach, sort with a comparator),
// recursion, arguments and rest / spread calls, written for this harness.
(function () {
  function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
  function makeCounter() {
    var count = 0;
    return { inc: function () { return ++count; }, get: function () { return count; } };
  }
  function compose() {
    var fns = arguments;
    return function (x) {
      for (var i = fns.length - 1; i >= 0; i--) x = fns[i](x);
      return x;
    };
  }
  var sumAll = (...xs) => xs.reduce((a, b) => a + b, 0);

  var total = fib(24);
  var counter = makeCounter();
  for (var i = 0; i < 200000; i++) counter.inc();
  total += counter.get();
  var f = compose(x => x + 1, x => x * 2, x => x - 3);
  for (var i = 0; i < 100000; i++) total = (total + f(i)) % 1000000007;
  var data = [];
  for (var i = 0; i < 20000; i++) data.push((i * 7919) % 10007);
  for (var round = 0; round < 10; round++) {
    var mapped = data.map(function (x, i) { return x * 2 + i; });
    var filtered = mapped.filter(x => x % 3 === 0);
    total = (total + filtered.reduce((a, b) => a + b, 0)) % 1000000007;
    var acc = 0;
    data.forEach(x => { acc += x & 15; });
    total += acc;
    var sorted = data.slice(0, 3000).sort((a, b) => a - b);
    total += sorted[1500];
    total += sumAll(...data.slice(0, 50));
  }
  var adders = [];
  for (let i = 0; i < 1000; i++) adders.push(x => x + i);
  for (var round = 0; round < 50; round++) {
    for (var i = 0; i < adders.length; i++) total = adders[i](total) % 1000000007;
  }
  return String(total);
})();
