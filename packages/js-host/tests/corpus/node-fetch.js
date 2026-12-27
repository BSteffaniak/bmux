// `fetch` without a network, and its classes.
"use strict";
const say = (...all) => console.log(...all);
const attempt = (what, act) => {
  try { say(what, act()); } catch (error) { say(what, error.name, error.message, error.code); }
};
const reject = async (what, promise) => {
  try { say(what, await promise); } catch (error) { say(what, error.name, error.message, error.cause?.message); }
};

for (const name of ["fetch", "Request", "Response", "Headers", "FormData", "Blob", "File"]) {
  const { enumerable, writable, configurable } = Object.getOwnPropertyDescriptor(globalThis, name);
  say(name, typeof globalThis[name], globalThis[name].length, enumerable, writable ?? true, configurable);
}
say(Object.prototype.toString.call(new Headers()), Object.prototype.toString.call(new FormData()), Object.prototype.toString.call(new Blob()));

// Headers
const headers = new Headers({ "X-B": " 2 ", a: "1" });
headers.append("A", "3");
headers.append("set-cookie", "x=1");
headers.append("Set-Cookie", "y=2");
say([...headers], headers.get("a"), headers.get("none"), headers.has("X-b"), headers.getSetCookie());
headers.delete("A");
headers.set("x-b", "4");
headers.forEach((value, name) => say(name, value));
attempt("name", () => new Headers({ "a b": "1" }));
attempt("value", () => headers.set("a", "1\n2"));
attempt("pairs", () => new Headers([["a"]]));

// Requests
const request = new Request("https://user.test/a/../b?c#d", { method: "post", body: "text", headers: { a: "1" } });
say(request.method, request.url, request.headers.get("content-type"), request.redirect, request.mode, request.credentials, request.cache, request.signal.aborted, request.duplex);
attempt("relative", () => new Request("/a").url);
attempt("credentials", () => new Request("http://a:b@c.test/").url);
attempt("body of GET", () => new Request("http://a.test/", { body: "x" }).url);
attempt("method", () => new Request("http://a.test/", { method: "TRACE" }).url);
attempt("duplex", () => new Request("http://a.test/", { method: "POST", body: new ReadableStream() }).url);

(async () => {
  const copy = request.clone();
  say(await request.text(), request.bodyUsed, copy.bodyUsed, await copy.text());
  await reject("again", request.text());

  // Responses
  const response = new Response(JSON.stringify({ a: [1] }), { status: 201, statusText: "Made", headers: { "x-a": "1" } });
  say(response.status, response.ok, response.statusText, response.type, JSON.stringify(response.url), response.redirected);
  say(await response.json());
  say(await Response.json({ b: 1 }).text(), Response.json(1).headers.get("content-type"));
  say(Response.error().type, Response.error().status, Response.redirect("http://a.test/", 301).headers.get("location"));
  attempt("status", () => new Response("", { status: 199 }).status);
  attempt("null body", () => new Response("x", { status: 204 }).status);
  attempt("redirect", () => Response.redirect("http://a.test/", 200).status);
  await new Response("{").json().catch(({ name }) => say("json", name));
  await reject("form", new Response("x").formData());
  say(await new Response("a=1&b=2&a=3", { headers: { "content-type": "application/x-www-form-urlencoded" } }).formData().then((form) => [...form]));
  say(await new Response(new Uint8Array([1, 2])).bytes(), (await new Response("é").arrayBuffer()).byteLength);
  async function* pieces() { yield Buffer.from("a"); yield new Uint8Array([98]); }
  say(await new Response(pieces()).text());

  // Forms
  const form = new FormData();
  form.append("a", 1);
  form.append("a", "2");
  form.append("file", new Blob(["text"], { type: "text/plain" }));
  form.append("named", new File(["x"], "own.txt"), "other.txt");
  say(form.get("a"), form.getAll("a"), form.has("b"), form.get("file").name, form.get("named").name, [...form.keys()]);
  form.set("a", "only");
  form.delete("named");
  const back = await new Response(form).formData();
  say([...back.keys()], back.get("a"), await back.get("file").text(), back.get("file").type);
  attempt("append", () => form.append("x"));
  try { form.append("x", "y", "z"); } catch ({ name }) { say("blob", name); }

  // Blobs
  const blob = new Blob(["ab", new Uint8Array([99]), new Blob(["d\n"])], { type: "Text/Plain" });
  say(blob.size, blob.type, await blob.text(), await blob.slice(1, -1).text(), await blob.slice(-2, 9, "x").text());
  say(await blob.bytes(), (await blob.arrayBuffer()).byteLength);
  const file = new File([blob], "name", { lastModified: 5 });
  say(file.name, file.size, file.lastModified, file instanceof Blob);
  attempt("parts", () => new Blob("x"));
  attempt("file", () => new File([]));
  const cloned = structuredClone(blob);
  say(cloned instanceof Blob, await cloned.text());
  for (const value of [headers, request, form]) attempt("clone", () => structuredClone(value));

  // Addresses that need no server
  const data = await fetch("data:text/plain;charset=utf-8;base64,aGVsbG8=");
  say(data.status, data.statusText, data.type, [...data.headers], await data.text());
  say(await (await fetch("data:,a%20b%zz#c")).text());
  await reject("data", fetch("data:x"));
  const url = URL.createObjectURL(new Blob(["in memory"], { type: "text/x" }));
  say(url.startsWith("blob:nodedata:"), require("buffer").resolveObjectURL(url).size);
  const stored = await fetch(url);
  say(stored.status, [...stored.headers], await stored.text());
  URL.revokeObjectURL(url);
  say(require("buffer").resolveObjectURL(url));
  await reject("about", fetch("about:blank"));
  await reject("unknown", fetch("ftp://a.test/"));
  await reject("file", fetch("file:///a"));
  await reject("port", fetch("http://127.0.0.1:9/"));
  await reject("aborted", fetch("http://127.0.0.1:1/", { signal: AbortSignal.abort() }));
  await reject("reason", fetch("http://127.0.0.1:1/", { signal: AbortSignal.abort("own") }));
  await reject("invalid", fetch("wrong"));
  say(require("buffer").Blob === Blob, require("buffer").File === File);
  say(await (await require("stream/consumers").blob(blob.stream())).text());
})();
