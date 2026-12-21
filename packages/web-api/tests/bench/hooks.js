// Hooks: React-hooks shaped closures. Function components re-render many
// times; every render creates fresh closures (event handlers, effect bodies,
// memo callbacks) over per-component state cells, compares dependency arrays
// and runs effects with cleanups; written for this harness.
(function () {
  let current = null;
  function useState(initial) {
    const c = current;
    const i = c.cursor++;
    if (c.cells.length <= i) c.cells.push({ value: typeof initial === 'function' ? initial() : initial });
    const cell = c.cells[i];
    const set = (next) => {
      const value = typeof next === 'function' ? next(cell.value) : next;
      if (!Object.is(value, cell.value)) { cell.value = value; c.dirty = true; }
    };
    return [cell.value, set];
  }
  function depsChanged(a, b) {
    if (!a || !b || a.length !== b.length) return true;
    for (let i = 0; i < a.length; i++) if (!Object.is(a[i], b[i])) return true;
    return false;
  }
  function useMemo(fn, deps) {
    const c = current;
    const i = c.cursor++;
    const cell = c.cells[i] || (c.cells[i] = { deps: null, value: undefined });
    if (depsChanged(cell.deps, deps)) { cell.value = fn(); cell.deps = deps; }
    return cell.value;
  }
  const useCallback = (fn, deps) => useMemo(() => fn, deps);
  function useEffect(fn, deps) {
    const c = current;
    const i = c.cursor++;
    const cell = c.cells[i] || (c.cells[i] = { deps: null, cleanup: null });
    if (depsChanged(cell.deps, deps)) {
      cell.deps = deps;
      c.effects.push(() => {
        if (cell.cleanup) cell.cleanup();
        cell.cleanup = fn() || null;
      });
    }
  }
  function render(component, props) {
    const prev = current;
    current = component.instance;
    current.cursor = 0;
    current.dirty = false;
    const out = component.fn(props);
    const effects = current.effects;
    current.effects = [];
    current = prev;
    for (const e of effects) e();
    return out;
  }
  function mount(fn) { return { fn, instance: { cells: [], cursor: 0, effects: [], dirty: false } }; }

  let log = 0;
  function TodoItem({ todo, onToggle }) {
    const [hover, setHover] = useState(false);
    const label = useMemo(() => (todo.done ? '[x] ' : '[ ] ') + todo.title, [todo.done, todo.title]);
    const click = useCallback(() => onToggle(todo.id), [todo.id, onToggle]);
    useEffect(() => { log++; return () => { log--; }; }, [label]);
    return { label, click, hover, enter: () => setHover(true), leave: () => setHover(false) };
  }
  function App({ count }) {
    const [todos, setTodos] = useState(() => {
      const list = [];
      for (let i = 0; i < count; i++) list.push({ id: i, title: 'todo ' + i, done: false });
      return list;
    });
    const [filter, setFilter] = useState('all');
    const onToggle = useCallback((id) => {
      setTodos((list) => list.map((t) => (t.id === id ? { ...t, done: !t.done } : t)));
    }, []);
    const visible = useMemo(
      () => todos.filter((t) => filter === 'all' || (filter === 'done') === t.done),
      [todos, filter]
    );
    return { visible, onToggle, setFilter };
  }

  const app = mount(App);
  const items = [];
  let total = 0;
  for (let frame = 0; frame < 400; frame++) {
    const out = render(app, { count: 200 });
    while (items.length < out.visible.length) items.push(mount(TodoItem));
    for (let i = 0; i < out.visible.length; i++) {
      const v = render(items[i], { todo: out.visible[i], onToggle: out.onToggle });
      total = (total + v.label.length) % 1000000007;
      if (i % 50 === frame % 50) v.enter();
    }
    if (frame % 3 === 0) out.onToggle(frame % 200);
    if (frame % 40 === 39) out.setFilter(frame % 80 === 79 ? 'all' : 'done');
  }
  return String(total + ':' + log);
})();
