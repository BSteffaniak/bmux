// JSON: stringify and parse of nested API-response shaped data (arrays of
// records with strings, numbers, booleans, nulls and nested objects), plus a
// reviver and a replacer, written for this harness.
(function () {
  var items = [];
  for (var i = 0; i < 1500; i++) {
    items.push({
      id: i,
      name: 'Item number ' + i,
      price: Math.round(i * 13.37) / 100,
      tags: ['tag' + (i % 7), 'group' + (i % 3), i % 2 ? 'odd' : 'even'],
      active: i % 5 !== 0,
      owner: { id: i % 50, login: 'user' + (i % 50), url: 'https://example.com/u/' + (i % 50) },
      meta: i % 11 === 0 ? null : { created: '2024-01-' + (10 + i % 20), rating: (i % 10) / 2 },
      text: 'Line with "quotes", a tab\tand unicode é中 ' + i,
    });
  }
  var doc = { total: items.length, page: 1, items: items };
  var sum = 0;
  for (var round = 0; round < 6; round++) {
    var s = JSON.stringify(doc);
    sum += s.length;
    var back = JSON.parse(s);
    sum += back.items[round * 100].owner.id + back.items.length;
    var pretty = JSON.stringify(back.items.slice(0, 200), null, 2);
    sum += pretty.length;
    var filtered = JSON.stringify(back, function (k, v) { return k === 'text' ? undefined : v; });
    sum += filtered.length;
    var revived = JSON.parse(filtered, function (k, v) { return typeof v === 'number' ? v + 1 : v; });
    sum += revived.items[7].id;
  }
  return String(sum);
})();
