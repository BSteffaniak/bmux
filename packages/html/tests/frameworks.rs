//! Real framework builds run unmodified against every enabled DOM backend: a
//! TodoMVC-style app in React 18 (UMD production builds), Preact (ES modules
//! through an import map) and Vue 3 (the global build with its template
//! compiler), driven through host input (typing, Enter, clicks on checkboxes
//! and filter links with hash routing), plus a React Router-style app that
//! navigates with `history.pushState` and back. Assertions read both the DOM
//! and the laid-out text. Bundles are the exact npm releases in
//! `tests/libraries/`.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bmux_html::models::{CellPoint, InputEvent, LayoutSnapshot, Modifiers, PagePolicy, Viewport};
use bmux_html::{AssetRequest, HtmlEngine};

pub(crate) const LIBRARIES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/libraries");
pub(crate) const BASE: &str = "https://todo.test/app/";
pub(crate) const VIEWPORT: Viewport = Viewport::new(80, 40);

pub(crate) fn libraries(request: &AssetRequest) -> Option<Vec<u8>> {
    let file = match request.relative_path.as_deref()? {
        "react.js" => "react-18.3.1.production.min.js",
        "react-dom.js" => "react-dom-18.3.1.production.min.js",
        "vue.js" => "vue-3.5.13.global.prod.js",
        "preact.mjs" => "preact-10.24.3.mjs",
        "preact-hooks.mjs" => "preact-hooks-10.24.3.mjs",
        _ => return None,
    };
    std::fs::read(format!("{LIBRARIES}/{file}")).ok()
}

pub(crate) fn eval(document: &bmux_html::Document, source: &str) -> String {
    document.evaluate(source).expect("evaluate")
}

/// Run due timers and frames until nothing is scheduled.
pub(crate) fn settle(document: &bmux_html::Document, clock: &mut u64) {
    for _ in 0..500 {
        *clock += 1;
        document.tick(Duration::from_millis(*clock)).unwrap();
        match document.next_wake().unwrap() {
            Some(wake) if wake <= Duration::from_millis(*clock + 50) => {}
            _ => break,
        }
    }
}

/// The painted text, one line per row, each cluster at its column.
pub(crate) fn painted(snapshot: &LayoutSnapshot) -> String {
    let mut rows: BTreeMap<u32, BTreeMap<u32, String>> = BTreeMap::new();
    for run in &snapshot.runs {
        for cluster in &run.clusters {
            rows.entry(run.origin.row).or_default().insert(
                run.origin.col + cluster.offset,
                run.cluster_text(cluster).to_string(),
            );
        }
    }
    rows.into_values()
        .map(|row| {
            let mut line = String::new();
            let mut col = 0;
            for (at, text) in row {
                while col < at {
                    line.push(' ');
                    col += 1;
                }
                col += u32::try_from(bmux_cell_geometry::display_width(&text)).unwrap_or(1);
                line.push_str(&text);
            }
            line.trim_end().to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first cell of the `index`th element matching `selector` in the latest
/// layout.
pub(crate) fn cell_of(document: &bmux_html::Document, selector: &str, index: usize) -> CellPoint {
    let selector = selector.to_string();
    document
        .with_page(move |hosted| {
            let page = hosted.page.borrow();
            let nodes = page.query_selector_all(&selector).expect("selector");
            let node = *nodes
                .get(index)
                .unwrap_or_else(|| panic!("no {selector} #{index}"));
            let rect = page.node_rect(node).expect("laid out");
            CellPoint::new(rect.col, rect.row)
        })
        .unwrap()
}

pub(crate) fn node_of(document: &bmux_html::Document, selector: &str) -> bmux_html::models::NodeId {
    let selector = selector.to_string();
    document
        .with_page(move |hosted| {
            hosted
                .page
                .borrow()
                .query_selector_all(&selector)
                .expect("selector")[0]
        })
        .unwrap()
}

pub(crate) struct App<'a> {
    pub(crate) document: bmux_html::Document,
    pub(crate) clock: u64,
    pub(crate) name: &'a str,
}

impl App<'_> {
    pub(crate) fn layout(&self) -> String {
        painted(&self.document.layout(VIEWPORT))
    }

    pub(crate) fn settle(&mut self) {
        settle(&self.document, &mut self.clock);
        let _ = self.document.layout(VIEWPORT);
    }

    pub(crate) fn click(&mut self, selector: &str, index: usize) {
        let _ = self.document.layout(VIEWPORT);
        let point = cell_of(&self.document, selector, index);
        self.document.dispatch(InputEvent::Click { point }).unwrap();
        self.settle();
    }

    pub(crate) fn type_todo(&mut self, text: &str) {
        let input = node_of(&self.document, ".new-todo");
        self.document
            .dispatch(InputEvent::Focus { node: Some(input) })
            .unwrap();
        self.document
            .dispatch(InputEvent::Text {
                text: text.to_string(),
            })
            .unwrap();
        self.settle();
        self.document
            .dispatch(InputEvent::Key {
                key: "Enter".to_string(),
                modifiers: Modifiers::default(),
            })
            .unwrap();
        self.settle();
    }

    pub(crate) fn items(&self) -> String {
        eval(
            &self.document,
            "Array.from(document.querySelectorAll('.todo-list li')).map((li) => (li.classList.contains('completed') ? 'x ' : '- ') + li.querySelector('label').textContent).join(' | ')",
        )
    }

    pub(crate) fn count(&self) -> String {
        eval(
            &self.document,
            "document.querySelector('.todo-count').textContent.trim()",
        )
    }

    pub(crate) fn errors(&self) -> Vec<String> {
        self.document
            .take_console()
            .unwrap()
            .into_iter()
            .filter(|m| m.level == bmux_html::models::ConsoleLevel::Error)
            .map(|m| m.text)
            .collect()
    }

    /// The TodoMVC script: add three items, toggle one, filter by hash.
    pub(crate) fn run_todomvc(&mut self) {
        let name = self.name;
        self.settle();
        let first = self.layout();
        assert!(
            first.contains("todos"),
            "{name}: initial render:\n{first}\n{:?}",
            self.errors()
        );
        assert_eq!(self.items(), "", "{name}");

        for todo in ["Buy milk", "Walk dog", "Write tests"] {
            self.type_todo(todo);
        }
        assert_eq!(
            self.items(),
            "- Buy milk | - Walk dog | - Write tests",
            "{name}: {:?}",
            self.errors()
        );
        assert_eq!(self.count(), "3 items left", "{name}");
        assert_eq!(
            eval(&self.document, "document.querySelector('.new-todo').value"),
            "",
            "{name}: the input clears"
        );

        self.click(".todo-list li .toggle", 1);
        assert_eq!(
            self.items(),
            "- Buy milk | x Walk dog | - Write tests",
            "{name}: {:?}",
            self.errors()
        );
        assert_eq!(self.count(), "2 items left", "{name}");
        let text = self.layout();
        assert!(
            text.contains("2 items left") && text.contains("Walk dog"),
            "{name}:\n{text}"
        );

        self.click(".filters a", 1);
        assert_eq!(eval(&self.document, "location.hash"), "#/active", "{name}");
        assert_eq!(
            self.items(),
            "- Buy milk | - Write tests",
            "{name}: {:?}",
            self.errors()
        );
        let text = self.layout();
        assert!(
            text.contains("Buy milk") && !text.contains("Walk dog"),
            "{name}: active:\n{text}"
        );

        self.click(".filters a", 2);
        assert_eq!(self.items(), "x Walk dog", "{name}");
        let text = self.layout();
        assert!(
            text.contains("Walk dog") && !text.contains("Buy milk"),
            "{name}: completed:\n{text}"
        );

        self.click(".filters a", 0);
        assert_eq!(
            self.items(),
            "- Buy milk | x Walk dog | - Write tests",
            "{name}"
        );
        assert_eq!(
            self.document.location().unwrap(),
            format!("{BASE}#/"),
            "{name}"
        );
        let errors = self.errors();
        assert!(errors.is_empty(), "{name}: {errors:?}");
    }

    /// The router script: render, navigate with links, then go back twice.
    pub(crate) fn run_router(&mut self) {
        self.settle();
        let text = self.layout();
        assert!(text.contains("Home page"), "{text}\n{:?}", self.errors());
        self.click("nav a", 1);
        assert_eq!(eval(&self.document, "location.pathname"), "/app/about");
        assert_eq!(
            self.document.location().unwrap(),
            "https://todo.test/app/about"
        );
        assert!(self.layout().contains("About page"), "{}", self.layout());
        self.click("nav a", 2);
        assert!(
            self.layout().contains("User 42 profile"),
            "{}",
            self.layout()
        );
        assert_eq!(
            eval(
                &self.document,
                "[history.length, history.state.to, document.title].join()"
            ),
            "3,/app/users/42,Router /app/users/42"
        );
        eval(&self.document, "history.back()");
        self.settle();
        assert!(self.layout().contains("About page"), "{}", self.layout());
        eval(&self.document, "history.go(-1)");
        self.settle();
        assert!(self.layout().contains("Home page"), "{}", self.layout());
        assert_eq!(self.document.location().unwrap(), BASE);
        assert!(self.document.take_activations().unwrap().is_empty());
        let errors = self.errors();
        assert!(errors.is_empty(), "{errors:?}");
    }
}

pub(crate) const FOOTER_NOTE: &str = "<p>Double-click to edit a todo</p>";

pub(crate) const REACT_TODO: &str = r#"<!doctype html><html><head><title>React TodoMVC</title></head><body>
<div id="root"></div>
<script src="react.js"></script>
<script src="react-dom.js"></script>
<script>
  const e = React.createElement;
  const filterOf = () => { const h = location.hash.replace(/^#\/?/, ''); return h === 'active' || h === 'completed' ? h : 'all'; };
  function Item({ todo, onToggle }) {
    return e('li', { className: todo.done ? 'completed' : '' },
      e('input', { className: 'toggle', type: 'checkbox', checked: todo.done, onChange: () => onToggle(todo.id) }),
      e('label', null, todo.title));
  }
  function App() {
    const [todos, setTodos] = React.useState([]);
    const [text, setText] = React.useState('');
    const [filter, setFilter] = React.useState(filterOf);
    React.useEffect(() => {
      const onHash = () => setFilter(filterOf());
      window.addEventListener('hashchange', onHash);
      return () => window.removeEventListener('hashchange', onHash);
    }, []);
    const visible = todos.filter((t) => filter === 'all' || (filter === 'active') === !t.done);
    const left = todos.filter((t) => !t.done).length;
    const toggle = (id) => setTodos((all) => all.map((t) => (t.id === id ? { ...t, done: !t.done } : t)));
    return e('section', { className: 'todoapp' },
      e('header', { className: 'header' },
        e('h1', null, 'todos'),
        e('input', { className: 'new-todo', placeholder: 'What needs to be done?', value: text,
          onChange: (ev) => setText(ev.target.value),
          onKeyDown: (ev) => {
            if (ev.key === 'Enter' && text.trim()) {
              setTodos((all) => all.concat({ id: all.length + 1, title: text.trim(), done: false }));
              setText('');
            }
          } })),
      e('ul', { className: 'todo-list' }, visible.map((t) => e(Item, { key: t.id, todo: t, onToggle: toggle }))),
      e('footer', { className: 'footer' },
        e('span', { className: 'todo-count' }, left + (left === 1 ? ' item' : ' items') + ' left'),
        e('ul', { className: 'filters' }, ['all', 'active', 'completed'].map((f) =>
          e('li', { key: f }, e('a', { href: f === 'all' ? '#/' : '#/' + f, className: f === filter ? 'selected' : '' }, f))))));
  }
  ReactDOM.createRoot(document.getElementById('root')).render(e(App));
</script>
FOOTER</body></html>"#;

pub(crate) const PREACT_TODO: &str = r#"<!doctype html><html><head><title>Preact TodoMVC</title>
<script type="importmap">{"imports": {"preact": "./preact.mjs", "preact/hooks": "./preact-hooks.mjs"}}</script>
</head><body>
<div id="root"></div>
<script type="module">
  import { h, render } from 'preact';
  import { useState, useEffect } from 'preact/hooks';
  const filterOf = () => { const x = location.hash.replace(/^#\/?/, ''); return x === 'active' || x === 'completed' ? x : 'all'; };
  function App() {
    const [todos, setTodos] = useState([]);
    const [text, setText] = useState('');
    const [filter, setFilter] = useState(filterOf());
    useEffect(() => {
      const onHash = () => setFilter(filterOf());
      addEventListener('hashchange', onHash);
      return () => removeEventListener('hashchange', onHash);
    }, []);
    const visible = todos.filter((t) => filter === 'all' || (filter === 'active') === !t.done);
    const left = todos.filter((t) => !t.done).length;
    return h('section', { class: 'todoapp' },
      h('header', { class: 'header' },
        h('h1', null, 'todos'),
        h('input', { class: 'new-todo', placeholder: 'What needs to be done?', value: text,
          onInput: (ev) => setText(ev.currentTarget.value),
          onKeyDown: (ev) => {
            if (ev.key === 'Enter' && text.trim()) {
              setTodos(todos.concat({ id: todos.length + 1, title: text.trim(), done: false }));
              setText('');
            }
          } })),
      h('ul', { class: 'todo-list' }, visible.map((t) =>
        h('li', { key: t.id, class: t.done ? 'completed' : '' },
          h('input', { class: 'toggle', type: 'checkbox', checked: t.done,
            onChange: () => setTodos(todos.map((x) => (x.id === t.id ? { ...x, done: !x.done } : x))) }),
          h('label', null, t.title)))),
      h('footer', { class: 'footer' },
        h('span', { class: 'todo-count' }, left + (left === 1 ? ' item' : ' items') + ' left'),
        h('ul', { class: 'filters' }, ['all', 'active', 'completed'].map((f) =>
          h('li', null, h('a', { href: f === 'all' ? '#/' : '#/' + f, class: f === filter ? 'selected' : '' }, f))))));
  }
  render(h(App), document.getElementById('root'));
</script>
FOOTER</body></html>"#;

pub(crate) const VUE_TODO: &str = r##"<!doctype html><html><head><title>Vue TodoMVC</title></head><body>
<section id="app" class="todoapp">
  <header class="header">
    <h1>todos</h1>
    <input class="new-todo" placeholder="What needs to be done?" v-model="text" @keyup.enter="add">
  </header>
  <ul class="todo-list">
    <li v-for="todo in visible" :key="todo.id" :class="{ completed: todo.done }">
      <input class="toggle" type="checkbox" v-model="todo.done">
      <label>{{ todo.title }}</label>
    </li>
  </ul>
  <footer class="footer">
    <span class="todo-count">{{ left }} {{ left === 1 ? 'item' : 'items' }} left</span>
    <ul class="filters">
      <li v-for="f in ['all', 'active', 'completed']"><a :href="f === 'all' ? '#/' : '#/' + f" :class="{ selected: filter === f }">{{ f }}</a></li>
    </ul>
  </footer>
</section>
<script src="vue.js"></script>
<script>
  const filterOf = () => { const x = location.hash.replace(/^#\/?/, ''); return x === 'active' || x === 'completed' ? x : 'all'; };
  Vue.createApp({
    data: () => ({ todos: [], text: '', filter: filterOf() }),
    computed: {
      visible() { return this.todos.filter((t) => this.filter === 'all' || (this.filter === 'active') === !t.done); },
      left() { return this.todos.filter((t) => !t.done).length; },
    },
    methods: {
      add() {
        const title = this.text.trim();
        if (title) this.todos.push({ id: this.todos.length + 1, title, done: false });
        this.text = '';
      },
    },
    mounted() { window.addEventListener('hashchange', () => { this.filter = filterOf(); }); },
  }).mount('#app');
</script>
FOOTER</body></html>"##;

pub(crate) const ROUTER: &str = r#"<!doctype html><html><head><title>Router</title></head><body>
<div id="root"></div>
<script src="react.js"></script>
<script src="react-dom.js"></script>
<script>
  // A BrowserRouter in the style of React Router: location in an external
  // store fed by pushState and popstate, links that intercept clicks.
  const e = React.createElement;
  const listeners = new Set();
  const notify = () => listeners.forEach((l) => l());
  window.addEventListener('popstate', notify);
  const subscribe = (l) => { listeners.add(l); return () => listeners.delete(l); };
  const usePath = () => React.useSyncExternalStore(subscribe, () => location.pathname);
  const navigate = (to) => { history.pushState({ to }, '', to); notify(); };
  function Link({ to, children }) {
    return e('a', { href: to, onClick: (ev) => {
      if (ev.button !== 0 || ev.metaKey || ev.ctrlKey || ev.shiftKey || ev.altKey) return;
      ev.preventDefault();
      navigate(to);
    } }, children);
  }
  const pages = {
    '/app/': () => e('h2', null, 'Home page'),
    '/app/about': () => e('h2', null, 'About page'),
    '/app/users/42': () => e('h2', null, 'User 42 profile'),
  };
  function Router() {
    const path = usePath();
    const Page = pages[path] || (() => e('h2', null, 'Not found: ' + path));
    React.useEffect(() => { document.title = 'Router ' + path; }, [path]);
    return e('div', null,
      e('nav', null, e(Link, { to: '/app/' }, 'Home'), ' ', e(Link, { to: '/app/about' }, 'About'), ' ', e(Link, { to: '/app/users/42' }, 'User')),
      e('main', null, e(Page)));
  }
  ReactDOM.createRoot(document.getElementById('root')).render(e(Router));
</script></body></html>"#;

macro_rules! framework_suite {
    ($name:ident, $engine:expr) => {
        mod $name {
            use super::*;

            fn open(name: &str, source: &str) -> App<'static> {
                let engine: HtmlEngine = $engine;
                let source = source.replace("FOOTER", FOOTER_NOTE);
                let document = engine
                    .with_resolver(Arc::new(libraries))
                    .load(&source, Some(BASE), PagePolicy::default())
                    .expect("load");
                let name: &'static str = Box::leak(name.to_string().into_boxed_str());
                App {
                    document,
                    clock: 0,
                    name,
                }
            }

            #[test]
            fn react_18_todomvc() {
                open("react", REACT_TODO).run_todomvc();
            }

            #[test]
            fn preact_todomvc_from_es_modules() {
                open("preact", PREACT_TODO).run_todomvc();
            }

            #[test]
            fn vue_3_todomvc() {
                open("vue", VUE_TODO).run_todomvc();
            }

            #[test]
            fn react_router_style_push_state_navigation() {
                open("router", ROUTER).run_router();
            }
        }
    };
}

#[cfg(feature = "simulator")]
framework_suite!(simulator, HtmlEngine::simulator());

#[cfg(feature = "native")]
framework_suite!(native, HtmlEngine::native());
