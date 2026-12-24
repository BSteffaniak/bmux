// No package.json says what this is; only a module can contain it.
import { word } from './modules/cycle-a.mjs';
console.log(word, await Promise.resolve('top-level await'));
export {};
