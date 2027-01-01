// The classes of objects that scripts get and do not make (`NodeList`, `Location`), for scripts
// that ask with `instanceof` or change what all of them do, and those of events that pages make
// (see `interfaces` in the prelude). The objects have the prototypes from the start.
(function (env) {
  "use strict";
  const { kinds, Event, UIEvent, MouseEvent, history, navigator, storages } = env;
  const classes = {};
  for (const name of Object.keys(kinds)) {
    const Class = { [name]: function () { throw new TypeError("Illegal constructor"); } }[name];
    Object.defineProperty(Class, "prototype", { value: kinds[name], writable: false });
    Object.defineProperty(kinds[name], "constructor", { value: Class, writable: true, configurable: true });
    classes[name] = Class;
  }

  // What these have is their class's, which scripts put their own functions into.
  for (const [object, prototype] of [[history, kinds.History], [navigator, kinds.Navigator]]) {
    for (const key of Reflect.ownKeys(object)) {
      const property = Object.getOwnPropertyDescriptor(object, key);
      if (!property.configurable) continue;
      Object.defineProperty(prototype, key, property);
      delete object[key];
    }
  }
  const areas = new WeakMap();
  const areaOf = (storage) => {
    const area = areas.get(storage);
    if (!area) throw new TypeError("Illegal invocation");
    return area;
  };
  for (const { area, storage } of storages) {
    const own = Object.defineProperties({}, Object.getOwnPropertyDescriptors(area));
    areas.set(storage, own).set(area, own);
    for (const key of Object.keys(area)) delete area[key];
  }
  Object.defineProperties(kinds.Storage, Object.getOwnPropertyDescriptors({
    getItem(key) { return areaOf(this).getItem(key); },
    setItem(key, value) { areaOf(this).setItem(key, value); },
    removeItem(key) { areaOf(this).removeItem(key); },
    clear() { areaOf(this).clear(); },
    key(index) { return areaOf(this).key(index); },
    get length() { return areaOf(this).length; },
  }));

  // The class of an event with these fields, which are as `defaults` if its maker says nothing.
  const eventClass = (name, Base, defaults) => {
    const Class = { [name]: class extends Base {
      constructor(type, init) {
        super(type, init);
        for (const key of Object.keys(defaults)) this[key] = init && init[key] !== undefined ? init[key] : defaults[key];
      }
    } }[name];
    Object.defineProperty(Class.prototype, Symbol.toStringTag, { value: name, configurable: true });
    classes[name] = Class;
  };
  eventClass("AnimationEvent", Event, { animationName: "", elapsedTime: 0, pseudoElement: "" });
  eventClass("TransitionEvent", Event, { propertyName: "", elapsedTime: 0, pseudoElement: "" });
  eventClass("MediaQueryListEvent", Event, { media: "", matches: false });
  eventClass("ClipboardEvent", Event, { clipboardData: null });
  eventClass("DragEvent", MouseEvent, { dataTransfer: null });
  eventClass("TextEvent", UIEvent, { data: "" });
  eventClass("BeforeUnloadEvent", Event, { returnValue: "" });
  return classes;
})
