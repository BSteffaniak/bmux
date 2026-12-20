// String operations: concatenation in loops, template literals, split and
// join, indexOf / includes, slicing, case conversion, charCodeAt scanning,
// padding and repeat, as framework rendering and templating code does,
// written for this harness.
(function () {
  var total = 0;
  for (var round = 0; round < 10; round++) {
    var html = '';
    for (var i = 0; i < 3000; i++) {
      html += '<li class="item ' + (i % 2 ? 'odd' : 'even') + '" data-id="' + i + '">' + 'Entry ' + i + '</li>';
    }
    total += html.length;
    var parts = html.split('</li>');
    total += parts.length;
    var joined = parts.join('|');
    total += joined.indexOf('data-id="2999"');
    var hits = 0, from = 0;
    while ((from = joined.indexOf('odd', from)) !== -1) { hits++; from += 3; }
    total += hits;
    var rows = [];
    for (var i = 0; i < 2000; i++) {
      var name = 'name' + i;
      rows.push(`${name.toUpperCase()}:${String(i).padStart(6, '0')}:${name.slice(2, 5)}`);
    }
    var csv = rows.join('\n');
    total += csv.length;
    var h = 0;
    for (var i = 0; i < csv.length; i++) h = (h * 31 + csv.charCodeAt(i)) | 0;
    total += h & 0xffff;
    total += csv.toLowerCase().includes('name1999') ? 1 : 0;
    total += 'ab'.repeat(500).length + csv.substring(100, 200).trim().length;
    var words = csv.split(':');
    var counts = {};
    for (var i = 0; i < words.length; i++) {
      var w = words[i].charAt(0);
      counts[w] = (counts[w] || 0) + 1;
    }
    total += Object.keys(counts).length;
  }
  return String(total);
})();
