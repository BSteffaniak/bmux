import { word } from './modules/cycle-a.mjs';
console.log(word, new URL(import.meta.url).pathname.split('/').at(-1), import.meta.filename.split(/[\\/]/).at(-1));
