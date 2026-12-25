// Writes what Node answers to each question of cases.txt after its `=>`:
//
//     node packages/js-resolve/tests/record.mjs
//
// It makes the files of each group in a temporary directory, runs none of them, and records the
// file a name leads to (and what kind of module it is), or the code of the error. What stands
// after ` but ` is where bmux means to differ, and stays.
import { execFileSync } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { createRequire, registerHooks } from "node:module";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

if (process.argv[2] === "answer") {
  await answer(process.argv[3], JSON.parse(readFileSync(0, "utf8")));
} else {
  record(new URL("cases.txt", import.meta.url));
}

function record(table) {
  const lines = readFileSync(table, "utf8").replace(/^node .*$/m, `node ${process.version}`).split("\n");
  let group = [];
  const finish = () => {
    if (group.length > 0) run(lines, group);
    group = [];
  };
  lines.forEach((line, at) => {
    if (line.startsWith("== ")) finish();
    else if (line !== "" && !/^(#|node )/.test(line)) group.push(at);
  });
  finish();
  writeFileSync(table, lines.join("\n"));
}

function run(lines, group) {
  const root = realpathSync(mkdtempSync(join(tmpdir(), "resolve-")));
  const closed = [];
  const asked = [];
  try {
    for (const at of group) {
      const [, what, first, rest] = /^(\w+) (\S+) ?(.*)$/.exec(lines[at]);
      const path = join(root, first);
      if (what === "file" || what === "closed") {
        mkdirSync(dirname(path), { recursive: true });
        writeFileSync(path, rest);
        if (what === "closed") closed.push(path);
      } else if (what === "dir") {
        mkdirSync(path, { recursive: true });
      } else if (what === "link") {
        mkdirSync(dirname(path), { recursive: true });
        symlinkSync(rest, path);
      } else {
        const [, name, but = ""] = /^(.*?)(?: =>.*?( but .*)?)?$/.exec(rest);
        asked.push({ at, how: what, from: path, name, but });
      }
    }
    for (const path of closed) chmodSync(path, 0);
    const flags = ["--no-warnings", import.meta.filename, "answer", root];
    const answers = JSON.parse(execFileSync(process.execPath, flags, { input: JSON.stringify(asked), encoding: "utf8" }));
    asked.forEach(({ at, how, from, name, but }, i) => {
      lines[at] = `${how} ${from.slice(root.length + 1)} ${name} => ${answers[i]}${but}`;
    });
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

async function answer(root, questions) {
  const base = `${pathToFileURL(root).href}/`;
  let found;
  registerHooks({
    resolve(specifier, context, next) {
      if (!specifier.startsWith("question:")) return next(specifier, context);
      const { from, name } = questions[+specifier.slice("question:".length)];
      const { url, format } = next(name, { ...context, parentURL: pathToFileURL(from).href });
      found = url.startsWith(base) ? `${url.slice(base.length)} ${format ?? "unsaid"}` : url;
      throw new Error("asked, not loaded");
    },
  });
  const answers = [];
  for (const [i, { how, from, name }] of questions.entries()) {
    found = undefined;
    try {
      if (how === "require") {
        const path = createRequire(from).resolve(name);
        found = path.startsWith(root) ? path.slice(root.length + 1) : path;
      } else {
        await import(`question:${i}`);
      }
    } catch (error) {
      found ??= error.code ?? error.name;
    }
    answers.push(found);
  }
  process.stdout.write(JSON.stringify(answers));
}
