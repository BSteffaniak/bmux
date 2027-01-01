#![allow(clippy::float_cmp)]
// Computed values here are exact (integers and binary fractions).

use std::sync::Arc;

use super::*;
use crate::properties::keywords::{BorderStyle, Direction, Float, Overflow, Position};
use crate::properties::values::{ComputedLineHeight, Display, Size};
use crate::stylesheet::{ImportResolver, ParseOptions};
use crate::test_tree::Tree;
use crate::values::length::ComputedLengthPercentage;

fn sheet(css: &str, origin: Origin) -> Arc<Stylesheet> {
    Arc::new(Stylesheet::parse(css, origin, &mut ParseOptions::default()))
}

fn stylist(css: &str) -> Stylist {
    let mut stylist = Stylist::without_user_agent_sheet(Device::with_viewport(800.0, 600.0));
    stylist.add_stylesheet(sheet(css, Origin::Author));
    stylist
}

fn style(stylist: &Stylist, tree: &Tree, id: &str) -> Arc<ComputedValues> {
    let mut map = StyleMap::new();
    stylist.restyle(&tree.node(0), &mut map, &NoContainers);
    map.primary(tree.by_id(id).index as u64)
        .expect("styled")
        .clone()
}

fn rgb(style: &ComputedValues) -> [u8; 4] {
    style.color().to_rgba8()
}

const DOC: &str = "html#root { body#body { div#a.x { p#p.y span#s } div#b.x.z { em#e } } }";

#[test]
fn specificity_and_order() {
    let s =
        stylist("#p { color: red } p { color: blue } .y { color: green } p.y { color: yellow }");
    let tree = Tree::parse(DOC);
    assert_eq!(rgb(&style(&s, &tree, "p")), [255, 0, 0, 255]);
    let s = stylist("p.y { color: red } p.y { color: blue }");
    assert_eq!(rgb(&style(&s, &tree, "p")), [0, 0, 255, 255]);
}

#[test]
fn important_and_origins() {
    let mut s = Stylist::without_user_agent_sheet(Device::default());
    s.add_stylesheet(sheet(
        "p { color: red !important } span { color: red }",
        Origin::User,
    ));
    s.add_stylesheet(sheet(
        "#p { color: blue !important } #s { color: blue }",
        Origin::Author,
    ));
    let tree = Tree::parse(DOC);
    // User !important beats author !important; author normal beats user normal.
    assert_eq!(rgb(&style(&s, &tree, "p")), [255, 0, 0, 255]);
    assert_eq!(rgb(&style(&s, &tree, "s")), [0, 0, 255, 255]);
}

#[test]
fn inheritance_and_css_wide_keywords() {
    let s = stylist(
        "#a { color: red; border-top: 1px solid; padding-top: 5px } \
         #p { border-top-color: inherit; padding-top: inherit; color: initial } \
         #s { color: unset; padding-top: unset }",
    );
    let tree = Tree::parse(DOC);
    let p = style(&s, &tree, "p");
    assert_eq!(rgb(&p), [0, 0, 0, 255]);
    assert_eq!(*p.padding_top(), ComputedLengthPercentage::Length(5.0));
    let span = style(&s, &tree, "s");
    // `color` inherits (red from #a, the span's parent), `padding-top` resets.
    assert_eq!(rgb(&span), [255, 0, 0, 255]);
    assert_eq!(*span.padding_top(), ComputedLengthPercentage::Length(0.0));
    // Inherited structs are shared when nothing inherited is declared.
    let e = style(&s, &tree, "e");
    let b = style(&s, &tree, "b");
    assert!(Arc::ptr_eq(&e.inherited, &b.inherited));
}

#[test]
fn cascade_layers() {
    let s = stylist(
        "@layer base, theme; \
         @layer theme { p { color: blue } } \
         @layer base { #p { color: red } } \
         span { color: green } \
         @layer base { span { color: red !important } } \
         @layer theme { span { color: blue !important } }",
    );
    let tree = Tree::parse(DOC);
    // Later layers win regardless of specificity.
    assert_eq!(rgb(&style(&s, &tree, "p")), [0, 0, 255, 255]);
    // Important declarations reverse layer order: base wins.
    assert_eq!(rgb(&style(&s, &tree, "s")), [255, 0, 0, 255]);
    let s = stylist("@layer a { #p { color: red } } p { color: blue }");
    // Unlayered beats layered.
    assert_eq!(rgb(&style(&s, &tree, "p")), [0, 0, 255, 255]);
    let s = stylist(
        "@layer outer { @layer inner { p { color: red } } p { color: blue } } \
         @layer outer.inner { #p { color: green } }",
    );
    // The outer layer's own rules come after its sub-layers.
    assert_eq!(rgb(&style(&s, &tree, "p")), [0, 0, 255, 255]);
}

#[test]
fn revert_and_revert_layer() {
    let mut s = Stylist::without_user_agent_sheet(Device::default());
    s.add_stylesheet(sheet("p { color: green }", Origin::User));
    s.add_stylesheet(sheet(
        "p { color: red } #p { color: revert } \
         @layer a { span { color: blue } } @layer b { span { color: red } #s { color: revert-layer } }",
        Origin::Author,
    ));
    let tree = Tree::parse(DOC);
    assert_eq!(rgb(&style(&s, &tree, "p")), [0, 128, 0, 255]);
    assert_eq!(rgb(&style(&s, &tree, "s")), [0, 0, 255, 255]);
}

#[test]
fn media_and_supports() {
    let s = stylist(
        "@media (min-width: 500px) { p { color: red } } \
         @media (max-width: 500px) { p { color: blue } } \
         @supports (display: grid) { span { color: green } } \
         @supports (display: nonsense) { span { color: red } }",
    );
    let tree = Tree::parse(DOC);
    assert_eq!(rgb(&style(&s, &tree, "p")), [255, 0, 0, 255]);
    assert_eq!(rgb(&style(&s, &tree, "s")), [0, 128, 0, 255]);
    let mut s = s;
    assert!(s.set_device(Device::with_viewport(400.0, 600.0)));
    assert_eq!(rgb(&style(&s, &tree, "p")), [0, 0, 255, 255]);
}

/// Rules that are filed by an attribute or the root apply as in the order of the sheet.
#[test]
fn rules_by_attribute_and_root() {
    let s = stylist(
        "[data-a] { color: rgb(1 0 0) } [DATA-B=x] { color: rgb(2 0 0) } \
         :root { color: rgb(3 0 0) } [data-a][data-c] { color: rgb(4 0 0) } \
         * { padding-top: 1px } [data-a] { padding-top: 2px } \
         :where([data-c]) { padding-left: 3px } :not([data-a]) { padding-left: 4px } \
         [data-b=y] { color: rgb(5 0 0) }",
    );
    let tree = Tree::parse("html#r { p#a[data-a] p#b[data-b=x][data-a] p#c[data-c][data-a] p#n }");
    let look = |id: &str| {
        let style = style(&s, &tree, id);
        let px = |value: &ComputedLengthPercentage| match value {
            ComputedLengthPercentage::Length(px) => *px,
            _ => f32::NAN,
        };
        let (top, left) = (px(style.padding_top()), px(style.padding_left()));
        (rgb(&style)[0], top, left)
    };
    assert_eq!(look("r"), (3, 1.0, 4.0));
    assert_eq!(look("a"), (1, 2.0, 0.0));
    assert_eq!(look("b"), (2, 2.0, 0.0));
    assert_eq!(look("c"), (4, 2.0, 3.0));
    assert_eq!(look("n"), (3, 1.0, 4.0));
}

#[test]
fn custom_properties_and_var() {
    let s = stylist(
        ":root { --main: rgb(1 2 3); --gap: 4px; --loop: var(--loop) } \
         #a { --gap2: calc(var(--gap) * 2) } \
         p { color: var(--main); padding-top: var(--gap2); margin: var(--gap) var(--missing, 7px) } \
         span { color: var(--loop, rgb(9 9 9)); padding-top: var(--undefined) }",
    );
    let tree = Tree::parse(DOC);
    let p = style(&s, &tree, "p");
    assert_eq!(rgb(&p), [1, 2, 3, 255]);
    assert_eq!(*p.padding_top(), ComputedLengthPercentage::Length(8.0));
    assert_eq!(p.margin_right().resolve(0.0), Some(7.0),);
    let span = style(&s, &tree, "s");
    assert_eq!(rgb(&span), [9, 9, 9, 255]);
    // Invalid at computed-value time: padding-top behaves as unset.
    assert_eq!(*span.padding_top(), ComputedLengthPercentage::Length(0.0));
    assert_eq!(p.custom_property("--main").as_deref(), Some("rgb(1 2 3)"));
}

#[test]
fn font_relative_units_and_line_height() {
    let s = stylist(
        "html { font-size: 20px } #a { font-size: 1.5em; line-height: 2 } \
         #p { font-size: 50%; padding-top: 1rem; width: 10em; line-height: 150% } \
         #s { font-size: larger; margin-top: 2lh } #b { font-size: x-large }",
    );
    let tree = Tree::parse(DOC);
    let a = style(&s, &tree, "a");
    assert_eq!(*a.font_size(), 30.0);
    let p = style(&s, &tree, "p");
    assert_eq!(*p.font_size(), 15.0);
    assert_eq!(*p.padding_top(), ComputedLengthPercentage::Length(20.0));
    assert_eq!(
        *p.width(),
        Size::LengthPercentage(ComputedLengthPercentage::Length(150.0))
    );
    assert_eq!(*p.line_height(), ComputedLineHeight::Length(22.5));
    let span = style(&s, &tree, "s");
    // The span is a child of #a (30px, line-height 2).
    assert!((*span.font_size() - 36.0).abs() < 1e-4);
    // `lh` uses the element's own line height (2 * 36px).
    assert!((span.margin_top().resolve(0.0).unwrap() - 144.0).abs() < 1e-3);
    assert_eq!(*style(&s, &tree, "b").font_size(), 24.0);
    assert_eq!(*a.line_height(), ComputedLineHeight::Number(2.0));
}

#[test]
fn computed_value_adjustments() {
    let s = stylist(
        "#a { display: flex; border-top-width: 5px; overflow-x: hidden } \
         #p { display: inline; float: left } \
         #b { position: absolute; float: right; display: inline-table; \
              border-left: 3px solid; outline-width: 4px }",
    );
    let tree = Tree::parse(DOC);
    let a = style(&s, &tree, "a");
    assert_eq!(*a.border_top_width(), 0.0, "no border style");
    assert_eq!(*a.overflow_y(), Overflow::Auto);
    let p = style(&s, &tree, "p");
    assert_eq!(*p.display(), Display::BLOCK);
    // The span is a flex item too.
    assert_eq!(*style(&s, &tree, "s").display(), Display::BLOCK);
    assert_eq!(*style(&s, &tree, "e").display(), Display::INLINE);
    let b = style(&s, &tree, "b");
    assert_eq!(*b.float(), Float::None);
    assert_eq!(*b.position(), Position::Absolute);
    assert_eq!(
        b.display().outside(),
        Some(crate::properties::values::DisplayOutside::Block)
    );
    assert_eq!(*b.border_left_width(), 3.0);
    assert_eq!(*b.border_left_style(), BorderStyle::Solid);
    assert_eq!(*b.outline_width(), 0.0);
    // The root is blockified.
    assert_eq!(*style(&s, &tree, "root").display(), Display::BLOCK);
}

#[test]
fn logical_properties() {
    let s = stylist(
        "#a { margin-inline-start: 10px; padding-block-end: 3px; inline-size: 50px } \
         #b { direction: rtl; margin-inline-start: 10px; margin-left: 1px } \
         #e { writing-mode: vertical-rl; margin-block-start: 4px; block-size: 9px }",
    );
    let tree = Tree::parse(DOC);
    let a = style(&s, &tree, "a");
    assert_eq!(a.margin_left().resolve(0.0), Some(10.0));
    assert_eq!(*a.padding_bottom(), ComputedLengthPercentage::Length(3.0));
    assert_eq!(
        *a.width(),
        Size::LengthPercentage(ComputedLengthPercentage::Length(50.0))
    );
    let b = style(&s, &tree, "b");
    assert_eq!(*b.direction(), Direction::Rtl);
    assert_eq!(b.margin_right().resolve(0.0), Some(10.0));
    assert_eq!(b.margin_left().resolve(0.0), Some(1.0));
    let e = style(&s, &tree, "e");
    assert_eq!(e.margin_right().resolve(0.0), Some(4.0));
    assert_eq!(
        *e.width(),
        Size::LengthPercentage(ComputedLengthPercentage::Length(9.0))
    );
}

#[test]
fn nesting() {
    let s = stylist(
        ".x { color: red; & > .y { color: blue; \
              & ~ span { color: green } } &.z em { color: rgb(1 1 1) } @media (min-width: 1px) { padding-top: 2px } }",
    );
    let tree = Tree::parse(DOC);
    assert_eq!(rgb(&style(&s, &tree, "a")), [255, 0, 0, 255]);
    assert_eq!(rgb(&style(&s, &tree, "p")), [0, 0, 255, 255]);
    assert_eq!(rgb(&style(&s, &tree, "s")), [0, 128, 0, 255]);
    assert_eq!(rgb(&style(&s, &tree, "e")), [1, 1, 1, 255]);
    assert_eq!(
        *style(&s, &tree, "a").padding_top(),
        ComputedLengthPercentage::Length(2.0)
    );
}

#[test]
fn style_attribute_wins() {
    let s = stylist("#p { color: red !important; padding-top: 1px }");
    let mut tree = Tree::parse(DOC);
    let index = tree.by_id("p").index;
    tree.nodes[index]
        .attributes
        .insert("style".into(), "color: blue; padding-top: 9px".into());
    let p = style(&s, &tree, "p");
    assert_eq!(rgb(&p), [255, 0, 0, 255]);
    assert_eq!(*p.padding_top(), ComputedLengthPercentage::Length(9.0));
}

#[test]
fn pseudo_elements() {
    let s = stylist(
        "p { display: block } p::before { content: \"x\"; color: red } \
         span::after { color: blue } p::first-line { color: green } span::first-line { color: red }",
    );
    let tree = Tree::parse(DOC);
    let mut map = StyleMap::new();
    s.restyle(&tree.node(0), &mut map, &NoContainers);
    let p = map.get(tree.by_id("p").index as u64).unwrap();
    let before = p.pseudos.get(&PseudoElement::Before).expect("::before");
    assert_eq!(before.color().to_rgba8(), [255, 0, 0, 255]);
    assert!(p.pseudos.contains_key(&PseudoElement::FirstLine));
    // ::after without content generates nothing, and ::first-line needs a block container.
    let span = map.get(tree.by_id("s").index as u64).unwrap();
    assert!(span.pseudos.is_empty());
}

#[test]
fn user_agent_stylesheet() {
    let s = Stylist::new(Device::default());
    let tree = Tree::parse(
        "html#root { head#head { title#t } body#body { h1#h p#p a#a[href=x] ul#ul { li#li } b#b } }",
    );
    let mut map = StyleMap::new();
    s.restyle(&tree.node(0), &mut map, &NoContainers);
    let get = |id: &str| map.primary(tree.by_id(id).index as u64).unwrap().clone();
    assert_eq!(*get("head").display(), Display::None);
    assert_eq!(*get("body").display(), Display::BLOCK);
    assert_eq!(get("body").margin_top().resolve(0.0), Some(8.0));
    assert_eq!(*get("h").font_size(), 32.0);
    assert_eq!(*get("h").font_weight(), 700.0);
    assert!(get("li").display().is_list_item());
    assert_eq!(get("a").color().to_rgba8(), [0, 0, 238, 255]);
    assert!(
        get("a")
            .text_decoration_line()
            .contains(crate::properties::values::TextDecorationLine::UNDERLINE)
    );
    assert_eq!(*get("b").font_weight(), 700.0);
    assert_eq!(get("ul").padding_left().resolve(0.0), 40.0);
    assert_eq!(get("p").margin_top().resolve(0.0), Some(16.0));
}

#[test]
fn imports_resolve_through_the_host() {
    struct Resolver;
    impl ImportResolver for Resolver {
        fn resolve(&mut self, url: &str) -> Option<String> {
            match url {
                "base.css" => Some("@import 'deep.css' layer(deep); p { color: red }".into()),
                "deep.css" => Some("span { color: blue } @import 'base.css';".into()),
                "loop.css" => Some("@import 'loop.css'; em { color: green }".into()),
                _ => None,
            }
        }
    }
    let mut resolver = Resolver;
    let mut options = ParseOptions {
        import_resolver: Some(&mut resolver),
    };
    let css = "@import url(base.css); @import 'loop.css' screen; @import 'missing.css'; p { padding-top: 1px }";
    let parsed = Arc::new(Stylesheet::parse(css, Origin::Author, &mut options));
    let mut s = Stylist::without_user_agent_sheet(Device::default());
    s.add_stylesheet(parsed);
    let tree = Tree::parse(DOC);
    assert_eq!(rgb(&style(&s, &tree, "p")), [255, 0, 0, 255]);
    assert_eq!(rgb(&style(&s, &tree, "s")), [0, 0, 255, 255]);
    assert_eq!(rgb(&style(&s, &tree, "e")), [0, 128, 0, 255]);
}

#[test]
fn font_face_keyframes_and_property_rules() {
    let s = stylist(
        "@font-face { font-family: \"Fira\"; src: url(f.woff2) format(\"woff2\"), local(Fira Sans); \
                      font-weight: 100 900; unicode-range: U+0000-00FF, U+4??; font-display: swap } \
         @keyframes spin { from { opacity: 0 } 50%, 75% { opacity: .5 } to { opacity: 1 !important } } \
         @property --size { syntax: '<length>'; inherits: false; initial-value: 3px } \
         #a { --size: 5px } p { padding-top: var(--size) }",
    );
    let face = &s.font_faces()[0];
    assert_eq!(face.family.as_deref(), Some("Fira"));
    assert_eq!(face.sources.len(), 2);
    assert_eq!(face.weight, Some((100.0, 900.0)));
    assert_eq!(face.unicode_range, vec![(0, 0xff), (0x400, 0x4ff)]);
    let spin = s.keyframes("spin").expect("keyframes");
    assert_eq!(spin.keyframes.len(), 3);
    assert_eq!(spin.keyframes[1].offsets, vec![0.5, 0.75]);
    assert!(spin.keyframes[2].declarations.is_empty());
    // A non-inheriting registered property takes its initial value in #p.
    let tree = Tree::parse(DOC);
    assert_eq!(
        *style(&s, &tree, "p").padding_top(),
        ComputedLengthPercentage::Length(3.0)
    );
}

#[test]
fn container_queries() {
    struct Sizes;
    impl ContainerSizes<crate::test_tree::Node<'_>> for Sizes {
        fn container_size(&self, element: &crate::test_tree::Node<'_>) -> Option<ContainerSize> {
            (element.id() == Some("a")).then_some(ContainerSize {
                width: Some(500.0),
                height: Some(100.0),
            })
        }
    }
    let s = stylist(
        "#a { container: card / inline-size } \
         @container card (min-width: 400px) { p { color: red } } \
         @container (width > 600px) { span { color: red } } \
         p { padding-top: 10cqw }",
    );
    let tree = Tree::parse(DOC);
    let mut map = StyleMap::new();
    s.restyle(&tree.node(0), &mut map, &Sizes);
    let get = |id: &str| map.primary(tree.by_id(id).index as u64).unwrap().clone();
    assert_eq!(rgb(&get("p")), [255, 0, 0, 255]);
    assert_eq!(rgb(&get("s")), [0, 0, 0, 255]);
    assert_eq!(
        *get("p").padding_top(),
        ComputedLengthPercentage::Length(50.0)
    );
}

#[test]
fn incremental_restyle_and_invalidation() {
    let s = stylist(
        ".on { color: red } .on > p { color: blue } .x ~ .z { padding-top: 3px } [data-k] em { color: green } p:hover { padding-top: 1px }",
    );
    let mut tree = Tree::parse(DOC);
    let mut map = StyleMap::new();
    let first = s.restyle(&tree.node(0), &mut map, &NoContainers);
    assert_eq!(first.cascaded + first.shared, tree.nodes.len());
    assert_eq!(
        *map.primary(tree.by_id("b").index as u64)
            .unwrap()
            .padding_top(),
        ComputedLengthPercentage::Length(3.0)
    );

    // Nothing pending: nothing is recomputed.
    let idle = s.restyle(&tree.node(0), &mut map, &NoContainers);
    assert_eq!(idle.cascaded + idle.shared, 0);

    // Adding a class invalidates the element and, for `.on > p`, its descendants.
    let a = tree.by_id("a").index;
    tree.nodes[a]
        .attributes
        .insert("class".into(), "x on".into());
    let hint = s.hint_for_class_change(&["x"], &["x", "on"]);
    assert!(hint.intersects(RestyleHint::SELF) && hint.intersects(RestyleHint::DESCENDANTS));
    map.invalidate(a as u64, hint);
    let stats = s.restyle(&tree.node(0), &mut map, &NoContainers);
    assert!(stats.cascaded + stats.shared >= 2);
    assert_eq!(rgb(map.primary(a as u64).unwrap()), [255, 0, 0, 255]);
    assert_eq!(
        rgb(map.primary(tree.by_id("p").index as u64).unwrap()),
        [0, 0, 255, 255]
    );

    // Attribute dependencies in ancestor position.
    assert!(
        s.hint_for_attribute("data-k")
            .intersects(RestyleHint::DESCENDANTS)
    );
    assert!(s.hint_for_attribute("title").is_empty());
    // State dependencies.
    assert_eq!(s.hint_for_state(ElementState::HOVER), RestyleHint::SELF);
    assert!(s.hint_for_state(ElementState::FOCUS).is_empty());
    // Sibling dependencies.
    assert!(
        s.hint_for_class("x")
            .intersects(RestyleHint::LATER_SIBLINGS)
    );

    // State change restyles only the element.
    let p = tree.by_id("p").index;
    tree.nodes[p].state = ElementState::HOVER;
    map.invalidate(p as u64, s.hint_for_state(ElementState::HOVER));
    let stats = s.restyle(&tree.node(0), &mut map, &NoContainers);
    assert_eq!(stats.cascaded + stats.shared, 1);
    assert_eq!(
        *map.primary(p as u64).unwrap().padding_top(),
        ComputedLengthPercentage::Length(1.0)
    );
}

#[test]
fn style_sharing_between_siblings() {
    let s = stylist("li { color: red } li:nth-child(odd) { padding-top: 1px }");
    let tree = Tree::parse("html#r { body { ul { li#a li#b li#c li#d li#e li#f } } }");
    let mut map = StyleMap::new();
    let stats = s.restyle(&tree.node(0), &mut map, &NoContainers);
    assert!(stats.shared >= 4, "{stats:?}");
    let get = |id: &str| map.primary(tree.by_id(id).index as u64).unwrap().clone();
    assert!(Arc::ptr_eq(&get("a"), &get("c")));
    assert!(Arc::ptr_eq(&get("b"), &get("d")));
    assert!(!Arc::ptr_eq(&get("a"), &get("b")));
    assert_eq!(
        *get("e").padding_top(),
        ComputedLengthPercentage::Length(1.0)
    );
}

#[test]
fn has_invalidates_everything() {
    let s = stylist("div:has(.on) { color: red }");
    assert!(s.hint_for_class("on").intersects(RestyleHint::HAS));
}

#[test]
fn repeated_sheets_cascade_at_their_last_position() {
    let a = sheet("#p { color: rgb(255, 0, 0) }", Origin::Author);
    let b = sheet("#p { color: rgb(0, 0, 255) }", Origin::Author);
    let tree = Tree::parse(DOC);
    let mut s = Stylist::without_user_agent_sheet(Device::default());
    s.set_stylesheets(vec![a.clone(), b.clone()]);
    assert_eq!(rgb(&style(&s, &tree, "p")), [0, 0, 255, 255]);
    s.set_stylesheets(vec![a.clone(), b.clone(), a]);
    assert_eq!(rgb(&style(&s, &tree, "p")), [255, 0, 0, 255]);
    assert_eq!(s.rule_count(), 2, "the earlier copy is not indexed");
    // Layer order follows first appearance, so sheets declaring layers keep every copy.
    let layered = sheet(
        "@layer one, two; @layer two { #p { color: rgb(0, 128, 0) } }",
        Origin::Author,
    );
    s.set_stylesheets(vec![layered.clone(), b, layered]);
    assert_eq!(s.rule_count(), 3);
}

#[test]
fn markers_and_placeholders_only_where_they_exist() {
    let s = stylist(
        "#a { display: list-item } ::marker { color: red } ::placeholder { color: blue } \
         ::-webkit-scrollbar { width: 0 }",
    );
    let tree = Tree::parse(DOC);
    let mut map = StyleMap::new();
    s.restyle(&tree.node(0), &mut map, &NoContainers);
    let list_item = map.get(tree.by_id("a").index as u64).unwrap();
    assert!(list_item.pseudos.contains_key(&PseudoElement::Marker));
    let div = map.get(tree.by_id("b").index as u64).unwrap();
    assert!(!div.pseudos.contains_key(&PseudoElement::Marker));
    assert!(!div.pseudos.contains_key(&PseudoElement::Placeholder));
    assert!(
        div.pseudos
            .keys()
            .all(|p| !matches!(p, PseudoElement::Webkit(_)))
    );
}

#[test]
fn identical_inputs_share_one_style() {
    let s = stylist(".x { color: rgb(1, 2, 3) } .x::before { content: \"-\" }");
    let tree = Tree::parse("html#root { body#body { div#a.x div#b.x div#c.x } }");
    let mut map = StyleMap::new();
    let stats = s.restyle(&tree.node(0), &mut map, &NoContainers);
    assert_eq!(stats.shared, 2, "{stats:?}");
    let style_of = |id: &str| map.get(tree.by_id(id).index as u64).unwrap().clone();
    let (a, c) = (style_of("a"), style_of("c"));
    assert!(Arc::ptr_eq(&a.primary, &c.primary));
    assert!(Arc::ptr_eq(
        &a.pseudos[&PseudoElement::Before],
        &c.pseudos[&PseudoElement::Before]
    ));
}

/// HTML 15.3.8: `th` centres when its parent's `text-align` is the initial value and
/// otherwise inherits it; `-internal-center` is not available to author sheets.
#[test]
fn table_header_cells_centre_unless_the_row_aligns() {
    use crate::properties::keywords::TextAlign;
    let mut s = Stylist::new(Device::default());
    s.add_stylesheet(sheet(
        "#right { text-align: right } #end { text-align: end } \
         #author { text-align: -internal-center }",
        Origin::Author,
    ));
    let tree = Tree::parse(
        "html#root { body#body { table#t { tbody { tr { th#plain td#cell } tr#right { th#r } \
         tr#end { th#e } } } div#author } }",
    );
    let mut map = StyleMap::new();
    s.restyle(&tree.node(0), &mut map, &NoContainers);
    let get = |id: &str| {
        *map.primary(tree.by_id(id).index as u64)
            .unwrap()
            .text_align()
    };
    assert_eq!(get("plain"), TextAlign::Center);
    assert_eq!(get("cell"), TextAlign::Start);
    assert_eq!(get("r"), TextAlign::Right);
    assert_eq!(get("e"), TextAlign::End);
    // The author declaration is invalid, so the div keeps the inherited `start`.
    assert_eq!(get("author"), TextAlign::Start);
    // A user-agent sheet may use it anywhere.
    let mut s = Stylist::without_user_agent_sheet(Device::default());
    s.add_stylesheet(Arc::new(crate::ua::parse_user_agent_stylesheet(
        "div { text-align: -internal-center }",
    )));
    let mut map = StyleMap::new();
    s.restyle(&tree.node(0), &mut map, &NoContainers);
    let div = map.primary(tree.by_id("author").index as u64).unwrap();
    assert_eq!(*div.text_align(), TextAlign::Center);
}

#[test]
fn child_list_changes_reach_children_or_named_subtrees() {
    let none = stylist("p { color: red }");
    assert_eq!(none.hint_for_children_changed(), RestyleHint::NONE);
    // Structural pseudo-classes and sibling combinators on the subject: the children.
    for css in [
        "li:first-child { color: red }",
        "p + p { color: red }",
        "a:only-child { color: red }",
    ] {
        assert_eq!(
            stylist(css).hint_for_children_changed(),
            RestyleHint::CHILDREN,
            "{css}"
        );
    }
    assert_eq!(
        stylist("div:empty { color: red }").hint_for_children_changed(),
        RestyleHint::SELF
    );
    // A subject below the sibling compound: the descendants of children of that type.
    let table = stylist("tr + tr > td { color: red }");
    let deep = RestyleHint::CHILDREN.union(RestyleHint::DESCENDANTS);
    assert_eq!(table.hint_for_children_changed(), deep);
    assert_eq!(
        table.hint_for_children_changed_among(&["p", "div"]),
        RestyleHint::CHILDREN
    );
    assert_eq!(table.hint_for_children_changed_among(&["p", "tr"]), deep);
    // Without a type, or nested in `:is()`: any children's descendants.
    for css in [
        ".a + .b span { color: red }",
        ":is(li:first-child) a { color: red }",
    ] {
        let s = stylist(css);
        assert!(
            s.hint_for_children_changed_among(&["p"])
                .intersects(RestyleHint::DESCENDANTS),
            "{css}"
        );
    }
}

#[test]
fn contain_intrinsic_size() {
    use crate::properties::values::ContainIntrinsic;
    let s = stylist(
        "html { font-size: 10px } #a { contain-intrinsic-size: auto 3em 40px } \
         #b { contain-intrinsic-size: 5px } #p { contain-intrinsic-height: auto none } \
         #e { contain-intrinsic-size: bogus }",
    );
    let tree = Tree::parse(DOC);
    let a = style(&s, &tree, "a");
    let auto = |length| ContainIntrinsic { auto: true, length };
    let plain = |length| ContainIntrinsic {
        auto: false,
        length,
    };
    assert_eq!(*a.contain_intrinsic_width(), auto(Some(30.0)));
    assert_eq!(*a.contain_intrinsic_height(), plain(Some(40.0)));
    let b = style(&s, &tree, "b");
    assert_eq!(*b.contain_intrinsic_width(), plain(Some(5.0)));
    assert_eq!(*b.contain_intrinsic_height(), plain(Some(5.0)));
    let p = style(&s, &tree, "p");
    assert_eq!(*p.contain_intrinsic_width(), plain(None), "not inherited");
    assert_eq!(*p.contain_intrinsic_height(), auto(None));
    assert_eq!(
        *style(&s, &tree, "e").contain_intrinsic_width(),
        plain(None)
    );
}

/// Styling only what a change of the sheets reaches gives what styling everything does.
#[test]
fn a_change_of_sheets_restyles_as_much_as_it_has_to() {
    const COMMON: &str =
        "html { color: black; --a: 1px } p { padding-top: 4px } em, span { color: teal }
        div { display: block } .q { padding-top: 9px } h1 { color: gray } h2 { color: gray }";
    let texts = [
        "p { color: red } .x > p { padding-top: var(--a) }",
        ".z { color: blue } .z em { color: lime !important }",
        "#a { --a: 7px; font-size: 20px } span { padding-top: 2em }",
        "@layer one { p { color: green } } @layer two { #p { color: navy } }",
        "@layer two, one; em { padding-top: 3px }",
        "#s::before { content: 'x'; color: red } .x ~ .z { color: olive }",
        "html { font-size: 30px } em { padding-top: 1rem }",
        "@media (min-width: 5000px) { p { color: pink } }",
        "@property --a { syntax: '*'; inherits: false; initial-value: 2px }",
        "p { color: red } .y { color: maroon } .x > p { padding-top: var(--a) }",
        "@property --new { syntax: '*'; inherits: true; initial-value: 7px }
         #s { padding-left: var(--new) }",
        "@property --own { syntax: '*'; inherits: false; initial-value: 8px }
         .x { --own: 1px; padding-right: var(--own) } .x * { padding-left: var(--own, 2px) }",
        "span { padding-left: var(--new, 3px); --own: 4px }",
        "div:has(span) { color: purple } body :not(.x) { padding-top: 6px }",
        "@layer { .y { color: aqua } }",
        "@layer one, two; @layer two { p { margin-left: 2px } em { height: 2px } }",
        "@layer two.deep, one; @layer one { p { margin-left: 1px } em { height: 1px } }",
        "@layer three { p { margin-left: 3px } .x { height: 3px } } @layer one.deep { em { height: 5px } }",
        "html { --b: 5px; --c: var(--a) }",
        "html { --b: 6px; --d: 1px } .z { --b: 2px } #e { padding-right: var(--none, var(--b)) }",
        "body { --c: 3px } span { padding-right: var(--c, 1px) } #a { border-top-color: inherit }",
        "*, *::before { --w: initial; box-sizing: border-box } p { border-top-style: solid }",
        "* { box-sizing: border-box; --w: 1px } #a, #s { --w: var(--b) } em { width: var(--w) }",
        "* { margin: 0; padding-top: 0; border-top-width: 2px } div { overflow-x: hidden }",
        "#p, .z { margin-left: 2px; float: left } .y { position: absolute } * { overflow-y: auto }",
        "* { display: block; padding-top: 1em } .x { padding-top: revert-layer; float: none }",
        "html { --d: 2px; display: flex } body { --b: 5px; display: flex } p { display: inherit }",
    ];
    let tree = Tree::parse(DOC);
    let common = sheet(COMMON, Origin::Author);
    let sheets: Vec<_> = texts.iter().map(|css| sheet(css, Origin::Author)).collect();
    let mut seed = 7_u32;
    let mut next = |below: usize| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (seed >> 16) as usize % below
    };
    let mut current = Vec::new();
    let mut s = Stylist::new(Device::with_viewport(800.0, 600.0));
    let mut map = StyleMap::new();
    let mut kinds = [0; 3];
    let mut carried = 0;
    for step in 0..2000 {
        match next(4) {
            0 if !current.is_empty() => {
                current.remove(next(current.len()));
            }
            1 if !current.is_empty() => {
                let at = next(current.len());
                current[at] = sheets[next(sheets.len())].clone();
            }
            2 if current.len() > 1 => {
                let (a, b) = (next(current.len()), next(current.len()));
                current.swap(a, b);
            }
            _ if current.len() < 5 => {
                current.insert(next(current.len() + 1), sheets[next(sheets.len())].clone());
            }
            _ => {}
        }
        // (Several come at once, in different places, too.)
        while current.len() < 6 && next(3) == 0 {
            current.insert(next(current.len() + 1), sheets[next(sheets.len())].clone());
        }
        let mut all = vec![common.clone()];
        all.extend(current.iter().cloned());
        match s.replace_stylesheets(all.clone()) {
            SheetsChange::Nothing => kinds[0] += 1,
            SheetsChange::Rules(rules) => {
                kinds[1] += 1;
                s.invalidate_reached(&tree.node(0), &rules, &mut map);
            }
            SheetsChange::Everything => {
                kinds[2] += 1;
                map.invalidate_all();
            }
        }
        carried += s.restyle(&tree.node(0), &mut map, &NoContainers).carried;
        let mut fresh = Stylist::new(Device::with_viewport(800.0, 600.0));
        fresh.set_stylesheets(all);
        let mut expected = StyleMap::new();
        fresh.restyle(&tree.node(0), &mut expected, &NoContainers);
        for (id, style) in &expected.styles {
            let given = &map.styles[id];
            assert_eq!(given.primary, style.primary, "step {step}, element {id}");
            assert_eq!(given.pseudos, style.pseudos, "step {step}, element {id}");
        }
    }
    assert!(kinds.iter().all(|&kind| kind > 40), "{kinds:?}");
    assert!(carried > 20, "{carried}");
}

/// Elements that only inherit the custom properties that changed are not cascaded again.
#[test]
fn custom_properties_that_nothing_refers_to_change_no_style() {
    let tree = Tree::parse(DOC);
    let first = sheet(
        "html { --a: 1px } p { padding-top: var(--a) } .z { color: red } em { --own: 1 }",
        Origin::Author,
    );
    let late = sheet(
        "html { --b: 2px } #s { padding-top: var(--b) }",
        Origin::Author,
    );
    let mut s = Stylist::without_user_agent_sheet(Device::with_viewport(800.0, 600.0));
    s.set_stylesheets(vec![first.clone()]);
    let mut map = StyleMap::new();
    let root = tree.node(0);
    s.restyle(&root, &mut map, &NoContainers);
    let SheetsChange::Rules(rules) = s.replace_stylesheets(vec![first, late]) else {
        panic!("only some elements are reached");
    };
    s.invalidate_reached(&root, &rules, &mut map);
    let stats = s.restyle(&root, &mut map, &NoContainers);
    // (The root element and `#s` are.)
    assert_eq!((stats.cascaded, stats.carried), (2, 5), "{stats:?}");
    let style = |id: &str| map.primary(tree.by_id(id).index as u64).unwrap();
    for id in ["body", "a", "p", "b", "e", "s"] {
        assert!(style(id).custom.get("--b").is_some(), "{id}");
    }
    assert_eq!(style("e").custom.get("--own").unwrap().to_css(), "1");
    assert!(Arc::ptr_eq(&style("a").inherited, &style("root").inherited));
}

/// Sheets that say again what another did, for every element, change no style.
#[test]
fn a_sheet_that_says_what_is_so_changes_nothing() {
    let tree = Tree::parse(DOC);
    let first = sheet(
        "* { box-sizing: border-box } .x { padding-top: 1em } p { padding-top: 2px }",
        Origin::Author,
    );
    let late = sheet(
        "*, ::before { box-sizing: border-box; --tw-x: initial } .x { padding-top: 16px }
         #e { padding-top: 0 } #p { padding-top: 3px }",
        Origin::Author,
    );
    let mut s = Stylist::without_user_agent_sheet(Device::with_viewport(800.0, 600.0));
    s.set_stylesheets(vec![first.clone()]);
    let mut map = StyleMap::new();
    let root = tree.node(0);
    s.restyle(&root, &mut map, &NoContainers);
    let SheetsChange::Rules(rules) = s.replace_stylesheets(vec![first, late]) else {
        panic!("it has rules for elements");
    };
    s.invalidate_reached(&root, &rules, &mut map);
    let stats = s.restyle(&root, &mut map, &NoContainers);
    // (`#p` is another.)
    assert_eq!(stats.cascaded, 1, "{stats:?}");
    let p = map.primary(tree.by_id("p").index as u64).unwrap();
    assert_eq!(*p.padding_top(), ComputedLengthPercentage::Length(3.0));
}

/// Styles that know which rules matched, with and without a host's sheet, are those that
/// matching everything gives.
#[test]
fn rules_that_matched_are_known_until_something_changes() {
    const HOST: &str = ":root { color: rgb(1, 2, 3) } * { outline-width: 0 !important }
        em { color: inherit; padding-top: 1px !important } span::before { content: 'h' }";
    const PAGE: &str = "html { font-size: 10px } .x { color: blue; --a: 3px } .y { color: red }
        .z { font-size: 20px; border-top-color: inherit } .x .y { padding-top: var(--a) }
        p { padding-top: inherit } span { width: 2rem; padding-top: inherit }
        em { height: 2em; border-top-color: inherit } .x + .z em { width: 9px }
        #root.y { font-size: 30px } .z span::before { content: 'p'; color: green }
        .y > * { display: flex } body.z { display: grid }";
    const LATE: &str = ".y { padding-top: 5px } .x em { color: teal }";
    let mut seed = 3_u32;
    let mut next = |below: usize| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (seed >> 16) as usize % below
    };
    let host = sheet(HOST, Origin::UserAgent);
    let page = [sheet(PAGE, Origin::Author), sheet(LATE, Origin::Author)];
    let device = || Device::with_viewport(800.0, 600.0);
    let mut tree = Tree::parse(DOC);
    let mut s = Stylist::new(device());
    s.set_stylesheets(vec![host.clone(), page[0].clone()]);
    let (mut map, mut page_map) = (StyleMap::new(), StyleMap::new());
    let mut is_late = false;
    for step in 0..2000 {
        let mut invalid = Vec::new();
        if next(20) == 0 {
            is_late = !is_late;
            let mut all = vec![host.clone(), page[0].clone()];
            all.extend(is_late.then(|| page[1].clone()));
            match s.replace_stylesheets(all) {
                SheetsChange::Nothing => {}
                SheetsChange::Rules(rules) => {
                    for id in s.invalidate_reached(&tree.node(0), &rules, &mut map) {
                        page_map.invalidate(id, RestyleHint::SELF);
                    }
                }
                SheetsChange::Everything => {
                    map.invalidate_all();
                    page_map.invalidate_all();
                }
            }
        }
        let at = next(tree.len());
        let class = ["x", "y", "z"][next(3)];
        let classes = tree.nodes[at].attributes.entry("class".into()).or_default();
        let mut names: Vec<&str> = classes.split_ascii_whitespace().collect();
        if let Some(place) = names.iter().position(|name| *name == class) {
            names.remove(place);
        } else {
            names.push(class);
        }
        *classes = names.join(" ");
        invalid.push((at as u64, s.hint_for_class(class)));
        for (id, hint) in invalid {
            map.invalidate(id, hint);
            page_map.invalidate(id, hint);
        }
        let root = tree.node(0);
        s.restyle(&root, &mut map, &NoContainers);
        if next(3) == 0 {
            continue;
        }
        s.restyle_without_host(&root, &mut page_map, &map, &NoContainers);
        let mut fresh = Stylist::new(device());
        let author = &page[..=usize::from(is_late)];
        for (given, sheets) in [
            (&map, [std::slice::from_ref(&host), author].concat()),
            (&page_map, author.to_vec()),
        ] {
            let has_host = sheets.len() > author.len();
            fresh.set_stylesheets(sheets);
            let mut expected = StyleMap::new();
            fresh.restyle(&root, &mut expected, &NoContainers);
            for (id, style) in &expected.styles {
                let given = &given.styles[id];
                assert_eq!(
                    given.primary, style.primary,
                    "step {step}, {has_host}, {id}"
                );
                if has_host {
                    assert_eq!(given.pseudos, style.pseudos, "step {step}, element {id}");
                } else {
                    assert!(given.pseudos.is_empty());
                }
            }
        }
    }
}

#[test]
fn a_late_sheet_reaches_only_its_elements() {
    let tree = Tree::parse(DOC);
    let first = sheet(
        "p { color: red } div { color: blue } em { color: red }",
        Origin::Author,
    );
    let mut s = Stylist::without_user_agent_sheet(Device::with_viewport(800.0, 600.0));
    s.set_stylesheets(vec![first.clone()]);
    let late = sheet(".z em { color: lime }", Origin::Author);
    let SheetsChange::Rules(rules) = s.replace_stylesheets(vec![first.clone(), late]) else {
        panic!("only rules came");
    };
    let mut map = StyleMap::new();
    let em = tree.by_id("e").index as u64;
    assert_eq!(s.invalidate_reached(&tree.node(0), &rules, &mut map), [em]);
    // A sheet with a rule more is the same otherwise.
    let more = sheet(
        "p { color: red } #s { color: red } div { color: blue } em { color: red }",
        Origin::Author,
    );
    s.set_stylesheets(vec![first]);
    let SheetsChange::Rules(rules) = s.replace_stylesheets(vec![more]) else {
        panic!("only a rule came");
    };
    let span = tree.by_id("s").index as u64;
    assert_eq!(
        s.invalidate_reached(&tree.node(0), &rules, &mut map),
        [span]
    );
}

/// A sheet that comes between others leaves the rules that are known, and its rules win and lose
/// by its place.
#[test]
fn a_sheet_between_others_takes_its_place_among_the_rules() {
    let width = |px| Size::LengthPercentage(ComputedLengthPercentage::Length(px));
    let tree = Tree::parse(DOC);
    let author = |css: &str| sheet(css, Origin::Author);
    let (first, last) = (
        author("p { color: rgb(1, 1, 1); padding-top: 1px; margin-top: 1px }"),
        author("p { color: rgb(9, 9, 9) }"),
    );
    let between = author("p { color: rgb(5, 5, 5); padding-top: 5px }");
    let earlier = author("p { padding-top: 3px; margin-top: 3px; height: 3px }");
    let mut s = Stylist::new(Device::with_viewport(800.0, 600.0));
    s.set_stylesheets(vec![first.clone(), last.clone()]);
    let rules = s.rules_id;
    s.set_stylesheets(vec![first.clone(), between.clone(), last.clone()]);
    s.set_stylesheets(vec![
        first.clone(),
        earlier.clone(),
        between.clone(),
        last.clone(),
    ]);
    assert_eq!(s.rules_id, rules);
    let p = style(&s, &tree, "p");
    assert_eq!(rgb(&p)[..3], [9, 9, 9]);
    let mut fresh = Stylist::new(Device::with_viewport(800.0, 600.0));
    fresh.set_stylesheets(vec![first.clone(), earlier, between, last.clone()]);
    assert_eq!(p, style(&fresh, &tree, "p"));
    // Several places at once, with something that has a name.
    let named = author(
        "@property --b { syntax: '*'; inherits: false; initial-value: 6px }
        p { padding-left: var(--b); margin-top: 7px }",
    );
    let end = author("p { height: 8px }");
    let all = vec![
        named,
        first.clone(),
        fresh.sheets[1].clone(),
        last.clone(),
        end,
    ];
    s.set_stylesheets(vec![first.clone(), last.clone()]);
    let known = s.rules_id;
    s.set_stylesheets(all.clone());
    assert_eq!(s.rules_id, known);
    fresh.set_stylesheets(all);
    assert_eq!(style(&s, &tree, "p"), style(&fresh, &tree, "p"));
    // Layers are in the order that they are first named in.
    let layers = author("@layer a.b, c; @layer a { p { color: red; width: 1px } }");
    let others = author("@layer c, d; @layer d { p { width: 2px } } @layer c { p { width: 3px } }");
    let all = vec![first.clone(), layers, others.clone(), last.clone()];
    s.set_stylesheets(vec![first, others, last]);
    let known = s.rules_id;
    assert_eq!(style(&s, &tree, "p").reset.width, width(2.0));
    s.set_stylesheets(all.clone());
    assert_eq!(s.rules_id, known);
    fresh.set_stylesheets(all);
    assert_eq!(style(&s, &tree, "p"), style(&fresh, &tree, "p"));
    assert_eq!(style(&s, &tree, "p").reset.width, width(2.0));
}

/// An element that is styled again keeps its style when nothing of it changed, and has another
/// one when only a pseudo-element changed.
#[test]
fn a_style_is_the_same_one_only_when_its_pseudo_elements_are_too() {
    let tree = Tree::parse(DOC);
    let id = tree.by_id("p").index as u64;
    let author = |css: &str| sheet(css, Origin::Author);
    let first = author("p { color: green } p::before { content: 'a'; color: red }");
    let mut s = Stylist::new(Device::with_viewport(800.0, 600.0));
    s.set_stylesheets(vec![first.clone()]);
    let mut map = StyleMap::new();
    s.restyle(&tree.node(0), &mut map, &NoContainers);
    let had = Arc::clone(map.primary(id).unwrap());
    map.invalidate(id, RestyleHint::SELF);
    s.restyle(&tree.node(0), &mut map, &NoContainers);
    assert!(Arc::ptr_eq(&had, map.primary(id).unwrap()));
    s.set_stylesheets(vec![first.clone(), author("p { color: green }")]);
    map.invalidate(id, RestyleHint::SELF);
    s.restyle(&tree.node(0), &mut map, &NoContainers);
    assert!(Arc::ptr_eq(&had, map.primary(id).unwrap()), "an equal one");
    s.set_stylesheets(vec![first, author("p::before { color: blue }")]);
    map.invalidate(id, RestyleHint::SELF);
    s.restyle(&tree.node(0), &mut map, &NoContainers);
    let has = map.primary(id).unwrap();
    assert!(!Arc::ptr_eq(&had, has));
    assert_eq!(had, *has);
}

/// The rules an element is found to match by what it has are those it matches when it is asked
/// about each, however their subjects are written.
#[test]
fn rules_are_found_by_what_an_element_has() {
    let mut state = 7_u64;
    let mut pick = |n: usize| {
        state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(11);
        usize::try_from(state >> 33).unwrap() % n
    };
    let simple = [
        ".a",
        ".B",
        ".c",
        "#i",
        "#J",
        "p",
        "SPAN",
        "[data-x]",
        "[DATA-Y=v]",
        ":root",
        "*",
        ":first-child",
        ":empty",
        ":not(.a)",
        ":not([data-x])",
    ];
    let mut rules = Vec::new();
    for _ in 0..1_500 {
        let compound = |pick: &mut dyn FnMut(usize) -> usize| {
            let part = |pick: &mut dyn FnMut(usize) -> usize| match pick(4) {
                0 => format!("div {}", simple[pick(simple.len())]),
                1 => format!(":is(.c, {})", simple[pick(simple.len())]),
                _ => simple[pick(simple.len())].to_owned(),
            };
            match pick(4) {
                0 => simple[pick(simple.len())].to_owned(),
                1 => format!(":where({})", part(pick)),
                2 => format!(":is({}, {})", part(pick), part(pick)),
                _ => format!(
                    "*:where({}):is({}, {}):not(.q)",
                    part(pick),
                    part(pick),
                    part(pick)
                ),
            }
        };
        let above = if pick(3) == 0 { "div > " } else { "" };
        rules.push(format!("{above}{} {{ color: red }}", compound(&mut pick)));
    }
    let tree = Tree::parse(
        "div#i.a { p.B[data-x] { span#J.a.B[data-y=v] em } div.c[data-x][data-y=w] { p span.q.a } }",
    );
    for quirks in [QuirksMode::NoQuirks, QuirksMode::Quirks] {
        let mut stylist = Stylist::without_user_agent_sheet(Device::with_viewport(800.0, 600.0));
        stylist.set_quirks_mode(quirks);
        stylist.add_stylesheet(sheet(&rules.join("\n"), Origin::Author));
        let data = &stylist.data;
        assert_eq!(data.entries.len(), 1_500);
        let context = MatchingContext::new(quirks);
        for index in 0..tree.len() {
            let element = tree.node(index);
            let found = stylist.matched_in(data, &element, &data.rules, &context, &|_| true);
            let all: Vec<u32> = (0..1_500)
                .filter(|&rule: &u32| {
                    matches_selector(&data.entries[rule as usize].selector, &element, &context)
                })
                .collect();
            assert_eq!(found, all, "element {index}");
        }
        // (Those that say nothing of what an element has are few.)
        assert!(
            data.rules.universal.len() < 800,
            "{}",
            data.rules.universal.len()
        );
    }
}

/// Runs jobs on threads of its own.
struct Threads(usize, std::cell::Cell<usize>);

impl StylePool for Threads {
    fn threads(&self) -> usize {
        self.0
    }

    fn run<'a>(&self, jobs: Vec<Box<dyn FnOnce() + Send + 'a>>) {
        assert!(jobs.len() <= self.0);
        self.1.set(self.1.get() + 1);
        // simulation-safe: a test of what threads give, which none of them may change.
        std::thread::scope(|scope| {
            for job in jobs {
                scope.spawn(job);
            }
        });
    }
}

/// Several threads give the styles that one does, whatever the tree is like, and elements that
/// were to be styled again are not afterwards.
#[test]
fn threads_give_the_styles_of_one() {
    let css = "html { --a: 1px; font-size: 10px } .a { margin-left: 1rem; container-type: size }
        .a .b { color: red } .a > .c + .b { padding-top: var(--a) } .b { --a: 2px; width: 2em }
        p:nth-child(3n + 1) { border-top-width: inherit } .c::before { content: 'x'; color: blue }
        .b:has(> .c) { font-size: 2em } @container style(--a: 2px) { .c { top: 3px } }
        div:not(.a *) { height: 4px } .c .c { all: inherit } .b ~ p { left: 1px }";
    let s = stylist(css);
    let mut random = 11_u64;
    let mut next = move |n: usize| {
        random = random
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from(random >> 33).unwrap() % n
    };
    let pool = Threads(4, std::cell::Cell::new(0));
    for round in 0..12 {
        let mut tree = Tree::new();
        tree.add(None, "html", &[]);
        // (From wide trees to deep ones.)
        let near = [1, 3, 30, 3000][round % 4];
        for _ in 0..2_000 {
            let parent = tree.len() - 1 - next(tree.len().min(near));
            let class = ["a", "b", "c", "a b", ""][next(5)];
            tree.add(
                Some(parent),
                ["div", "p", "em"][next(3)],
                &[("class", class)],
            );
        }
        let root = tree.node(0);
        let mut expected = StyleMap::new();
        let alone = s.restyle(&root, &mut expected, &NoContainers);
        let mut map = StyleMap::new();
        for again in [false, true] {
            if again {
                map.invalidate(5, RestyleHint::SELF);
                map.invalidate(1_500, RestyleHint::CHILDREN);
                map.invalidate_all();
            }
            let stats = s.restyle_on(&pool, &root, &mut map, &NoContainers);
            assert_eq!(stats.cascaded + stats.shared, alone.cascaded + alone.shared);
            assert!(!map.has_pending());
            assert_eq!(map.styles.len(), tree.len());
            assert_eq!(map.asked, expected.asked);
            let mut restyled = map.take_restyled();
            restyled.sort_unstable();
            assert!(restyled.iter().copied().eq(0..tree.len() as u64));
            for (id, style) in &expected.styles {
                let given = &map.styles[id];
                assert_eq!(given.primary, style.primary, "round {round}, element {id}");
                assert_eq!(given.pseudos, style.pseudos, "round {round}, element {id}");
                let rules = |style: &ElementStyles| style.matched.as_ref().map(|m| m.rules.clone());
                assert_eq!(rules(given), rules(style), "round {round}, element {id}");
            }
        }
        // (Then a change is one as always.)
        map.invalidate(7, RestyleHint::SELF);
        let stats = s.restyle_on(&pool, &root, &mut map, &NoContainers);
        assert!(stats.cascaded + stats.shared < 10, "{stats:?}");
    }
    // (Not those where each element is in the one before.)
    assert!(pool.1.get() >= 12, "{}", pool.1.get());
}
