// Node's `url`, `querystring` and `punycode`.
const url = require("url");
const querystring = require("node:querystring");
const punycode = require("punycode");
const attempt = (f) => {
  try { return f(); } catch (error) { return `${error.name} ${error.code}: ${error.message}`; }
};

for (const one of [
  "http://user:pa%20ss@Host.COM:8080/p/a/t/h?query=string&a=1#hash", "/path?x=y#z", "/just/a/path", "//host/path", "mailto:a@b.c", "javascript:alert('hi')", "file:///etc/x", "x:y",
  "http://a.com\\b\\c?d\\e", "  http://a.com/ b<c>'d' ", "HTTP://[::1]:80/x", "http://münchen.de/ü", "http://a.com?q", "http://a@b@c/", "http://x:1:2/", "", "http://a_b.c*d/", "//u:p@h/p", "?a=b", "#h",
]) {
  console.log("", JSON.stringify(one), { ...url.parse(one) }.href, JSON.stringify(url.parse(one, true)));
}
console.log("", url.parse("//host/path", false, true).host, url.parse("http://a/?b=1&b=2", true).query, url.parse("http://a/") instanceof url.Url);
for (const wrong of [() => url.parse(1), () => url.parse("http://a b.c:x/^").host, () => url.parse("http://\u0000/"), () => url.format(1), () => url.parse("//[/", false, true)]) console.log(attempt(wrong));

for (const [from, to] of [
  ["/one/two/three", "four"], ["http://example.com/", "/one"], ["http://example.com/one", "/two"], ["http://a/b/c/d;p?q", "../../g"], ["http://a/b/c/d;p?q", "?y"], ["http://a/b/c/d;p?q", "#s"],
  ["http://a/b", "//c/d"], ["http://a/b", "https:/x/y"], ["mailto:a@b.c", "d"], ["http://u:p@a/b", "/c"], ["a/b", "../../../c"], ["http://a/b/", "."], ["", "x"], ["http://a", "foo:bar"],
]) console.log("", from, to, url.resolve(from, to));

console.log("", url.format({ protocol: "http", host: "a.b", pathname: "x y?#", query: { a: [1, 2], b: "ü" }, hash: "h" }), url.format({ hostname: "::1", port: 80, slashes: true }), url.format({ protocol: "file", pathname: "/x" }), url.format({ search: "a#b", auth: "u:p@", host: "h", slashes: true }));
const modern = new URL("https://u:p@xn--mnchen-3ya.de:81/p?q#h");
console.log("", url.format(modern), url.format(modern, { auth: false, fragment: false, search: false, unicode: true }), attempt(() => url.format(modern, { auth: 1 })));

console.log("", url.fileURLToPath("file:///a%20b/ü", { windows: false }), url.fileURLToPath(new URL("file:///C:/a/b"), { windows: true }), url.fileURLToPath("file://server/share/x", { windows: true }), url.fileURLToPathBuffer !== undefined);
for (const wrong of [() => url.fileURLToPath("http://a"), () => url.fileURLToPath("file://host/x", { windows: false }), () => url.fileURLToPath("file:///a%2Fb", { windows: false }), () => url.fileURLToPath(1), () => url.fileURLToPath("x"), () => url.fileURLToPath("file:///x", { windows: true })]) console.log(attempt(wrong).replace(process.platform, "linux"));
console.log("", url.pathToFileURL("/a b/%#?ü~[\\", { windows: false }).href, url.pathToFileURL("/x/", { windows: false }).href, url.pathToFileURL("C:\\a\\b c", { windows: true }).href, url.pathToFileURL("\\\\server\\share\\x", { windows: true }).href);
console.log(attempt(() => url.pathToFileURL(1)), attempt(() => url.pathToFileURL("\\\\server", { windows: true })));
console.log("", url.domainToASCII("español.com"), url.domainToUnicode("xn--espaol-zwa.com"), JSON.stringify(url.domainToASCII("xn--iñvalid.com")), attempt(() => url.domainToASCII()));
console.log("", url.urlToHttpOptions(new URL("https://a:b%20c@[::1]:9/x?y#z")), url.URL === URL, url.URLSearchParams === URLSearchParams);

// querystring
for (const one of ["a=1&b=2&a=3", "a", "=x", "&&a=&=", "a=%20+b%zz&%41=%ff", "a==b", "%E4%BD%A0=好", "hasOwnProperty=x&__proto__=1"]) console.log("", one, querystring.parse(one));
console.log("", querystring.parse("a:1;b:2;c:3", ";", ":", { maxKeys: 2 }), querystring.parse("a=%", null, null, { decodeURIComponent: () => { throw new Error("no"); } }), querystring.parse(1));
console.log("", querystring.stringify({ a: [1, "x y", true], b: "ü&=", c: null, d: undefined, e: NaN, f: {}, g: 10n, h: [] }), querystring.stringify({ a: 1, b: 2 }, ";", ":"), querystring.stringify("x"), querystring.stringify({ a: "x" }, null, null, { encodeURIComponent: (s) => `<${s}>` }));
console.log("", querystring.escape("a b!'()*~ü"), querystring.unescape("a%20b+c"), attempt(() => querystring.escape("\ud800")), querystring.decode === querystring.parse);

// punycode
for (const one of ["bücher", "mañana", "Willst du?", "他们为什么不说中文", "☃-⌘", ""]) console.log(one, punycode.encode(one), punycode.decode(punycode.encode(one)) === one);
console.log(punycode.toASCII("джумла@джpумлатест.bрфa"), punycode.toUnicode("xn--maana-pta.com"), punycode.ucs2.decode("a😀"), punycode.ucs2.encode([0x61, 0x1f600]), punycode.version);
console.log(attempt(() => punycode.decode("\x80")), attempt(() => punycode.decode("a-!")));
