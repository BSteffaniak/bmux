import test from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createServer } from 'node:http';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { extname, resolve } from 'node:path';
import { tmpdir } from 'node:os';

// The compiled Canvas backend in a real browser: its pixels must equal cells painted one by
// one, in far fewer calls. Installs nothing. Set CHROMIUM_BIN, BMUX_WEB_ASSETS (a directory
// with bmux_web_renderer.js and its .wasm, as scripts/build-web-renderer.sh writes) and
// BMUX_WEB_SNAPSHOT (the output of `cargo run -p bmux_web_renderer --example snapshot`).
const {CHROMIUM_BIN, BMUX_WEB_ASSETS, BMUX_WEB_SNAPSHOT} = process.env;

test('merged runs look like cells painted one by one', {
  skip: CHROMIUM_BIN && BMUX_WEB_ASSETS && BMUX_WEB_SNAPSHOT ? false
    : 'set CHROMIUM_BIN, BMUX_WEB_ASSETS and BMUX_WEB_SNAPSHOT',
  timeout: 120000,
}, async () => {
  const page = `<!doctype html><meta charset="utf-8"><script type="module">
    globalThis.outcome = (async () => {
      const {default: init, CanvasRenderer} = await import('/assets/bmux_web_renderer.js');
      await init();
      const {canvasRuns} = await import('/canvas-runs.js');
      return canvasRuns(CanvasRenderer, await (await fetch('/snapshot')).json());
    })();
  </script>`;
  const files = {
    '/snapshot': BMUX_WEB_SNAPSHOT,
    '/canvas-runs.js': resolve('packages/web-renderer/tests/canvas-runs.js'),
    '/assets/bmux_web_renderer.js': resolve(BMUX_WEB_ASSETS, 'bmux_web_renderer.js'),
    '/assets/bmux_web_renderer_bg.wasm': resolve(BMUX_WEB_ASSETS, 'bmux_web_renderer_bg.wasm'),
  };
  const types = {'.js': 'text/javascript', '.wasm': 'application/wasm'};
  const server = createServer(async (request, response) => {
    const {pathname} = new URL(request.url, 'http://localhost');
    if (pathname === '/') {
      response.setHeader('Content-Type', 'text/html');
      response.end(page);
    } else if (files[pathname]) {
      response.setHeader('Content-Type', types[extname(pathname)] ?? 'application/json');
      response.end(await readFile(files[pathname]));
    } else {
      response.statusCode = 404;
      response.end();
    }
  });
  await new Promise(done => server.listen(0, '127.0.0.1', done));
  const profile = await mkdtemp(resolve(tmpdir(), 'bmux-canvas-runs-'));
  // A development shell's library paths and proxies are not the browser's.
  const env = Object.fromEntries(Object.entries(process.env)
    .filter(([name]) => /^(HOME|PATH|TMPDIR|LANG|(VK|LIBVA)_.*)$/.test(name)));
  const child = spawn(CHROMIUM_BIN, ['--headless', '--disable-gpu', '--no-first-run',
    '--no-default-browser-check', '--remote-debugging-pipe', '--user-data-dir=' + profile],
  {env, stdio: ['ignore', 'ignore', 'ignore', 'pipe', 'pipe']});
  const exited = new Promise(done => child.once('exit', done));
  const pending = new Map();
  let buffer = '', sequence = 0;
  child.stdio[3].on('error', () => {});
  child.stdio[4].on('error', () => {});
  child.stdio[4].setEncoding('utf8').on('data', data => {
    buffer += data;
    for (let end; (end = buffer.indexOf('\0')) >= 0;) {
      const message = JSON.parse(buffer.slice(0, end));
      buffer = buffer.slice(end + 1);
      pending.get(message.id)?.(message);
      pending.delete(message.id);
    }
  });
  const send = async (method, params = {}, sessionId = undefined) => {
    const id = ++sequence;
    const reply = new Promise(done => pending.set(id, done));
    child.stdio[3].write(JSON.stringify({id, method, params, sessionId}) + '\0');
    const {error, result} = await Promise.race([reply,
      exited.then(() => ({error: 'the browser exited'}))]);
    assert.ok(!error, JSON.stringify(error));
    return result;
  };
  try {
    const {targetId} = await send('Target.createTarget', {url: 'about:blank'});
    const {sessionId} = await send('Target.attachToTarget', {targetId, flatten: true});
    await send('Page.navigate', {url: `http://127.0.0.1:${server.address().port}/`}, sessionId);
    const evaluate = async expression => {
      const {result, exceptionDetails} = await send('Runtime.evaluate',
        {expression, awaitPromise: true, returnByValue: true}, sessionId);
      assert.ok(!exceptionDetails, JSON.stringify(exceptionDetails));
      return result.value;
    };
    while (!await evaluate('Boolean(globalThis.outcome)')) await new Promise(done => setTimeout(done, 50));
    const results = await evaluate('outcome');
    console.log(results);
    for (const [name, {calls, perCell, differing}] of Object.entries(results)) {
      assert.equal(differing, 0, `${name}: pixels differ from cells painted one by one`);
      assert.ok(calls * 5 <= perCell, `${name}: ${calls} calls, ${perCell} cell by cell`);
    }
  } finally {
    child.kill();
    await exited;
    server.close();
    await rm(profile, {recursive: true, force: true, maxRetries: 5});
  }
});
