// Names that a compiler or bundler understands.
import { a } from './a.js';
import { b } from './b';
import { c } from './c.mjs';
import { library } from './library';
import { both } from './both.js';
import { old } from './old.js?query';
import type { Gone } from './gone';
const used: Gone | string = a;
console.log(used, b, c, library, both, old, (await import('./b')).b);
