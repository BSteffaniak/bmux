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

function optional(cell, method) {
  return typeof cell[method] === 'function' ? cell[method]() : null;
}

function normalizeColorMode(mode) {
  // xterm.js uses 0x01000000 for 16-color SGR (30..37/90..97) and 0x02000000
  // for 256-color SGR (38;5;N). Both index the same 256-entry palette.
  if (mode === 0x01000000 || mode === 0x02000000) {
    return 'palette';
  }
  return mode;
}

function captureModes(terminal) {
  const m = terminal.modes;
  return {
    applicationCursorKeysMode: Boolean(m.applicationCursorKeysMode),
    applicationKeypadMode: Boolean(m.applicationKeypadMode),
    bracketedPasteMode: Boolean(m.bracketedPasteMode),
    mouseTrackingMode: m.mouseTrackingMode ?? 'none',
    wraparoundMode: Boolean(m.wraparoundMode),
  };
}

function capture(terminal, viewportOnly, checkModes, ignoreBufferType) {
  const buffer = terminal.buffer.active;
  const startRow = viewportOnly ? buffer.baseY : 0;
  const endRow = viewportOnly ? buffer.baseY + terminal.rows : buffer.length;
  const lines = [];
  for (let row = startRow; row < endRow; row += 1) {
    const line = buffer.getLine(row);
    if (!line) {
      lines.push(null);
      continue;
    }
    const cells = [];
    for (let col = 0; col < terminal.cols; col += 1) {
      const cell = line.getCell(col);
      const width = cell?.getWidth();
      const chars = cell?.getChars();
      cells.push(cell ? {
        chars: chars === '' && width === 1 ? ' ' : chars,
        width,
        bold: optional(cell, 'isBold'),
        dim: optional(cell, 'isDim'),
        italic: optional(cell, 'isItalic'),
        underline: optional(cell, 'isUnderline'),
        inverse: optional(cell, 'isInverse'),
        invisible: optional(cell, 'isInvisible'),
        strike: optional(cell, 'isStrikethrough'),
        fgMode: normalizeColorMode(optional(cell, 'getFgColorMode')),
        fg: optional(cell, 'getFgColor'),
        bgMode: normalizeColorMode(optional(cell, 'getBgColorMode')),
        bg: optional(cell, 'getBgColor'),
      } : null);
    }
    lines.push({
      wrapped: viewportOnly ? null : line.isWrapped,
      text: line.translateToString(true).trimEnd(),
      cells,
    });
  }
  return {
    cols: terminal.cols,
    rows: terminal.rows,
    type: ignoreBufferType ? null : buffer.type,
    cursorX: buffer.cursorX,
    cursorY: buffer.cursorY,
    baseY: viewportOnly ? null : buffer.baseY,
    length: viewportOnly ? null : buffer.length,
    modes: checkModes ? captureModes(terminal) : null,
    lines,
  };
}

async function run(bytes, tail, vector) {
  const terminal = new Terminal({
    cols: vector.cols,
    rows: vector.rows,
    scrollback: vector.scrollback ?? 0,
    allowProposedApi: true,
  });
  await write(terminal, bytes);
  await write(terminal, tail);
  const state = capture(
    terminal,
    Boolean(vector.viewportOnly),
    Boolean(vector.checkModes),
    Boolean(vector.ignoreBufferType),
  );
  terminal.dispose();
  return state;
}

let failures = 0;

for (const vector of input.vectors) {
  const expected = await run(vector.initial, vector.tail, vector);
  const actual = await run(
    [...(vector.actualPrefix ?? []), ...vector.keyframe],
    vector.tail,
    vector,
  );
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    failures += 1;
    process.stderr.write(`${vector.name}: xterm.js state mismatch\n`);
    process.stderr.write(`input=${JSON.stringify(Buffer.from(vector.initial).toString('latin1'))}\n`);
    const summarize = (state) => ({
      type: state.type,
      cursorX: state.cursorX,
      cursorY: state.cursorY,
      baseY: state.baseY,
      length: state.length,
      modes: state.modes,
      lines: state.lines.map((line) => line && ({
        wrapped: line.wrapped,
        text: line.text,
      })),
    });
    process.stderr.write(`expected=${JSON.stringify(summarize(expected))}\n`);
    process.stderr.write(`actual=${JSON.stringify(summarize(actual))}\n`);
    for (let r = 0; r < expected.lines.length; r += 1) {
      const eCells = expected.lines[r]?.cells ?? [];
      const aCells = actual.lines[r]?.cells ?? [];
      for (let c = 0; c < Math.max(eCells.length, aCells.length); c += 1) {
        if (JSON.stringify(eCells[c]) !== JSON.stringify(aCells[c])) {
          process.stderr.write(
            `firstCellDiff row=${r} col=${c} expected=${JSON.stringify(eCells[c])} actual=${JSON.stringify(aCells[c])}\n`,
          );
          break;
        }
      }
    }
  }
}

if (failures > 0) {
  process.stderr.write(`xterm-recovery-oracle=FAIL failures=${failures}/${input.vectors.length}\n`);
  process.exit(1);
}

process.stdout.write(`xterm-recovery-oracle=ok vectors=${input.vectors.length}\n`);
