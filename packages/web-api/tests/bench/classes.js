// Classes: class hierarchies with constructors calling super, overridden and
// super-calling methods, getters and setters, static members, private fields
// and methods, instanceof checks and polymorphic call sites, in the shape of
// component and model libraries; written for this harness.
(function () {
  class Shape {
    #id;
    static count = 0;
    constructor(name) {
      this.name = name;
      this.#id = Shape.count++;
    }
    get id() { return this.#id; }
    area() { return 0; }
    describe() { return this.name + ':' + Math.round(this.area()); }
  }
  class Rect extends Shape {
    constructor(w, h) { super('rect'); this.w = w; this.h = h; }
    area() { return this.w * this.h; }
    get perimeter() { return 2 * (this.w + this.h); }
  }
  class Square extends Rect {
    constructor(s) { super(s, s); this.name = 'square'; }
    describe() { return '[' + super.describe() + ']'; }
  }
  class Circle extends Shape {
    #r;
    constructor(r) { super('circle'); this.#r = r; }
    get r() { return this.#r; }
    set r(v) { this.#r = v < 0 ? 0 : v; }
    #scaled(k) { return this.#r * k; }
    area() { return Math.PI * this.#scaled(this.#r); }
  }
  class Model {
    constructor(attrs) { this.attrs = Object.assign({}, attrs); this.listeners = []; this.version = 0; }
    get(key) { return this.attrs[key]; }
    set(key, value) {
      if (this.attrs[key] === value) return false;
      this.attrs[key] = value;
      this.version++;
      for (const l of this.listeners) l(key, value);
      return true;
    }
    on(fn) { this.listeners.push(fn); return this; }
    static from(json) { return new this(JSON.parse(json)); }
  }
  class Todo extends Model {
    toggle() { return this.set('done', !this.get('done')); }
    get label() { return (this.get('done') ? 'x ' : '- ') + this.get('title'); }
  }

  let total = 0;
  for (let round = 0; round < 40; round++) {
    const shapes = [];
    for (let i = 0; i < 2000; i++) {
      switch (i % 3) {
        case 0: shapes.push(new Rect(i % 17, i % 13)); break;
        case 1: shapes.push(new Square(i % 11)); break;
        default: shapes.push(new Circle(i % 7));
      }
    }
    for (const s of shapes) {
      total += s.area() | 0;
      if (s instanceof Rect) total += s.perimeter;
      if (s instanceof Circle) { s.r = s.r - 1; total += s.r; }
      total = (total + s.describe().length + s.id) % 1000000007;
    }
    let changes = 0;
    const todos = [];
    for (let i = 0; i < 300; i++) {
      const t = Todo.from('{"title":"task ' + i + '","done":false}');
      t.on(() => { changes++; });
      todos.push(t);
    }
    for (let i = 0; i < todos.length; i += 2) todos[i].toggle();
    for (const t of todos) total = (total + t.label.length + t.version) % 1000000007;
    total += changes;
  }
  return String(total + Shape.count);
})();
