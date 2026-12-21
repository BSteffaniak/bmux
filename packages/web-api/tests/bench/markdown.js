// Markdown: a small regexp-driven markdown renderer in the style of marked /
// snarkdown (block splitting, headings, lists, code fences, emphasis, links,
// inline code, escaping) over generated documents; written for this harness.
(function () {
  function escape(s) {
    return s.replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]);
  }
  function inline(s) {
    return escape(s)
      .replace(/`([^`]+)`/g, '<code>$1</code>')
      .replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>')
      .replace(/(^|[^*])\*([^*\s][^*]*)\*/g, '$1<em>$2</em>')
      .replace(/!\[([^\]]*)\]\(([^)\s]+)\)/g, '<img alt="$1" src="$2">')
      .replace(/\[([^\]]+)\]\(([^)\s]+)(?:\s+&quot;([^&]*)&quot;)?\)/g, (m, text, href, title) =>
        '<a href="' + href + '"' + (title ? ' title="' + title + '"' : '') + '>' + text + '</a>')
      .replace(/\bhttps?:\/\/[\w.-]+(?:\/[\w./?=&%-]*)?/g, (u) => (u.indexOf('"') >= 0 ? u : u))
      .replace(/ {2,}$/gm, '<br>');
  }
  function render(src) {
    const out = [];
    const blocks = src.replace(/\r\n?/g, '\n').split(/\n{2,}/);
    for (const block of blocks) {
      let m;
      if ((m = /^```(\w*)\n([\s\S]*?)\n?```$/.exec(block))) {
        out.push('<pre><code class="lang-' + (m[1] || 'text') + '">' + escape(m[2]) + '</code></pre>');
      } else if ((m = /^(#{1,6})\s+(.*)$/.exec(block))) {
        const id = m[2].toLowerCase().replace(/[^\w]+/g, '-').replace(/^-|-$/g, '');
        out.push('<h' + m[1].length + ' id="' + id + '">' + inline(m[2]) + '</h' + m[1].length + '>');
      } else if (/^\s*(?:[-*+]|\d+\.)\s/.test(block)) {
        const ordered = /^\s*\d+\./.test(block);
        const items = block.split(/\n(?=\s*(?:[-*+]|\d+\.)\s)/).map((li) => '<li>' + inline(li.replace(/^\s*(?:[-*+]|\d+\.)\s+/, '')) + '</li>');
        out.push((ordered ? '<ol>' : '<ul>') + items.join('') + (ordered ? '</ol>' : '</ul>'));
      } else if (/^>\s?/.test(block)) {
        out.push('<blockquote>' + inline(block.replace(/^>\s?/gm, '')) + '</blockquote>');
      } else {
        out.push('<p>' + inline(block.trim().replace(/\n/g, ' ')) + '</p>');
      }
    }
    return out.join('\n');
  }
  const words = ['alpha', 'beta', 'gamma', 'delta', 'epsilon', 'zeta', 'eta', 'theta', 'iota', 'kappa'];
  function para(seed, n) {
    const parts = [];
    for (let i = 0; i < n; i++) {
      const w = words[(seed + i * 7) % words.length];
      const k = (seed + i) % 11;
      parts.push(k === 0 ? '**' + w + '**' : k === 1 ? '*' + w + '*' : k === 2 ? '`' + w + '()`' : k === 3 ? '[' + w + '](https://example.com/' + w + ' "' + w + '")' : k === 4 ? '<' + w + '>' : w);
    }
    return parts.join(' ') + '.';
  }
  const sections = [];
  for (let s = 0; s < 120; s++) {
    sections.push('## Section ' + s + ': ' + words[s % 10]);
    sections.push(para(s, 40) + '\n' + para(s + 1, 30));
    sections.push('- ' + para(s, 6) + '\n- ' + para(s + 2, 5) + '\n- ' + para(s + 3, 7));
    sections.push('```js\nconst x = ' + s + ' < 10 && "a" > \'b\';\nfunction f() { return x; }\n```');
    sections.push('> ' + para(s + 4, 12) + '\n> ' + para(s + 5, 8));
    sections.push('1. one ' + s + '\n2. two ![img](https://example.com/i' + s + '.png)\n3. three');
  }
  const doc = sections.join('\n\n');
  let total = 0;
  let html = '';
  for (let round = 0; round < 4; round++) {
    html = render(doc + '\n\n' + para(round, 20));
    total = (total + html.length + (html.match(/<a /g) || []).length) % 1000000007;
  }
  return String(total + ':' + html.slice(0, 40));
})();
