exports["a b"] = 1;
exports["\u2028\"\\"] = 2;
exports.default = 3;
exports.if = 4;
Object.defineProperty(exports, "getter", { enumerable: true, get: function () { return missing.a; } });
if (false) exports.never = 5;
