// `using` with types, at the top level of a module.
interface Named { name: string }
class Resource implements Named, Disposable {
  constructor(readonly name: string, private log: string[] = []) {}
  [Symbol.dispose](): void { console.log("dispose", this.name); }
}
using a: Resource = new Resource("a"), b = new Resource("b") as Named & Disposable;
await using c: AsyncDisposable = { async [Symbol.asyncDispose](): Promise<void> { await 0; console.log("dispose c"); } };
for (using each of [new Resource("each")] satisfies Resource[]) console.log(each.name);
for (await using each of [null, new Resource("other")]) console.log(each?.name);
export const names: string[] = [a.name, b.name];
console.log("body", names.join(), typeof c);
