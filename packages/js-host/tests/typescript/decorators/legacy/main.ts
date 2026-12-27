import type { Shape } from "./shape.ts";
import { Unused } from "./gone.ts";

const types: string[] = [];
(Reflect as any).metadata = (key: string, type: Function) => (_: object, name: string) => {
  types.push(`${name} ${type?.name}`);
};
function watch(target: object, name: string): void {
  Object.defineProperty(target, name, { set: (value) => types.push(`${name} = ${value}`) });
}
class Watched {
  @watch count: number = 1;
  @watch text: string | null = null;
  @watch shape!: Shape;
}
new Watched();
export const made = types.join(", ");
