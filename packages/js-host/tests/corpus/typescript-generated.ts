// Enums, namespaces and parameter properties: what they are when the program runs.
const log: any[] = []; 
enum A { a = 1, b = a << 2, c = b | a, d = `x${a}`, e = 'q' + d, f = 1.5, g, h = -f, i = ~c, 'j k' = 7, l = NaN, m = 1 / 0 }
log.push(A);
enum A { n = 100, o = n + A.b }
log.push(Object.entries(A));
const enum K { x = 5, y = x * 2, z } log.push(K.z, K['y'], [K.x]);
declare enum Gone { q }
enum O { p = Math.max(3, 4), r = p, s = 'abc'.length } log.push(O);
function inner() { enum A { z = 9 } namespace M { export const t = A.z } return [A, M]; } log.push(inner());
class P { constructor(public a = 1, private readonly b = a + 1, protected c?: string) { log.push([a, b, c]); } } log.push(new P(3));
class Q extends P { z = 1; constructor(public d: number, ...rest: any[]) { const t = d * 2; super(t); this.z += d; } } log.push(new Q(4));
class S { constructor(private s: number) { 'x'; return { swapped: s } as any } } log.push(new S(3));
class X1 { static s = 1 } namespace X1 { export const t = X1.s + 1 } log.push(X1.t);
function fn() { return fn.v } namespace fn { export let v = 3 } fn.v = 4; log.push(fn());
enum En { a } namespace En { export function parse(s: string) { return En[s as any] } } log.push(En.parse('a'));
namespace N.O2.P2 { export const deep = 1 } log.push(N);
namespace Alias { export import Z = N.O2; export namespace Y { export type T = 1 } } log.push(Alias.Z.P2.deep, Object.keys(Alias));
namespace Cl { export class A1 { static make() { return new A1 } } export abstract class B1 extends A1 { } export enum E1 { v = 1 } export const val = E1.v } log.push(Cl.A1.make(), Cl.val, Object.keys(Cl));
namespace Asy { export async function f() { return 1 } export async function* g() { } } log.push(Object.keys(Asy));
let sw = 1; switch (sw) { case 1: enum InCase { a = 4 } log.push(InCase.a) }
{ enum Block { a = 3 } log.push(Block) }
namespace Sh { const a = 1; export const { b, ...rest } = { b: a, c: 2, d: 3 }; export const [x = 5, ...ys] = [undefined, 1, 2]; } log.push(Sh);
namespace W { export let c = 1; export const inc = () => ++c; export function self() { return W.c } }
W.inc(); W.c = 9; log.push(W.inc(), W.self(), { ...W }.c);
namespace W { export const again = W.c } log.push(W.again);
enum B { y = A.b, z, q = -1, r, s = 1e3, t = 0x10, u = 5 % 3, v = 2 ** 3, w = 7 >>> 1, xx = +'3' } log.push(B);
namespace Late { log.push(typeof (Late as any).late); export function late() {} }
class Order { x = 1; constructor(private y = 3, public readonly z = 4) { } } log.push(Object.keys(new Order()));
for (const x of log) console.log(x);
