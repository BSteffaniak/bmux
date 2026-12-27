// No tsconfig.json: decorators of JavaScript, and fields are defined.
import { made } from "./legacy/main.ts";
import { Plain } from "./legacy/plain.ts";

function say(_: unknown, context: ClassFieldDecoratorContext | ClassDecoratorContext): void {
  console.log(context.kind, context.name);
}
class Base {
  set a(value: number) {
    console.log("set");
  }
}
@say
export class Standard extends Base {
  @say a: number = 1;
  accessor b = 2;
}
console.log(Object.keys(new Standard()), made, Object.keys(new Plain()));
