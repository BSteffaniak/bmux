// The error that says why a test failed: `cause` is what was thrown.
(function (natives, require) {
  "use strict";
  const { inspect } = require("internal/inspect");
  const isObject = (value) => value !== null && typeof value === "object";
  const isError = (value) => natives.typeOf(value) === "Error" || value instanceof Error;
  const own = new WeakSet();

  function textOf(cause) {
    if (typeof cause === "string") return cause;
    if (isObject(cause) && typeof cause.message === "string") return cause.message;
    return inspect(cause);
  }
  function failure(cause, failureType) {
    const error = new Error(textOf(cause));
    own.add(error);
    error.code = "ERR_TEST_FAILURE";
    error.failureType = failureType;
    error.cause = cause;
    // Where it was made tells nobody anything.
    error.stack = `Error [ERR_TEST_FAILURE]: ${error.message}`;
    return error;
  }
  return { failure, isFailure: (error) => isObject(error) && own.has(error), isError };
})
