// What `process.env` stores for a value: its text, as Node does. With `descriptor`, the variable is
// defined rather than set, which only takes what makes a plain property.
(function (natives, require) {
  "use strict";
  return (name, value, descriptor) => {
    const refused = descriptor === undefined || (descriptor.configurable && descriptor.writable && descriptor.enumerable && "value" in descriptor) ? undefined
      : descriptor.get || descriptor.set ? "'process.env' does not accept an accessor(getter/setter) descriptor"
        : "'process.env' only accepts a configurable, writable, and enumerable data descriptor";
    if (refused) throw require("internal/errors").fail(TypeError, "ERR_INVALID_OBJECT_DEFINE_PROPERTY", refused);
    if (typeof name === "symbol") value = name;
    // (A symbol throws. A text stays the same one, which is compared faster with itself.)
    return typeof value === "string" ? value : `${value}`;
  };
})
