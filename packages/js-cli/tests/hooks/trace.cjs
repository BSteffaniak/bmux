const { registerHooks } = require("module");
const here = require("url").pathToFileURL(`${__dirname}/`).href;
// Paths on Windows look like others.
const slashes = (text) => (process.platform === "win32" ? `${text}`.replaceAll(/\\+(?!")/g, "/") : `${text}`);
const short = (name) => slashes(name).replace(/(?:\[|%5B)eval1?(?:]|%5D)/, "[eval]").replace(here, "F/").replace(`${slashes(__dirname)}/`, "D/");
registerHooks({
  resolve(name, context, next) {
    const result = next(name, context);
    console.log("resolve", short(name), short(context.parentURL), context.conditions[0], short(result.url), result.format);
    return result;
  },
  load(url, context, next) {
    const result = next(url, context);
    console.log("load", short(url), context.format, context.conditions[0], result.format);
    return url.includes("changed") ? { ...result, source: "console.log('changed')" } : result;
  },
});
