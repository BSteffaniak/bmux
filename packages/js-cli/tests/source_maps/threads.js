// The option is for threads too, and for the programs that have it.
const { Worker } = require("worker_threads"), { spawnSync } = require("child_process");
console.log(process.sourceMapsEnabled);
new Worker("console.log('thread', process.sourceMapsEnabled)", { eval: true }).on("exit", () => {
  const { stdout } = spawnSync(process.execPath, [...process.execArgv, "-p", "process.sourceMapsEnabled"], { encoding: "utf8" });
  console.log("program", stdout.trim());
});
