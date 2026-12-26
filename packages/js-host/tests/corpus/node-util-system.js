// What `util` says about errors and signals of the system.
const util = require("util");
const show = (...fs) => {
  for (const f of fs) {
    try { console.log(f()); } catch (error) { console.log(`${error.name} ${error.code}: ${error.message}`); }
  }
};

console.log(util.getSystemErrorName(-2), util.getSystemErrorMessage(-13), util.getSystemErrorMap().size, util.convertProcessSignalToExitCode("SIGINT"));
show(() => util.getSystemErrorName(5), () => util.getSystemErrorName("x"), () => util.convertProcessSignalToExitCode("x").length);
const failed = util._errnoException(-2, "open", "x");
console.log(failed.message, Object.entries(failed), Object.entries(util._exceptionWithHostPort(-111, "connect", "h", 80, "more")));
