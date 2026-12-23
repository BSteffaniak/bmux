// Compares what the Rust/WASM Canvas backend paints with the same cells painted one by one,
// and counts the JavaScript calls each of its frames makes. Runs in a real browser: see
// canvas-runs-browser.test.mjs. `snapshot` is any validated frame, used as the envelope.
const WIDTH = 160, HEIGHT = 45;
const CELL = 10, LINE = 20, BASELINE = 15, FONT = '14px monospace';
const COLORS = {Red: '#cd0000', Green: '#00cd00', Yellow: '#cdcd00', Blue: '#0000ee', BrightCyan: '#00ffff'};
const BOLD = 1, DIM = 2, ITALIC = 4, UNDERLINE = 8, REVERSED = 32, HIDDEN = 64, STRUCK = 128;

function cell(symbol, style = {}, width = 1) {
  return {symbol, width, wide_continuation: width === 0,
    style: {fg: null, bg: null, modifiers: 0, underline_color: null, link: null, ...style}};
}

function row(line, words) {
  const cells = [];
  for (const [text, style, width] of words) {
    if (width === 2) cells.push(cell(text, style, 2), cell('', style, 0));
    else for (const symbol of Array.isArray(text) ? text : [...text]) cells.push(cell(symbol, style));
  }
  while (cells.length < WIDTH) cells.push(cell(' ', {bg: line % 3 ? null : 'Blue'}));
  return cells.slice(0, WIDTH);
}

const CODE = ['fn', 'main()', '->', 'Result<(),', 'Error>', '!=', '==', '=>', '0x1f', 'www', 'fi', '`tick`', '//', '"text"', 'WMW@'];
function code(line) {
  return row(line, Array.from({length: 24}, (_, at) => [
    CODE[(line * 7 + at * 5) % CODE.length] + ' ',
    {fg: [null, 'Red', 'Green', 'Yellow', 'BrightCyan'][(line + at) % 5], modifiers: at % 4 ? 0 : BOLD},
  ]));
}
function mixed(line) {
  return row(line, [['│────', {}], ['under ', {modifiers: UNDERLINE, underline_color: 'Red'}],
    ['dim ', {modifiers: UNDERLINE | DIM}], ['struck', {modifiers: STRUCK, fg: 'Yellow'}], ['界', {}, 2],
    ['🦀', {bg: 'Green'}, 2], [['e\u0301'], {}], ['reversed', {modifiers: REVERSED, bg: 'Blue'}],
    ['hidden', {modifiers: HIDDEN}], ['Italic WMf ', {modifiers: ITALIC | (line % 2)}],
    ['⠿⣿▀▄█░╭╮é ß Ω Ж', {bg: 'Green', fg: 'Red'}], [`line ${line}`, {}]]);
}

function reference(cells) {
  const canvas = document.createElement('canvas');
  canvas.width = WIDTH * CELL;
  canvas.height = HEIGHT * LINE;
  const context = canvas.getContext('2d');
  const css = (color, fallback) => color === null ? fallback : COLORS[color];
  const at = index => [index % WIDTH * CELL, Math.floor(index / WIDTH) * LINE];
  cells.forEach(({style}, index) => {
    context.fillStyle = style.modifiers & REVERSED ? css(style.fg, '#e5e5e5') : css(style.bg, '#101010');
    context.fillRect(...at(index), CELL, LINE);
  });
  cells.forEach(({symbol, width, style}, index) => {
    if (width === 0 || style.modifiers & HIDDEN) return;
    const [x, y] = at(index);
    context.save();
    context.beginPath();
    context.rect(x, y, width * CELL, LINE);
    context.clip();
    context.font = `${style.modifiers & ITALIC ? 'italic ' : ''}${style.modifiers & BOLD ? 'bold ' : ''}${FONT}`;
    const color = style.modifiers & REVERSED ? css(style.bg, '#101010') : css(style.fg, '#e5e5e5');
    context.fillStyle = color;
    context.globalAlpha = style.modifiers & DIM ? 0.5 : 1;
    context.fillText(symbol, x, y + BASELINE);
    if (style.modifiers & UNDERLINE) {
      context.fillStyle = css(style.underline_color, color);
      context.fillRect(x, y + LINE - 2, width * CELL, 1);
      context.fillStyle = color;
    }
    if (style.modifiers & STRUCK) context.fillRect(x, y + LINE / 2, width * CELL, 1);
    context.restore();
  });
  return context.getImageData(0, 0, canvas.width, canvas.height).data;
}

function countCalls() {
  const prototype = CanvasRenderingContext2D.prototype;
  const original = Object.getOwnPropertyDescriptors(prototype);
  let calls = 0;
  for (const [name, descriptor] of Object.entries(original)) {
    if (!descriptor.configurable || name === 'constructor') continue;
    const counted = {...descriptor};
    for (const kind of ['value', 'set']) {
      const call = descriptor[kind];
      if (typeof call === 'function') counted[kind] = function (...args) { calls++; return call.apply(this, args); };
    }
    Object.defineProperty(prototype, name, counted);
  }
  return {take: () => { const taken = calls; calls = 0; return taken; },
    restore: () => Object.defineProperties(prototype, original)};
}

export async function canvasRuns(CanvasRenderer, snapshot) {
  let revision = 0;
  const frame = cells => JSON.stringify({...snapshot, revision: ++revision, generation: 'canvas-runs',
    buffer: {...snapshot.buffer, area: {x: 0, y: 0, width: WIDTH, height: HEIGHT}, cells},
    cursor: {position: {x: 0, y: 0}, visible: false}, hits: {regions: []}, semantics: {regions: []},
    selection: {scopes: [], fragments: []}, selection_text: {}, image_scene: {active: {}}});
  const results = {};
  for (const [name, line] of Object.entries({code, mixed})) {
    const canvas = document.createElement('canvas');
    const renderer = CanvasRenderer.fromCanvas(canvas, CELL, LINE);
    renderer.set_metrics(CELL, LINE, FONT, BASELINE);
    const lines = Array.from({length: HEIGHT + 1}, (_, index) => line(index));
    const counter = countCalls();
    try {
      for (const [change, from] of [['first', 0], ['scroll', 1], ['full', 0]]) {
        const cells = lines.slice(from, from + HEIGHT).flat();
        const next = frame(cells);
        counter.take();
        await (change === 'scroll' ? renderer.present_json(next) : renderer.repair_json(next));
        const calls = counter.take();
        const painted = canvas.getContext('2d').getImageData(0, 0, canvas.width, canvas.height).data;
        const expected = reference(cells);
        const perCell = counter.take();
        let differing = 0;
        for (let index = 0; index < expected.length; index += 4) {
          if ([0, 1, 2, 3].some(channel => painted[index + channel] !== expected[index + channel])) differing++;
        }
        results[`${name} ${change}`] = {calls, perCell, differing};
      }
    } finally {
      counter.restore();
      renderer.free();
    }
  }
  return results;
}
