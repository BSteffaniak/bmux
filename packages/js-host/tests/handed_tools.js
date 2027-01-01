const http = require("http"), net = require("net"), { Duplex } = require("stream"), { once } = require("events"), log = console.log;
const ask = (path, more = "") => `GET ${path} HTTP/1.1\r\nHost: a\r\n${more}\r\n`;
const answers = (options) => http.createServer(options ?? {}, (request, response) => {
  let body = "";
  request.on("data", (piece) => { body += piece; }).on("end", () => response.end(`[${request.url}${body}]`));
});
// Connects to `port`.
async function visit(port) {
  const socket = net.connect(port, "127.0.0.1").on("error", (error) => log("client", error.code));
  let text = "", told;
  socket.on("data", (piece) => { text += piece; told?.(); }).on("close", () => told?.());
  await once(socket, "connect");
  return {
    socket,
    async until(words) { while (!text.includes(words) && !socket.destroyed) await new Promise((resolve) => { told = resolve; }); },
    async end() { if (!socket.destroyed) await once(socket.end(), "close"); },
    get text() { return text.replace(/Date: [^\r]*\r\n/g, "").replaceAll("\r\n", "|"); },
  };
}
// Has `talk` speak with a server of `net` that gives `hand` its connections.
async function through(hand, talk) {
  const front = net.createServer(hand).listen(0, "127.0.0.1");
  await once(front, "listening");
  const client = await visit(front.address().port);
  await talk(client);
  log(client.text);
  front.close();
  return client.end();
}
