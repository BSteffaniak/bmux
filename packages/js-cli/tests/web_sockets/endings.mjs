// How connections end, and what the server hears; `endings.out` is what Node 24 prints.
import { inspect } from "node:util";
import { closing, frame, paths, reader, server, url } from "./server.mjs";
let heard, over;
// Sends `frames`, and notes what comes.
const says = (...frames) => (socket) => {
  over = new Promise((done) => socket.on("close", done));
  reader(socket, (opcode, data) => {
    heard.push(opcode === 8 ? `close ${data.length < 2 ? "" : data.readUInt16BE(0)}` : `${opcode} ${data}`);
    if (opcode !== 8) return;
    socket.write(frame(8, data));
    socket.end();
  });
  for (const one of frames) socket.write(one);
};
Object.assign(paths, {
  "/closes": says(closing(4001, "so")),
  "/closes-empty": says(frame(8, "")),
  "/closes-1000": says(closing(1000)),
  "/ends": (socket) => socket.end(),
  "/resets": (socket) => { socket.write(frame(1, "a")); reader(socket, () => socket.resetAndDestroy()); },
  "/cut": (socket) => socket.end(frame(1, "abc", { claim: 10 })),
  "/ping": says(frame(9, "p1"), frame(10, "unasked"), frame(1, "after")),
  "/parts": says(frame(1, "a", { fin: false }), frame(9, "in"), frame(0, "b", { fin: false }), frame(0, "c"), frame(2, "")),
  "/bad-utf8": says(frame(1, [0xff, 0xfe])),
  "/bad-opcode": says(frame(3, "a")),
  "/reserved": says(Buffer.from([0xc1, 1, 65])),
  "/masked": says(Buffer.from([0x81, 0x81, 1, 2, 3, 4, 5])),
  "/continues": says(frame(0, "a")),
  "/new-in-parts": says(frame(1, "a", { fin: false }), frame(1, "b")),
  "/long-ping": says(frame(9, "x".repeat(200))),
  "/ping-in-parts": says(frame(9, "x", { fin: false })),
  "/close-1": says(frame(8, "a")),
  "/close-bad-code": says(closing(1005)),
  "/close-bad-utf8": says(frame(8, [3, 232, 255])),
  "/many": says(...["m0", "m1", "m2"].map((text) => frame(1, text)), closing(1000, "done")),
  "/after-close": says(closing(1000), frame(1, "late")),
  "/other-code": (socket) => reader(socket, (opcode) => { if (opcode === 8) socket.end(closing(4002, "other")); }),
});
async function run(path, act, protocols = []) {
  heard = [];
  over = undefined;
  const all = [], address = path.startsWith("/") ? url + path : path;
  await new Promise((done) => {
    const socket = new WebSocket(address, protocols);
    socket.binaryType = "arraybuffer";
    socket.onopen = () => { all.push(`open ${socket.protocol}`); if (act !== undefined && !act.isAtOnce) act(socket); };
    socket.onmessage = ({ data }) => { all.push(inspect(data)); if (path === "/resets") socket.send("now"); if (data === "after" || data.byteLength === 0) socket.close(); };
    socket.onerror = ({ constructor, filename, lineno }) => { all.push(`${constructor.name} ${filename} ${lineno} ${socket.readyState}`); };
    socket.onclose = ({ code, reason, wasClean }) => { all.push(`close ${code} ${inspect(reason)} ${wasClean} ${socket.readyState}`); done(); };
    if (act?.isAtOnce) act(socket);
  });
  await over;
  console.log(`${path}: ${all.join(" | ")} || ${heard.join(" | ")}`);
}
for (const path of Object.keys(paths).slice(1, -1)) await run(path);
for (const path of ["/refuses", "/wrong-key", "/wrong-upgrade"]) await run(path);
await run("/no-protocol", undefined, "a");
await run("/other-code", (socket) => socket.close(1000, "y"));
await run("/echo", (socket) => socket.close());
await run("/echo", (socket) => socket.close(1000));
await run("/echo", (socket) => socket.close(4000, "x"), ["a", "b"]);
await run("/echo", (socket) => socket.close(undefined, "why"));
await run("/echo", Object.assign((socket) => socket.close(), { isAtOnce: true }));
await run("ws://127.0.0.1:1/");
server.close();
server.closeAllConnections();
