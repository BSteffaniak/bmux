{
  // Decorators from the last to the first. A member has a key; `place` is null if it is no field.
  apply(decorators, target, key, place) {
    const isClass = arguments.length < 3;
    let result = isClass ? target : place === null ? (place = Object.getOwnPropertyDescriptor(target, key)) : place;
    if (typeof Reflect === "object" && typeof Reflect.decorate === "function") {
      result = Reflect.decorate(decorators, target, key, place);
    } else {
      for (let index = decorators.length - 1; index >= 0; index--) {
        const decorator = decorators[index];
        if (decorator) result = (isClass ? decorator(result) : decorator(target, key, result)) || result;
      }
    }
    if (!isClass && result) Object.defineProperty(target, key, result);
    return result;
  },
  parameter: (index, decorator) => (target, key) => decorator(target, key, index),
  metadata(key, value) {
    if (typeof Reflect === "object" && typeof Reflect.metadata === "function") return Reflect.metadata(key, value);
  },
  type: (value) => typeof value === "function" ? value : Object,
};
