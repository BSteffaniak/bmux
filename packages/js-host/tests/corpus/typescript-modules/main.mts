import type { Item } from './items.ts';
import { items, type Kind, Status } from './items.ts';
import * as shared from './shared.mts';
import data from './data.json' with { type: 'json' };

const kinds: Kind[] = items.map((item: Item) => item.kind);
console.log(kinds, Status.Done, shared.label satisfies string, data.name as string);
const later: typeof import('./shared.mts') = await import('./shared.mts');
console.log(later === shared, import.meta.filename.endsWith('main.mts'));
export type { Item };
