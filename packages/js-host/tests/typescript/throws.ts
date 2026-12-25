interface Props { a: string }
function fail(props: Props): never {
  const text = props.a as string; throw new TypeError(text);
}
fail({ a: 'where' });
