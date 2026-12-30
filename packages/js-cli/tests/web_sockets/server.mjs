// A server of WebSockets that does what the path says.
import { createHash } from "node:crypto";
import { createServer } from "node:http";

// What each connection asked with.
export const asked = [];

export function frame(opcode, data, { fin = true, claim } = {}) {
  data = Buffer.from(data);
  const length = claim ?? data.length;
  const head = Buffer.alloc(length < 126 ? 2 : length < 65536 ? 4 : 10);
  head[0] = (fin ? 128 : 0) | opcode;
  head[1] = Math.min(length, head.length === 4 ? 126 : 127);
  if (head.length === 4) head.writeUInt16BE(length, 2);
  if (head.length === 10) head.writeBigUInt64BE(BigInt(length), 2);
  return Buffer.concat([head, data]);
}
export function closing(code, reason = "") {
  const start = Buffer.alloc(2);
  start.writeUInt16BE(code);
  return frame(8, Buffer.concat([start, Buffer.from(reason)]));
}
// Calls `take(opcode, data)` for each frame.
export function reader(socket, take) {
  let rest = Buffer.alloc(0);
  socket.on("data", (chunk) => {
    rest = Buffer.concat([rest, chunk]);
    while (rest.length >= 6) {
      const short = rest[1] & 127, at = short === 127 ? 10 : short === 126 ? 4 : 2;
      if (rest.length < at + 4) return;
      const length = short === 127 ? Number(rest.readBigUInt64BE(2)) : short === 126 ? rest.readUInt16BE(2) : short;
      if (rest.length < at + 4 + length) return;
      const mask = rest.subarray(at, at + 4);
      const data = Buffer.from(rest.subarray(at + 4, at + 4 + length)).map((byte, i) => byte ^ mask[i & 3]);
      const opcode = rest[0] & 15;
      rest = rest.subarray(at + 4 + length);
      take(opcode, data);
    }
  });
}
export const paths = {
  __proto__: null,
  "/echo": (socket) => reader(socket, (opcode, data) => {
    socket.write(frame(opcode, data));
    if (opcode === 8) socket.end();
  }),
};
const accept = (key) => createHash("sha1").update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest("base64");
export function upgrade(request, socket) {
  socket.on("error", () => {});
  const path = request.url.split("?")[0], { headers } = request;
  asked.push([path, headers]);
  if (path === "/refuses") return socket.end("HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
  const first = headers["sec-websocket-protocol"]?.split(",")[0].trim();
  const protocol = path === "/no-protocol" ? undefined : first;
  const lines = [
    "HTTP/1.1 101 Switching Protocols", `Upgrade: ${path === "/wrong-upgrade" ? "other" : "websocket"}`, "Connection: Upgrade",
    `Sec-WebSocket-Accept: ${path === "/wrong-key" ? "AAAA" : accept(headers["sec-websocket-key"])}`,
    ...(protocol === undefined ? [] : [`Sec-WebSocket-Protocol: ${protocol}`]), "", "",
  ];
  socket.write(lines.join("\r\n"));
  (paths[path] ?? paths["/echo"])(socket);
}
export const server = createServer().on("upgrade", upgrade);
await new Promise((done) => server.listen(0, "127.0.0.1", done));
export const { port } = server.address();
export const url = `ws://127.0.0.1:${port}`;
