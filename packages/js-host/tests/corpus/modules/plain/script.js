// A classic script importing a module.
var sloppy = 010;
console.log(sloppy, typeof sloppy);
import('../cycle-a.mjs').then((m) => console.log(m.a(), m));
