// Differential oracle: for each vector, feeds `initial` (then `resize`, then
// `tail`) into one @xterm/headless terminal as the reference, and bmux's
// recovery output `keyframe` (then `tail`) into another terminal already at the
// final size, then compares the two terminals' viewport state.
//
// Input (stdin): { "vectors": [OracleVector] } as serialized by
// bmux_test_support::xterm_oracle. Output (stdout): { "results": [{ "name",
// "mismatch": null | string }] }. Deciding which mismatches are expected is the
// caller's job, so this exits non-zero only when it could not run.

import xtermHeadless from '@xterm/headless';

const { Terminal } = xtermHeadless;

let inputText = '';
process.stdin.setEncoding('utf8');
for await (const chunk of process.stdin) {
  inputText += chunk;
}
const input = JSON.parse(inputText);

function write(terminal, bytes) {
  return new Promise((resolve) => {
    terminal.write(Uint8Array.from(bytes), resolve);
  });
}

function normalizeColorMode(mode) {
  // xterm.js uses 0x01000000 for 16-color SGR (30..37/90..97) and 0x02000000
  // for 256-color SGR (38;5;N). Both index the same 256-entry palette.
  if (mode === 0x01000000 || mode === 0x02000000) {
    return 'palette';
  }
  return mode;
}

// State xterm.js keeps only on its internal services. The package version is
// pinned, so a missing field is a broken oracle, not an optional feature.
function internal(terminal) {
  const core = terminal._core;
  const cursorHidden = core?.coreService?.isCursorHidden;
  const mouseEncoding = core?.coreMouseService?.activeEncoding;
  if (typeof cursorHidden !== 'boolean' || typeof mouseEncoding !== 'string') {
    throw new Error('@xterm/headless no longer exposes cursor visibility or mouse encoding');
  }
  return { cursorHidden, mouseEncoding };
}

function captureModes(terminal) {
  const m = terminal.modes;
  return {
    applicationCursorKeysMode: m.applicationCursorKeysMode,
    applicationKeypadMode: m.applicationKeypadMode,
    bracketedPasteMode: m.bracketedPasteMode,
    insertMode: m.insertMode,
    mouseTrackingMode: m.mouseTrackingMode,
    mouseEncoding: internal(terminal).mouseEncoding,
    originMode: m.originMode,
    reverseWraparoundMode: m.reverseWraparoundMode,
    sendFocusMode: m.sendFocusMode,
    wraparoundMode: m.wraparoundMode,
  };
}

function captureCell(cell) {
  const width = cell.getWidth();
  const chars = cell.getChars();
  return {
    chars: chars === '' && width === 1 ? ' ' : chars,
    width,
    bold: cell.isBold(),
    dim: cell.isDim(),
    italic: cell.isItalic(),
    underline: cell.isUnderline(),
    inverse: cell.isInverse(),
    invisible: cell.isInvisible(),
    strike: cell.isStrikethrough(),
    fgMode: normalizeColorMode(cell.getFgColorMode()),
    fg: cell.getFgColor(),
    bgMode: normalizeColorMode(cell.getBgColorMode()),
    bg: cell.getBgColor(),
  };
}

// The viewport, the cursor, and every part the vector does not list as
// unrestored by the recovery path under test.
function capture(terminal, unrestored) {
  const buffer = terminal.buffer.active;
  const lines = [];
  for (let row = buffer.baseY; row < buffer.baseY + terminal.rows; row += 1) {
    const line = buffer.getLine(row);
    const cells = [];
    for (let col = 0; col < terminal.cols; col += 1) {
      cells.push(captureCell(line.getCell(col)));
    }
    lines.push({ text: line.translateToString(true).trimEnd(), cells });
  }
  const state = {
    cols: terminal.cols,
    rows: terminal.rows,
    cursorX: buffer.cursorX,
    cursorY: buffer.cursorY,
    cursorHidden: internal(terminal).cursorHidden,
    lines,
  };
  if (!unrestored.includes('bufferType')) {
    state.bufferType = buffer.type;
  }
  if (!unrestored.includes('modes')) {
    state.modes = captureModes(terminal);
  }
  return state;
}

function describeMismatch(expected, actual) {
  const parts = [];
  for (const key of Object.keys(expected)) {
    if (key !== 'lines' && JSON.stringify(expected[key]) !== JSON.stringify(actual[key])) {
      parts.push(`${key}: expected=${JSON.stringify(expected[key])} actual=${JSON.stringify(actual[key])}`);
    }
  }
  expected.lines.forEach((e, r) => {
    const a = actual.lines[r];
    if (e.text !== a.text) {
      parts.push(`row ${r} text: expected=${JSON.stringify(e.text)} actual=${JSON.stringify(a.text)}`);
    }
    const c = e.cells.findIndex((cell, col) => JSON.stringify(cell) !== JSON.stringify(a.cells[col]));
    if (c >= 0) {
      parts.push(`row ${r} col ${c}: expected=${JSON.stringify(e.cells[c])} actual=${JSON.stringify(a.cells[c])}`);
    }
  });
  return parts.join('\n');
}

function terminal(cols, rows, scrollback) {
  return new Terminal({ cols, rows, scrollback, allowProposedApi: true });
}

async function finish(term, vector) {
  await write(term, vector.tail);
  const state = capture(term, vector.unrestored);
  term.dispose();
  return state;
}

async function reference(vector) {
  const term = terminal(vector.cols, vector.rows, vector.scrollback);
  await write(term, vector.initial);
  if (vector.resize) {
    term.resize(vector.resize[0], vector.resize[1]);
  }
  return finish(term, vector);
}

async function recovered(vector) {
  const [cols, rows] = vector.resize ?? [vector.cols, vector.rows];
  const term = terminal(cols, rows, vector.scrollback);
  await write(term, vector.keyframe);
  return finish(term, vector);
}

const results = [];
for (const vector of input.vectors) {
  const expected = await reference(vector);
  const actual = await recovered(vector);
  const same = JSON.stringify(actual) === JSON.stringify(expected);
  results.push({ name: vector.name, mismatch: same ? null : describeMismatch(expected, actual) });
}

process.stdout.write(JSON.stringify({ results }));
