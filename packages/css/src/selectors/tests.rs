use super::*;
use crate::test_tree::{STEPS, Tree};

fn list(text: &str) -> SelectorList {
    parse_selectors(text, &Namespaces::default()).unwrap_or_else(|e| panic!("{text}: {e}"))
}

fn invalid(text: &str) -> bool {
    parse_selectors(text, &Namespaces::default()).is_err()
}

fn spec(text: &str) -> (u32, u32, u32) {
    list(text).selectors()[0].specificity.parts()
}

fn matches(tree: &Tree, selector: &str, id: &str) -> bool {
    let list = list(selector);
    let element = tree.by_id(id);
    let context = MatchingContext::new(QuirksMode::NoQuirks);
    matches_selector_list(&list, &element, &context)
}

const DOC: &str = "html#html { body#body.main { \
    div#a.x.y[lang=en] { p#p1.first p#p2[title=hello-world] span#s1 p#p3.last } \
    div#b[dir=rtl] { ul#ul { li#l1 li#l2.odd li#l3 li#l4 li#l5 } em#empty } \
    section#c { h1#h1 text!#t } \
} }";

#[test]
fn parses_valid_selectors() {
    for text in [
        "*",
        "div",
        "div.a#b[c]",
        "a > b + c ~ d e",
        "[a=b i]",
        "[a='b' s]",
        "[a|=b]",
        "[a~=b]",
        "[a^=b]",
        "[a$=b]",
        "[a*=b]",
        "[*|a]",
        "[|a]",
        ":is(a, b)",
        ":where(.a, #b)",
        ":not(a, .b > c)",
        ":has(> a, + b, ~ c, d e)",
        ":nth-child(2n+1 of .a, .b)",
        ":nth-last-child(odd)",
        ":nth-of-type(3)",
        ":nth-last-of-type(-n+2)",
        ":first-child:last-child:only-child:first-of-type:last-of-type:only-of-type",
        ":empty:root:scope:defined:target",
        ":link:visited:any-link:hover:active:focus:focus-within:focus-visible",
        ":checked:disabled:enabled:required:optional:placeholder-shown",
        ":lang(en, \"fr-CA\")",
        ":dir(rtl)",
        "::before",
        "a::after",
        "li::marker",
        "input::placeholder",
        "::selection",
        "p:first-line",
        "a:hover::before",
        "::before:hover",
        "::-webkit-scrollbar",
        "& > a",
    ] {
        assert!(!invalid(text), "should parse: {text}");
    }
}

#[test]
fn rejects_invalid_selectors() {
    for text in [
        "",
        "a,",
        ",a",
        "a >",
        "> a",
        "a > > b",
        "#1a",
        ".",
        "[a=]",
        "[a=b x]",
        "[a b]",
        ":unknown",
        ":nth-child(foo)",
        ":not()",
        ":has()",
        ":has(:has(a))",
        ":has(::before)",
        "::before a",
        "::before.a",
        "::unknown",
        "ns|a",
        "a:dir(up)",
    ] {
        assert!(invalid(text), "should fail: {text:?}");
    }
}

#[test]
fn forgiving_lists() {
    // Invalid arguments are dropped from :is() and :where(), but not from :not().
    assert!(!invalid(":is(:unknown, a)"));
    assert!(!invalid(":where(:unknown)"));
    assert!(invalid(":not(:unknown, a)"));
}

#[test]
fn specificity() {
    assert_eq!(spec("*"), (0, 0, 0));
    assert_eq!(spec("li"), (0, 0, 1));
    assert_eq!(spec("ul li"), (0, 0, 2));
    assert_eq!(spec("ul ol+li"), (0, 0, 3));
    assert_eq!(spec("h1 + *[rel=up]"), (0, 1, 1));
    assert_eq!(spec("ul ol li.red"), (0, 1, 3));
    assert_eq!(spec("li.red.level"), (0, 2, 1));
    assert_eq!(spec("#x34y"), (1, 0, 0));
    assert_eq!(spec("#s12:not(FOO)"), (1, 0, 1));
    assert_eq!(spec(".foo :is(.bar, #baz)"), (1, 1, 0));
    assert_eq!(spec(":where(#a, .b) c"), (0, 0, 1));
    assert_eq!(spec(":has(> #a, .b)"), (1, 0, 0));
    assert_eq!(spec(":nth-child(2n of #a, .b)"), (1, 1, 0));
    assert_eq!(spec(":nth-child(2n)"), (0, 1, 0));
    assert_eq!(spec("a::before"), (0, 0, 2));
    assert_eq!(spec("p:first-line"), (0, 0, 2));
}

#[test]
fn simple_matching() {
    let tree = Tree::parse(DOC);
    assert!(matches(&tree, "p", "p1"));
    assert!(matches(&tree, "P", "p1"));
    assert!(matches(&tree, "*", "p1"));
    assert!(matches(&tree, "#p1", "p1"));
    assert!(!matches(&tree, "#P1", "p1"));
    assert!(matches(&tree, ".x.y", "a"));
    assert!(!matches(&tree, ".x.z", "a"));
    assert!(matches(&tree, "div.x#a[lang]", "a"));
}

#[test]
fn attribute_matching() {
    let tree = Tree::parse(DOC);
    assert!(matches(&tree, "[title]", "p2"));
    assert!(matches(&tree, "[title=hello-world]", "p2"));
    assert!(matches(&tree, "[title|=hello]", "p2"));
    assert!(!matches(&tree, "[title|=hell]", "p2"));
    assert!(matches(&tree, "[title^=hel]", "p2"));
    assert!(matches(&tree, "[title$=rld]", "p2"));
    assert!(matches(&tree, "[title*=o-w]", "p2"));
    assert!(!matches(&tree, "[title^='']", "p2"));
    assert!(matches(&tree, "[class~=y]", "a"));
    assert!(!matches(&tree, "[class~='x y']", "a"));
    assert!(!matches(&tree, "[title=HELLO-WORLD]", "p2"));
    assert!(matches(&tree, "[title=HELLO-WORLD i]", "p2"));
    // `lang` and `dir` are case-insensitive HTML attributes by default.
    assert!(matches(&tree, "[lang=EN]", "a"));
    assert!(!matches(&tree, "[lang=EN s]", "a"));
    assert!(matches(&tree, "[DIR=RTL]", "b"));
}

#[test]
fn combinators() {
    let tree = Tree::parse(DOC);
    assert!(matches(&tree, "body p", "p1"));
    assert!(matches(&tree, "html p", "p1"));
    assert!(matches(&tree, "div > p", "p1"));
    assert!(!matches(&tree, "body > p", "p1"));
    assert!(matches(&tree, "#p1 + p", "p2"));
    assert!(!matches(&tree, "#p1 + p", "p3"));
    assert!(matches(&tree, "#p1 ~ p", "p3"));
    assert!(matches(&tree, "p ~ span + p", "p3"));
    assert!(matches(&tree, ".main > div ul > li", "l3"));
    assert!(!matches(&tree, ".main > ul li", "l3"));
    // Backtracking across descendant combinators.
    assert!(!matches(&tree, "div div li", "l1"));
    assert!(matches(&tree, "body div li", "l1"));
    assert!(matches(&tree, "div#b * li", "l1"));
    assert!(matches(&tree, "#a ~ div > ul > li ~ li", "l5"));
}

#[test]
fn structural_pseudo_classes() {
    let tree = Tree::parse(DOC);
    assert!(matches(&tree, "li:first-child", "l1"));
    assert!(matches(&tree, "li:last-child", "l5"));
    assert!(matches(&tree, "li:nth-child(2n+1)", "l3"));
    assert!(!matches(&tree, "li:nth-child(2n+1)", "l2"));
    assert!(matches(&tree, "li:nth-child(odd)", "l5"));
    assert!(matches(&tree, "li:nth-child(even)", "l4"));
    assert!(matches(&tree, "li:nth-child(-n+2)", "l2"));
    assert!(!matches(&tree, "li:nth-child(-n+2)", "l3"));
    assert!(matches(&tree, "li:nth-last-child(1)", "l5"));
    assert!(matches(&tree, "li:nth-last-child(2)", "l4"));
    assert!(matches(&tree, "p:nth-of-type(3)", "p3"));
    assert!(matches(&tree, "p:last-of-type", "p3"));
    assert!(matches(&tree, "span:only-of-type", "s1"));
    assert!(!matches(&tree, "p:only-of-type", "p1"));
    assert!(!matches(&tree, "ul:only-child", "ul"));
    assert!(matches(&tree, "li:nth-child(1 of .odd)", "l2"));
    assert!(!matches(&tree, "li:nth-child(2 of .odd)", "l2"));
    assert!(matches(&tree, "li:nth-last-child(1 of :not(.odd))", "l5"));
    assert!(matches(&tree, ":root", "html"));
    assert!(!matches(&tree, ":root", "body"));
    assert!(matches(&tree, ":empty", "empty"));
    assert!(!matches(&tree, ":empty", "t"));
    assert!(!matches(&tree, ":empty", "ul"));
    assert!(matches(&tree, ":scope", "html"));
}

#[test]
fn logical_pseudo_classes() {
    let tree = Tree::parse(DOC);
    assert!(matches(&tree, ":is(.first, .last)", "p3"));
    assert!(matches(&tree, ":where(div) > :is(p)", "p1"));
    assert!(matches(&tree, "p:not(.first)", "p2"));
    assert!(!matches(&tree, "p:not(.first, [title])", "p2"));
    assert!(matches(&tree, ":not(div *) > p", "p1"));
    assert!(!matches(&tree, ":not(body *) > p", "p1"));
    assert!(matches(&tree, ":is(div *)", "l1"));
    assert!(matches(&tree, "p:is(:unknown, .last)", "p3"));
}

#[test]
fn has_pseudo_class() {
    let tree = Tree::parse(DOC);
    assert!(matches(&tree, "div:has(> p)", "a"));
    assert!(!matches(&tree, "div:has(> li)", "b"));
    assert!(matches(&tree, "div:has(li)", "b"));
    assert!(matches(&tree, "div:has(ul > .odd)", "b"));
    assert!(matches(&tree, "p:has(+ p)", "p1"));
    assert!(!matches(&tree, "p:has(+ p)", "p2"));
    assert!(matches(&tree, "p:has(~ .last)", "p1"));
    assert!(matches(&tree, "div:has(+ div ul)", "a"));
    assert!(!matches(&tree, "div:has(+ div p)", "a"));
    assert!(matches(&tree, "body:has(#t)", "body"));
    assert!(matches(&tree, ":has(> #l3) li", "l1"));
}

#[test]
fn state_lang_and_dir() {
    let mut tree = Tree::parse(DOC);
    let index = tree.by_id("p1").index;
    tree.nodes[index].state = ElementState::HOVER.union(ElementState::FOCUS);
    assert!(matches(&tree, "p:hover:focus", "p1"));
    assert!(!matches(&tree, "p:active", "p1"));
    assert!(matches(&tree, "p:defined", "p2"));
    assert!(matches(&tree, ":lang(en)", "p1"));
    assert!(!matches(&tree, ":lang(fr)", "p1"));
    assert!(matches(&tree, ":lang(\"*\")", "p1"));
    assert!(matches(&tree, ":dir(rtl)", "l1"));
    assert!(matches(&tree, ":dir(ltr)", "p1"));
}

#[test]
fn links() {
    let mut tree = Tree::new();
    let root = tree.add(None, "html", &[]);
    let a = tree.add(Some(root), "a", &[("href", "/x"), ("id", "a")]);
    tree.add(Some(root), "a", &[("id", "anchor")]);
    assert!(matches(&tree, ":link", "a"));
    assert!(matches(&tree, ":any-link", "a"));
    assert!(!matches(&tree, ":visited", "a"));
    assert!(!matches(&tree, ":link", "anchor"));
    tree.nodes[a].state = ElementState::VISITED;
    assert!(matches(&tree, ":visited", "a"));
    assert!(!matches(&tree, ":link", "a"));
}

#[test]
fn namespaces() {
    let mut namespaces = Namespaces::default();
    namespaces
        .prefixes
        .insert("h".into(), HTML_NAMESPACE.into());
    namespaces
        .prefixes
        .insert("svg".into(), SVG_NAMESPACE.into());
    let tree = Tree::parse(DOC);
    let element = tree.by_id("p1");
    let context = MatchingContext::new(QuirksMode::NoQuirks);
    for (text, expected) in [
        ("h|p", true),
        ("svg|p", false),
        ("*|p", true),
        ("|p", false),
        ("h|*", true),
    ] {
        let list = parse_selectors(text, &namespaces).unwrap();
        assert_eq!(
            matches_selector_list(&list, &element, &context),
            expected,
            "{text}"
        );
    }
    namespaces.default = Some(SVG_NAMESPACE.into());
    let list = parse_selectors("p", &namespaces).unwrap();
    assert!(!matches_selector_list(&list, &element, &context));
}

#[test]
fn quirks_mode_classes() {
    let tree = Tree::parse(DOC);
    let element = tree.by_id("a");
    let list = list(".X#A");
    let context = MatchingContext::new(QuirksMode::Quirks);
    assert!(matches_selector_list(&list, &element, &context));
    let context = MatchingContext::new(QuirksMode::NoQuirks);
    assert!(!matches_selector_list(&list, &element, &context));
}

#[test]
fn bloom_filter_rejects_missing_ancestors() {
    let tree = Tree::parse(DOC);
    let element = tree.by_id("l1");
    let mut bloom = BloomFilter::new();
    // Ancestors of l1: ul, div#b, body.main, html.
    for (name, id, classes) in [
        ("html", Some("html"), vec![]),
        ("body", Some("body"), vec!["main"]),
        ("div", Some("b"), vec![]),
        ("ul", Some("ul"), vec![]),
    ] {
        bloom.insert_hash(bloom::type_hash(name));
        if let Some(id) = id {
            bloom.insert_hash(bloom::id_hash(id));
        }
        for class in classes {
            bloom.insert_hash(bloom::class_hash(class));
        }
    }
    let check = |bloom: &BloomFilter, text: &str| {
        let list = list(text);
        let context = MatchingContext::with_bloom(QuirksMode::NoQuirks, bloom);
        matches_selector_list(&list, &element, &context)
    };
    assert!(check(&bloom, ".main #b li"));
    assert!(!check(&bloom, "section li"));
    assert!(!check(&bloom, ".missing li"));
    // Sibling compounds are not ancestors, so they are not in the hash list.
    assert!(check(&bloom, "#a ~ div > ul > li"));
    bloom.remove_hash(bloom::id_hash("b"));
    assert!(!check(&bloom, "#b li"));
}

#[test]
fn nesting_resolution() {
    let parent = list(".card, #main");
    let nested = list("& > .title");
    let resolved = nested.selectors()[0].resolve_nesting(Some(&parent));
    assert_eq!(resolved.specificity.parts(), (1, 1, 0));
    let tree = Tree::parse("div.card { span.title#t }");
    let context = MatchingContext::new(QuirksMode::NoQuirks);
    assert!(matches_selector(&resolved, &tree.by_id("t"), &context));
}

#[test]
fn hostile_nesting_is_bounded() {
    let text = format!("{}a{}", ":is(".repeat(300), ")".repeat(300));
    // Deep nesting either parses within the component value limit or fails cleanly.
    let _ = parse_selectors(&text, &Namespaces::default());
}

#[test]
fn shadow_selectors_parse_with_their_specificity() {
    assert_eq!(spec(":host"), (0, 1, 0));
    assert_eq!(spec(":host(.a)"), (0, 2, 0));
    assert_eq!(spec(":host-context(#x)"), (1, 1, 0));
    assert_eq!(spec("::slotted(span)"), (0, 0, 2));
    assert_eq!(spec("x-card::part(label)"), (0, 0, 2));
    assert!(invalid(":host(.a .b)"), "arguments are compounds");
    assert!(invalid("::slotted(a b)"));
    assert!(invalid("::part()"));
    assert!(invalid("::slotted(a)::slotted(b)"));
    let selector = &list("::part(a b)").0[0];
    assert!(selector.flags.contains(SelectorFlags::SHADOW));
    assert!(matches!(
        &selector.subject()[0],
        SimpleSelector::Part(names) if names.len() == 2
    ));
}

#[test]
fn shadow_selectors_never_match_outside_shadow_trees() {
    let tree = Tree::parse("html#root { body#body { div#a.x { span#s } } }");
    assert!(!matches(&tree, ":host", "a"));
    assert!(!matches(&tree, ":host(.x)", "a"));
    assert!(!matches(&tree, "::slotted(span)", "s"));
    assert!(!matches(&tree, "div::part(x)", "s"));
    assert!(matches(&tree, ":is(:host, span)", "s"));
}

/// Every element of `tree` matched against `text`, with one memo for all of them and without:
/// the matches of both, and the steps each took.
fn with_and_without_memo(tree: &Tree, text: &str) -> [(Vec<usize>, usize); 2] {
    let list = list(text);
    [true, false].map(|remembers| {
        let memo = MatchMemo::default();
        STEPS.set(0);
        let matched = (0..tree.len())
            .filter(|&index| {
                let context = MatchingContext::new(QuirksMode::NoQuirks);
                let context = if remembers {
                    context.remembering(&memo)
                } else {
                    context
                };
                matches_selector_list(&list, &tree.node(index), &context)
            })
            .collect();
        (matched, STEPS.get())
    })
}

#[test]
fn deep_trees_are_not_climbed_by_every_element() {
    const DEPTH: usize = 400;
    let tree = Tree::parse(&format!(
        "html.on {{ {} {} }}",
        "div {".repeat(DEPTH),
        "}".repeat(DEPTH)
    ));
    for text in [
        ".on div",
        ".off div",
        ".on > div div",
        "div .off div",
        ":is(.on div)",
        ":not(.off div)",
    ] {
        let [(matched, steps), (expected, _)] = with_and_without_memo(&tree, text);
        assert_eq!(matched, expected, "{text}");
        assert!(steps <= DEPTH * 80, "{text}: {steps} steps");
    }
    let tree = Tree::parse(&format!("html {{ i.on {} }}", "b ".repeat(DEPTH)));
    for text in [".on ~ b", ".off ~ b"] {
        let [(matched, steps), (expected, _)] = with_and_without_memo(&tree, text);
        assert_eq!(matched, expected, "{text}");
        assert!(steps <= DEPTH * 80, "{text}: {steps} steps");
    }
}

/// The places of siblings are noted for long lists only: random ones about as long.
#[test]
fn remembered_places_are_the_counted_ones() {
    let mut state = 11_u64;
    let mut below = |n: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(state >> 33).unwrap_or(0) % n
    };
    for _ in 0..30 {
        let mut text = String::from("html { ");
        for _ in 0..3 {
            text += "ul { ";
            for _ in 0..below(120) {
                text += ["a ", "b ", "b.x ", "c.x ", "a.x { b b.x } "][below(5)];
            }
            text += "c.y } ";
        }
        text += "}";
        let tree = Tree::parse(&text);
        let relative = [
            "ul:has(> :nth-child(40 of .x)) b",
            "ul:has(> :nth-last-child(40)) b",
            "ul:has(> .y:nth-of-type(8)) b",
            ":nth-child(2n of :has(b)) b",
            ":nth-child(2n of .x) > :nth-child(2)",
        ];
        for selector in PLACES.into_iter().chain(relative) {
            let [(matched, _), (expected, _)] = with_and_without_memo(&tree, selector);
            assert_eq!(matched, expected, "{selector} in {text}");
        }
    }
}

#[test]
fn remembering_matches_the_same_elements() {
    // Random trees, deeper than what is not remembered.
    let mut state = 7_u64;
    let mut below = |n: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(state >> 33).unwrap_or(0) % n
    };
    for _ in 0..40 {
        let mut text = String::from("html { ");
        let mut open = 1;
        for _ in 0..300 {
            let name = ["a", "b", "c"][below(3)];
            text += name;
            if below(8) == 0 {
                text += [".x", ".y", ".z"][below(3)];
            }
            text += " ";
            if below(3) > 0 {
                text += "{ ";
                open += 1;
            } else if open > 1 && below(4) == 0 {
                text += "} ";
                open -= 1;
            }
        }
        text += &"}".repeat(open);
        let tree = Tree::parse(&text);
        for selector in [
            ".x b",
            ".x .y b",
            ".x > a c",
            ".x ~ a b",
            ".x + a ~ c a",
            ".y a > b c",
            ".x b ~ c > a",
            ":not(.x a) b",
            ":is(.x a, .y > b) c",
            ".x a:has(.y b)",
            "a:nth-child(2n of .x *) c",
        ] {
            let [(matched, _), (expected, _)] = with_and_without_memo(&tree, selector);
            assert_eq!(matched, expected, "{selector} in {text}");
        }
    }
}

/// What asks for the place of an element among its siblings.
const PLACES: [&str; 14] = [
    ":nth-child(odd)",
    ":nth-child(3n + 1)",
    ":nth-child(150)",
    ":nth-last-child(2n)",
    ":nth-last-child(-n + 200)",
    ":nth-of-type(even)",
    ":nth-last-of-type(3n)",
    ":first-of-type",
    ":last-of-type",
    ":only-of-type",
    ":nth-child(2n of .x)",
    ":nth-last-child(2n + 1 of .x, a)",
    ":nth-child(odd) + :not(:nth-last-child(3n))",
    ":nth-child(even of :nth-child(3n))",
];

#[test]
fn siblings_are_not_counted_by_every_one_of_them() {
    const CHILDREN: usize = 300;
    let one_type = "b.x ".repeat(CHILDREN);
    let every_type = (0..CHILDREN)
        .map(|n| format!("t{n}.x "))
        .collect::<Vec<_>>()
        .concat();
    for children in [one_type, every_type] {
        let tree = Tree::parse(&format!("html {{ {children} }}"));
        for text in PLACES {
            let [(matched, steps), (expected, _)] = with_and_without_memo(&tree, text);
            assert_eq!(matched, expected, "{text}");
            assert!(steps <= CHILDREN * 50, "{text}: {steps} steps");
        }
    }
}

#[test]
fn a_first_child_test_does_not_count_the_siblings() {
    const CHILDREN: usize = 300;
    let tree = Tree::parse(&format!("html {{ {} }}", "b ".repeat(CHILDREN)));
    for (text, expected) in [
        (":first-child", vec![0, 1]),
        (":first-of-type", vec![0, 1]),
        (":nth-child(3)", vec![3]),
        (":nth-child(-2n + 4)", vec![2, 4]),
        (":nth-child(2 of b)", vec![2]),
    ] {
        let [_, (matched, steps)] = with_and_without_memo(&tree, text);
        assert_eq!(matched, expected, "{text}");
        assert!(steps <= CHILDREN * 5, "{text}: {steps} steps");
    }
}
