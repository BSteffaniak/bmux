exports.before = 1;
exports.self = import("./imports-itself.cjs").then((m) => console.log("itself", m.before));
