// Servers of `http`, asked by a client that writes bytes itself.
const http = require("http");
const net = require("net");
const { once } = require("events");

const print = (...all) => console.log(...all);
// Without the time, and long bodies only as their length.
const clean = (text) => text.replace(/Date: [^\r]*GMT/g, "Date: DATE").replace(/(?:xyz )+/g, (all) => `<${all.length}>`);

// Sends `pieces` to a server with `listener`, and gives all it answers until it closes.
async function ask(listener, pieces, options = {}, prepare = () => {}) {
  const server = http.createServer(options, listener);
  prepare(server);
  await once(server.listen(0, "127.0.0.1"), "listening");
  const client = net.connect({ port: server.address().port, host: "127.0.0.1", allowHalfOpen: true });
  let text = "";
  client.on("data", (piece) => { text += piece.toString("latin1"); });
  client.on("error", (error) => print("client", error.code));
  for (const piece of [pieces].flat()) {
    if (typeof piece === "number") await new Promise((done) => { setTimeout(done, piece); });
    else client.write(piece);
  }
  await once(client, "end");
  client.end();
  server.close();
  server.closeAllConnections();
  await once(server, "close");
  return clean(text);
}
const get = (path = "/", more = "") => `GET ${path} HTTP/1.1\r\nHost: a\r\nConnection: close\r\n${more}\r\n`;
const show = async (name, ...all) => print(`# ${name}\n${JSON.stringify(await ask(...all))}`);

(async () => {
  await show("text at once", (q, r) => r.end("hello"), get());
  await show("text in pieces", (q, r) => { r.write("a"); r.write(Buffer.from("b€")); r.write("ÿ", "latin1"); r.end("d"); }, get());
  await show("nothing", (q, r) => r.end(), get());
  await show("head alone", (q, r) => { r.setHeader("X-A", 1); r.end("hello"); }, get().replace("GET", "HEAD"));
  await show("204 and 304", (q, r) => { r.statusCode = +q.url.slice(1); r.end("not sent"); }, [get("/204").replace("Connection: close\r\n", ""), get("/304")]);
  await show("own length", (q, r) => { r.writeHead(200, { "Content-Length": 3, Connection: "keep-alive" }); r.write("ab"); r.end("c"); }, get());
  await show("headers of all kinds", (q, r) => {
    r.setHeader("Set-Cookie", ["a=1", "b=2"]);
    r.setHeader("X-Case", "one");
    r.setHeader("x-case", "two");
    r.appendHeader("X-More", "1").appendHeader("x-more", ["2", "3"]);
    r.setHeader("Gone", "x");
    r.removeHeader("gone");
    print(r.getHeaderNames(), r.getRawHeaderNames(), r.getHeader("X-CASE"), r.hasHeader("Gone"), r.headersSent, r.getHeaders());
    r.writeHead(201, "Made", { "X-Case": "three", Last: "yes" });
    print(r.headersSent, r.statusCode, r.statusMessage);
    r.end();
  }, get());
  await show("headers as a list", (q, r) => { r.writeHead(200, ["A", "1", "a", "2", "Date", "never"]); r.end(); }, get());
  await show("no date, no length", (q, r) => { r.sendDate = false; r.removeHeader("content-length"); r.end("x"); }, get());
  await show("no chunks either", (q, r) => { r.removeHeader("transfer-encoding"); r.write("x"); r.end("y"); }, get());
  await show("trailers", (q, r) => { r.writeHead(200, { Trailer: "Sum" }); r.write("x"); r.addTrailers({ Sum: "1" }); r.end(); }, get());
  await show("an old client", (q, r) => { print(q.httpVersion, q.httpVersionMajor, q.httpVersionMinor); r.write("a"); r.end("b"); }, "GET / HTTP/1.0\r\n\r\n");
  await show("an old client that stays", (q, r) => r.end("b"), ["GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n", "GET / HTTP/1.0\r\n\r\n"]);
  await show("one after the other", (q, r) => { setTimeout(() => r.end(q.url), q.url === "/1" ? 20 : 0); }, "GET /1 HTTP/1.1\r\nHost: a\r\n\r\n" + "GET /2 HTTP/1.1\r\nHost: a\r\n\r\n" + get("/3"));
  await show("early", (q, r) => { r.writeEarlyHints({ link: "</a.css>; rel=preload; as=style", "x-id": "1" }); r.writeProcessing(); r.end("x"); }, get());

  const read = (q, r) => {
    let text = "";
    q.setEncoding("utf8").on("data", (piece) => { text += piece; }).on("end", () => { print(q.complete, q.trailers, q.rawTrailers); r.end(text); });
  };
  const post = (more, body) => `POST / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n${more}\r\n${body}`;
  await show("a body", read, post("Content-Length: 5\r\n", "héll").toString());
  await show("chunks", read, [post("Transfer-Encoding: chunked\r\n", "3\r\nabc"), 5, "\r\n1;x=y\r\nd\r\n", 5, "0\r\nSum: 1\r\n\r\n"]);
  await show("a body nobody reads", (q, r) => r.end("ok"), [post("Content-Length: 5\r\n", "hello").replace("Connection: close\r\n", ""), get()]);
  await show("for await", async (q, r) => { let n = 0; for await (const piece of q) n += piece.length; r.end(`${n}`); }, post("Content-Length: 300000\r\n", "x".repeat(300000)));
  await show("piped", (q, r) => { r.setHeader("Content-Length", 200000); q.pipe(r); }, post("Content-Length: 200000\r\n", "xyz ".repeat(50000)));

  const wait = "Expect: 100-continue\r\nContent-Length: 2\r\n";
  await show("continue", read, [post(wait, ""), 20, "ab"]);
  await show("checkContinue", undefined, [post(wait, ""), 20, "ab"], {}, (server) => server.on("checkContinue", (q, r) => { print("asked"); r.writeContinue(); read(q, r); }));
  await show("no continue", undefined, post(wait, ""), {}, (server) => server.on("checkContinue", (q, r) => { r.writeHead(413); r.end(); }));
  await show("another expectation", read, get("/", "Expect: tea\r\n"));

  await show("headers that came", (q, r) => {
    print(q.method, q.url, q.headers, q.headersDistinct, q.rawHeaders.length);
    r.end();
  }, get("/a?b=%20", "X-A: 1\r\nx-a:  2  \r\nCookie: a=1\r\ncookie: b=2\r\nSet-Cookie: c\r\nset-cookie: d\r\nAge: 1\r\nage: 2\r\n__proto__: x\r\n"));
  await show("joined", (q, r) => { print(q.headers.age); r.end(); }, get("/", "Age: 1\r\nage: 2\r\n"), { joinDuplicateHeaders: true });

  for (const [name, text] of Object.entries({
    "no method": "\x01 / HTTP/1.1\r\n\r\n", "no version": "GET / HTCPCP/1.0\r\n\r\n", "no host": "GET / HTTP/1.1\r\n\r\n", "a space": "GET / HTTP/1.1\r\nHost : a\r\n\r\n",
    "both lengths": post("Content-Length: 1\r\nTransfer-Encoding: chunked\r\n", ""), "two lengths": post("Content-Length: 1\r\nContent-Length: 2\r\n", ""), "bad length": post("Content-Length: 1x\r\n", ""),
    "a head too long": get("/", `X: ${"x".repeat(17000)}\r\n`),
  })) {
    await show(name, (q, r) => r.end("fine"), text);
    // (The code of the second is another here, see the README.)
    if (name === "no host" || name === "two lengths") continue;
    await show(`${name}, heard`, undefined, text, {}, (server) => server.on("clientError", (error, socket) => {
      print(error.code, error instanceof Error, socket.writable);
      socket.end("HTTP/1.1 400 Own words\r\n\r\n");
    }));
  }
  await show("no host needed", (q, r) => r.end(), get().replace("Host: a\r\n", ""), { requireHostHeader: false });
  await show("a small head", (q, r) => r.end(), get("/", `X: ${"x".repeat(600)}\r\n`), { maxHeaderSize: 500 });
  await show("late head", (q, r) => r.end(), "GET / HT", { headersTimeout: 60, requestTimeout: 100, connectionsCheckingInterval: 10 });
  await show("late body", (q, r) => { q.resume(); q.on("error", (error) => print(error.code)); r.on("close", () => print("closed", r.writableEnded)); }, post("Content-Length: 5\r\n", "ab"), { headersTimeout: 60, requestTimeout: 60, connectionsCheckingInterval: 10 });
  await show("idle", (q, r) => r.end("x"), "GET / HTTP/1.1\r\nHost: a\r\n\r\n", { keepAliveTimeout: 10 });
  await show("only two", (q, r) => r.end(q.url), "GET /1 HTTP/1.1\r\nHost: a\r\n\r\nGET /2 HTTP/1.1\r\nHost: a\r\n\r\n", {}, (server) => { server.maxRequestsPerSocket = 2; });

  await show("order of events", (q, r) => {
    for (const name of ["end", "close", "aborted"]) q.on(name, () => print("request", name));
    for (const name of ["finish", "close", "prefinish", "pipe"]) r.on(name, () => print("response", name, r.writableFinished, r.writableEnded));
    q.resume();
    r.end("x", () => print("callback"));
    print(r.finished, r.writableEnded, r.writableFinished);
  }, get());
  await show("what is wrong", (q, r) => {
    const attempt = (act) => { try { print(act()); } catch (error) { print(error.name, error.code, error.message); } };
    attempt(() => r.setHeader("a b", "x"));
    attempt(() => r.setHeader("a", undefined));
    attempt(() => r.setHeader("a", "x\ny"));
    attempt(() => r.writeHead(99));
    attempt(() => r.writeHead(200, "a\nb"));
    r.statusMessage = "";
    attempt(() => r.write(null));
    attempt(() => r.write(5));
    attempt(() => r.setHeaders([]));
    attempt(() => r.getHeader(1));
    r.write("x");
    attempt(() => r.setHeader("a", "x"));
    attempt(() => r.writeHead(200));
    attempt(() => r.removeHeader("a"));
    r.end();
    r.on("error", (error) => print("error", error.code));
    attempt(() => r.write("late", (error) => print("callback", error.code)));
    attempt(() => r.end("late") === r);
  }, get());
  const gone = Promise.withResolvers();
  await show("the response goes", (q, r) => {
    r.on("close", () => gone.resolve([r.writableFinished, r.destroyed]));
    r.on("error", (error) => print("error", error.code));
    r.write("x");
    setTimeout(() => { r.destroy(); print(r.destroyed, r.write("y")); }, 10);
  }, get());
  print(await gone.promise);
  await show("sockets", (q, r) => {
    const { socket } = q;
    print(socket === r.socket, socket === q.connection, socket.remoteAddress, socket.localAddress, socket.remoteFamily, socket.remotePort > 0, socket.writable, socket.readable, socket.destroyed, socket instanceof net.Socket, socket.encrypted);
    socket.on("close", (failed) => print("socket close", failed));
    r.end();
  }, get());
  await show("timeouts", (q, r) => { r.setTimeout(20, (socket) => { print("timeout", socket === q.socket); r.end("late"); }); }, get());
  await show("a server's timeout", () => {}, get(), {}, (server) => server.setTimeout(20));

  // A client that leaves.
  const server = http.createServer((q, r) => {
    q.on("aborted", () => print("aborted")).on("error", (error) => print("error", error.code, error.message)).on("close", () => print("request closed", q.destroyed));
    r.on("close", () => { print("response closed", r.writableFinished); server.close(() => print("server closed")); });
    q.resume();
    r.write("x");
  }).listen(0, "127.0.0.1", () => {
    const client = net.connect(server.address().port, "127.0.0.1", () => client.write(post("Content-Length: 5\r\n", "ab")));
    client.once("data", () => client.destroy());
  });
})();
