import { SourceTextModule } from "node:vm";
import { inspect } from "node:util";

export const none = () => {};

// What `act` gives, throws, or what its promise does.
export async function how(name, act) {
  let result;
  const why = (error) => `${error?.constructor?.name} ${error?.code} ${error?.message ?? error}`;
  try {
    result = act();
  } catch (error) {
    console.log(name, "threw", why(error));
    return;
  }
  if (!(result instanceof Promise)) {
    console.log(name, "gave", inspect(result, { depth: 4 }));
    return;
  }
  try {
    console.log(name, "resolved", inspect(await result, { depth: 4 }));
  } catch (error) {
    console.log(name, "rejected", why(error), error?.cause === undefined ? "" : `(${error.cause?.message ?? error.cause})`);
  }
}

export async function linked(code, options) {
  const module = new SourceTextModule(code, options);
  await module.link(none);
  return module;
}
