// RegExp: common web regular expressions (tokenizing, validation, search
// and replace, splitting) over generated log and markup text, in the style
// of Octane's regexp kernel, written for this harness.
(function () {
  var words = ['alpha', 'beta', 'gamma', 'delta', 'epsilon', 'zeta', 'eta', 'theta', 'iota', 'kappa'];
  var lines = [];
  for (var i = 0; i < 400; i++) {
    var w = words[i % words.length], v = words[(i * 7) % words.length];
    lines.push('2024-0' + (1 + i % 9) + '-1' + (i % 10) + 'T12:' + (10 + i % 50) + ':00Z [' +
      (i % 3 == 0 ? 'INFO' : i % 3 == 1 ? 'WARN' : 'ERROR') + '] user' + i + '@example.com ' +
      'GET /api/' + w + '/' + i + '?q=' + v + '&page=' + (i % 17) + ' <a href="https://' + v +
      '.example.org/' + w + '">' + w.toUpperCase() + ' link</a> took ' + (i * 37 % 1000) + 'ms');
  }
  var text = lines.join('\n');

  var reDate = /(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})Z/g;
  var reEmail = /\b[\w.+-]+@[\w-]+\.[\w.]+\b/g;
  var reLevel = /\[(INFO|WARN|ERROR)\]/;
  var reHref = /<a\s+href="([^"]*)">([^<]*)<\/a>/gi;
  var reQuery = /[?&]([^=&\s]+)=([^&\s]*)/g;
  var reWord = /\b[a-z]{4,}\b/g;
  var reTime = /took (\d+)ms$/;
  var reTrim = /^\s+|\s+$/g;

  var total = 0;
  for (var round = 0; round < 8; round++) {
    var m;
    reDate.lastIndex = 0;
    while ((m = reDate.exec(text)) != null) total += +m[3] + +m[5];
    total += (text.match(reEmail) || []).length;
    var errors = 0, slow = 0;
    for (var i = 0; i < lines.length; i++) {
      var lm = reLevel.exec(lines[i]);
      if (lm && lm[1] === 'ERROR') errors++;
      var tm = reTime.exec(lines[i]);
      if (tm && +tm[1] > 500) slow++;
    }
    total += errors * 3 + slow;
    reHref.lastIndex = 0;
    while ((m = reHref.exec(text)) != null) total += m[1].length + m[2].length;
    reQuery.lastIndex = 0;
    while ((m = reQuery.exec(text)) != null) total += m[1].length;
    total += text.replace(reWord, function (w) { return w.charAt(0).toUpperCase() + w.slice(1); }).length;
    total += text.replace(/user(\d+)/g, 'u$1').length;
    total += text.split(/\s+/).length;
    total += ('   padded ' + round + '   ').replace(reTrim, '').length;
    total += /ERROR.*took \d{3}ms/.test(text) ? 1 : 0;
  }
  return String(total);
})();
