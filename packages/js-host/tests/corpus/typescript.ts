// A program as people write them: every declaration here is TypeScript.
type Brand<T, B extends string> = T & { readonly __brand: B };
type UserId = Brand<number, 'user'>;

interface Shape {
  readonly name: string;
  area(): number;
  scale?(by: number): Shape;
}

type Result<T, E = Error> =
  | { ok: true; value: T }
  | { ok: false; error: E };

abstract class Base implements Shape {
  protected static count = 0;
  static readonly all: Shape[] = [];
  declare tag: string;
  abstract readonly name: string;
  abstract area(): number;

  constructor(protected readonly scaleBy: number = 1) {
    Base.count++;
    Base.all.push(this);
  }

  describe(this: Base, unit?: string): string {
    return `${this.name}: ${(this.area() as number).toFixed(2)}${unit ?? ''}`;
  }

  static get total(): number {
    return Base.count;
  }
}

class Circle extends Base {
  readonly name = 'circle' as const;
  #radius: number;

  constructor(radius: number, private label?: string) {
    super(2);
    this.#radius = radius;
  }

  override area(): number {
    return Math.PI * this.#radius ** 2 * this.scaleBy!;
  }

  get title(): string {
    return this.label ?? `<${this.name}>`;
  }
}

class Square extends Base {
  name = 'square';
  constructor(public side: number) {
    super();
  }
  area() { return this.side * this.side * this.scaleBy }
}

const shapes: ReadonlyArray<Base> = [new Circle(1), new Circle(2, 'big'), new Square(3)];
for (const shape of shapes as Base[]) console.log(shape.describe(' m2'));
console.log(Base.total, Base.all.length, (shapes[1] as Circle).title, (<Circle>shapes[0]).title);
console.log(shapes[2]);

enum Level {
  Debug,
  Info = 1 << 2,
  Warn,
  Error = Info | Warn,
  Label = 'level',
  Size = 'four'.length,
}
const enum Flags { None = 0, Read = 1, Write = Read << 1, All = Read | Write }
console.log(Level, Level[4], Level.Warn, Flags.All);

namespace Geometry {
  export interface Point { x: number; y: number }
  export const origin: Point = { x: 0, y: 0 };
  export function distance(a: Point, b: Point = origin): number {
    return Math.hypot(a.x - b.x, a.y - b.y);
  }
  export namespace Units {
    export const metre = 1;
  }
}
namespace Geometry {
  export const far = Geometry.distance({ x: 3, y: 4 });
}
import Units = Geometry.Units;
console.log(Geometry.distance({ x: 6, y: 8 }), Geometry.far, Units.metre);

function parse(text: string): Result<number>;
function parse(text: string, radix: number): Result<number>;
function parse(text: string, radix = 10): Result<number> {
  const value = Number.parseInt(text, radix);
  return Number.isNaN(value)
    ? { ok: false, error: new RangeError(`not a number: ${text}`) }
    : { ok: true, value };
}

function assertOk<T>(result: Result<T>): asserts result is { ok: true; value: T } {
  if (!result.ok) throw (result as { error: Error }).error;
}

const isEven = (n: number): n is number => n % 2 === 0;
const group = <K extends PropertyKey, V>(items: V[], key: (item: V) => K): Map<K, V[]> => {
  const groups = new Map<K, V[]>();
  for (const item of items) {
    const list = groups.get(key(item));
    if (list) list.push(item);
    else groups.set(key(item), [item]);
  }
  return groups;
};

const parsed = parse('ff', 16);
assertOk(parsed);
console.log(parsed.value, group<string, number>([1, 2, 3], n => isEven(n) ? 'even' : 'odd'));
try {
  assertOk(parse('x'));
} catch (error: unknown) {
  if (error instanceof RangeError) console.log(error.message);
}

const settings = { depth: 3, wide: true } satisfies Record<string, number | boolean>;
const pick = <T, K extends keyof T>(from: T, ...keys: K[]): Pick<T, K> =>
  Object.fromEntries(keys.map((key) => [key, from[key]])) as Pick<T, K>;
console.log(pick(settings, 'wide'), settings.depth < 4 && settings.depth > (2));

async function* countTo(end: number): AsyncGenerator<number, void, unknown> {
  for (let i: number = 1; i <= end; i++) yield await Promise.resolve(i);
}
const run = async (): Promise<number[]> => {
  const seen: number[] = [];
  for await (const n of countTo(3)) seen.push(n);
  return seen;
};
run().then((seen: number[]) => console.log(seen, 7 as unknown as UserId));

const last = shapes.at(-1)! as Square
;[last.side].forEach((side?: number) => console.log(side!))
