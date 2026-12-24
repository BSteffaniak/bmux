// URL and URLSearchParams.
const u = new URL('https://user:pa%20ss@example.com:8080/a/./b/../c d?x=1&y=2&x=3#frag');
console.log(u.href, u.origin, u.protocol, u.username, u.password, u.host, u.hostname, u.port, u.pathname, u.search, u.hash);
console.log(String(u), JSON.stringify({ u }));
u.searchParams.append('z', 'a b&c');
u.searchParams.delete('y');
console.log(u.search, u.href);
u.search = '?q=%C3%A9+1';
console.log(u.searchParams.get('q'), [...u.searchParams]);
u.port = '443'; u.hash = ''; u.pathname = '/x?y'; u.hostname = 'EXAMPLE.org'; u.protocol = 'http';
console.log(u.href);
console.log(new URL('../x', 'http://h/a/b/c').href, new URL('//other/y', 'https://h/').href, new URL('file:///a/b').href);
console.log(new URL('http://\u00fcber.example/\u00fc?\u00fc').href, new URL('http://[::1]:80/').host, new URL('http://0x7f.1/').host);
for (const bad of ['nope', 'http://', 'http://a b/']) {
  try { new URL(bad); console.log('no error'); } catch (e) { console.log(e.name, e instanceof TypeError); }
}
console.log(URL.canParse('http://a'), URL.canParse('a'), URL.canParse('a', 'http://b'));
const p = new URLSearchParams({ b: '2', a: '1' });
p.append('a', '0'); p.sort();
console.log(p.toString(), p.size, p.getAll('a'), p.has('a', '1'), p.has('a', '5'), p.get('none'));
console.log(new URLSearchParams([['x', 'y'], ['x', 'z']]).toString(), new URLSearchParams('?a=b&c').toString());
p.set('a', 'n'); p.forEach((v, k) => console.log(k, v));
console.log(Object.fromEntries(p), [...p.keys()], [...p.values()]);
console.log(new URLSearchParams('a=1&b=2&a=3'), new URLSearchParams(), [new URLSearchParams('a=1')]);
console.log(new URL('http://a/b?c=d#e'));
console.log({ link: new URL('http://a/') });
console.log(Object.prototype.toString.call(new URL('http://a')), URL.name, URL.length, URLSearchParams.name);
