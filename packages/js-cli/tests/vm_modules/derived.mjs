const makers = [
  () => eval("import('./near.mjs')"),
  () => (0, eval)("import('./near.mjs')"),
  () => Function("return import('./near.mjs')")(),
  () => eval("() => import('./near.mjs')")(),
  () => eval("eval(\"import('./near.mjs')\")"),
  () => Object.getPrototypeOf(async () => {}).constructor("return import('./near.mjs')")(),
];
Promise.all(makers.map((make) => make())).then((all) => console.log(...all.map(({ how }) => typeof how)));
