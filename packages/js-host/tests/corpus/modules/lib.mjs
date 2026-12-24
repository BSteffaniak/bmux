console.log('lib runs', import.meta.main, new URL(import.meta.url).search);
export let count = 0;
export function increment() { count++; }
export const shared = {};
export default class Lib {}
