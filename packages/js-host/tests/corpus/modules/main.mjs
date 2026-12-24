// Static and dynamic imports, cycles, live bindings and import.meta.
import def, { count, increment, default as same } from './lib.mjs';
import * as lib from './lib.mjs';
import data from './data.json' with { type: 'json' };
import { a } from './cycle-a.mjs';
import './typed/index.js';
import { shared as one } from './lib.mjs?one';
export const own = 1;
console.log(def, same === def, count);
increment();
console.log(count, lib.count, lib);
console.log(data);
console.log(a());
console.log(one === lib.shared, (await import('./lib.mjs')) === lib);
console.log(import.meta.url.endsWith('/modules/main.mjs'), import.meta.filename.endsWith('main.mjs'), import.meta.dirname.endsWith('modules'), import.meta.main);
console.log(import.meta.resolve('./x/../y.mjs').endsWith('/modules/y.mjs'), this);
console.log((await import('./data.json', { with: { type: 'json' } })).default === data);
import('./main.mjs').then((main) => console.log(main.own));
for (const bad of ['./missing.mjs', './throws.mjs', './throws.mjs']) {
  try { await import(bad); } catch (e) { console.log(e instanceof Error, e.message.includes('missing.mjs') || e.message); }
}
try { await import('./broken.mjs'); } catch (e) { console.log(e.name); }
try { await import('./broken.mjs'); } catch (e) { console.log(e.name); }
try { await import('./no-export.mjs'); } catch (e) { console.log(e.name); }
try { await import('./needs-missing.mjs'); } catch (e) { console.log(e instanceof Error); }
try { await import('./needs-missing.mjs'); } catch (e) { console.log(e instanceof Error); }
try { lib.count = 5; } catch (e) { console.log(e.name); }
const slept = await new Promise((r) => setTimeout(r, 5, 'awaited'));
console.log(slept, [1, 2].at(-1));
