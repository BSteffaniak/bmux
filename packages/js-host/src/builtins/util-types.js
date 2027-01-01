// Node's `util/types`: what the engine takes an object for, whatever its properties say.
(function (natives, require) {
  "use strict";
  const { typeOf } = natives;
  const is = (...names) => (value) => names.includes(typeOf(value));
  const VIEWS = ["Uint8Array", "Uint8ClampedArray", "Uint16Array", "Uint32Array", "Int8Array", "Int16Array", "Int32Array", "Float16Array", "Float32Array", "Float64Array", "BigInt64Array", "BigUint64Array"];

  const types = {
    isArgumentsObject: is("Arguments"),
    isArrayBuffer: is("ArrayBuffer"),
    isAsyncFunction: is("AsyncFunction", "AsyncGeneratorFunction"),
    isBigIntObject: is("BigInt"),
    isBooleanObject: is("Boolean"),
    isDate: is("Date"),
    isExternal: () => false,
    isGeneratorFunction: is("GeneratorFunction", "AsyncGeneratorFunction"),
    isGeneratorObject: is("Generator"),
    isMap: is("Map"),
    isMapIterator: is("Map Iterator"),
    isModuleNamespaceObject: is("Module"),
    isNativeError: is("Error"),
    isNumberObject: is("Number"),
    isPromise: is("Promise"),
    isProxy: is("Proxy"),
    isRegExp: is("RegExp"),
    isSet: is("Set"),
    isSetIterator: is("Set Iterator"),
    isSharedArrayBuffer: is("SharedArrayBuffer"),
    isStringObject: is("String"),
    isSymbolObject: is("Symbol"),
    isWeakMap: is("WeakMap"),
    isWeakSet: is("WeakSet"),
    isAnyArrayBuffer: is("ArrayBuffer", "SharedArrayBuffer"),
    isBoxedPrimitive: is("Number", "String", "Boolean", "BigInt", "Symbol"),
    isArrayBufferView: ArrayBuffer.isView,
    isDataView: is("DataView"),
    isTypedArray: is(...VIEWS),
  };
  for (const name of VIEWS) types[`is${name}`] = is(name);
  types.isKeyObject = (value) => typeof value === "object" && value !== null && value instanceof require("crypto").KeyObject;
  types.isCryptoKey = () => false;
  return types;
})
