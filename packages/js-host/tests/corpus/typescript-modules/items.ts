import { label } from './shared.mts';

export type Kind = 'a' | 'b';
export interface Item { kind: Kind; name: string }
export enum Status { Open = 'open', Done = 'done' }
export const items: Item[] = [
  { kind: 'a', name: label },
  { kind: 'b', name: 'two' },
];
