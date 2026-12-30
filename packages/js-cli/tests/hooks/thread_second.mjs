import { writeSync } from "node:fs";
export const resolve = (name, context, next) => {
  if (name.includes("parting")) writeSync(1, `  second ${name}\n`);
  return next(name);
};
