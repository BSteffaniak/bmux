// Packages: what their package.json offers, what the program calls its own, and errors.
import exported, { url } from 'exported';
import { part } from 'exported/parts/one';
import * as again from './lib/plain.js?again';
import start from 'main-only';
import file from '@scope/pkg/deep/file.js';
import detected from 'detected';
import data from 'exported/data' with { type: 'json' };
import plain from '#lib/plain';
import dep from '#dep';
import { name, self } from 'app';
console.log(exported, part, start, file, detected, data, plain);
console.log(dep === exported, name, self.name, globalThis.loads);
console.log(again.default === plain, import.meta.resolve('fs'), import.meta.resolve('https://example.com/a.js'));
console.log(url.endsWith('/node_modules/exported/module.js'));
const directory = new URL('.', import.meta.url).href;
for (const specifier of [
  'missing', '@scope/missing', 'inner', 'main-only/lib/start', '@scope/pkg', '@scope', 'exported/none',
  'exported/parts/../wrong', 'exported/out', 'broken', '#none', '#lib/none', 'app/hidden', './lib', './none.js', 'node:none',
]) {
  let resolved;
  try {
    resolved = import.meta.resolve(specifier).replace(directory, '');
  } catch (error) {
    resolved = error.code;
  }
  const failed = await import(specifier).then(() => 'loaded', (e) => [e.name, e.code]);
  console.log(specifier, resolved, ...failed);
}
