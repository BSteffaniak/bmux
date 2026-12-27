const React = { createElement: (name: string): string => name };
const fail = (when: string) => () => {
  throw new Error(when);
};
class View {
  text: string = <b />; @fail("made") render(): void {}
}
