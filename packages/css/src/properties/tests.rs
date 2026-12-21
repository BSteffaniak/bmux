use super::declaration::PropertyDeclarationBlock;
use super::keywords::{BorderStyle, Overflow, TextWrapMode, WhiteSpaceCollapse};
use super::longhands::{CssWideKeyword, LonghandId, PropertyDeclaration as D};
use super::values::{Display, DisplayInside, DisplayOutside, FlexBasis, GridLine, Size};
use crate::values::length::LengthPercentage;

fn parse(name: &str, value: &str) -> Option<Vec<D>> {
    PropertyDeclarationBlock::parse_property(name, value)
}

fn valid(name: &str, value: &str) -> bool {
    parse(name, value).is_some()
}

#[test]
fn longhand_names_round_trip() {
    for id in LonghandId::ALL {
        assert_eq!(LonghandId::from_name(id.name()), Some(*id), "{}", id.name());
    }
}

#[test]
fn display_values() {
    let display = |v: &str| match parse("display", v).as_deref() {
        Some([D::Display(d)]) => Some(*d),
        _ => None,
    };
    assert_eq!(display("block"), Some(Display::BLOCK));
    assert_eq!(display("inline flow-root"), display("inline-block"));
    assert_eq!(
        display("inline flex"),
        Some(Display::Normal {
            outside: DisplayOutside::Inline,
            inside: DisplayInside::Flex,
            list_item: false
        })
    );
    assert!(display("list-item").is_some_and(Display::is_list_item));
    assert!(display("inline list-item").is_some_and(|d| d.is_inline_level() && d.is_list_item()));
    assert_eq!(display("none"), Some(Display::None));
    assert!(display("block inline").is_none());
    assert!(display("flex list-item").is_none());
    assert!(display("bogus").is_none());
}

#[test]
fn css_wide_keywords_and_var() {
    assert_eq!(
        parse("color", "inherit").as_deref(),
        Some(&[D::CssWide(LonghandId::Color, CssWideKeyword::Inherit)][..])
    );
    let margin = parse("margin", "revert-layer").unwrap();
    assert_eq!(margin.len(), 4);
    assert!(matches!(
        parse("margin", "var(--m)").as_deref(),
        Some([D::WithVariables(LonghandId::MarginTop, _), ..])
    ));
    assert!(!valid("margin", "var(m)"));
    assert!(!valid("color", "inherit red"));
}

#[test]
fn invalid_values_are_rejected() {
    for (name, value) in [
        ("width", "-1px"),
        ("width", "10"),
        ("padding", "-1px"),
        ("opacity", "red"),
        ("color", "rgb(1 2)"),
        ("font-weight", "1001"),
        ("z-index", "1.5"),
        ("border-width", "-2px"),
        ("display", ""),
        ("unknown-property", "1"),
        ("margin", "1px 2px 3px 4px 5px"),
        ("flex", "1 2 3 4"),
        ("grid-template-areas", "\"a b\" \"a\""),
        ("grid-template-areas", "\"a b a\""),
        ("line-height", "-1"),
    ] {
        assert!(!valid(name, value), "{name}: {value}");
    }
}

#[test]
fn box_shorthands() {
    let margin = parse("margin", "1px 2px 3px").unwrap();
    let px = |v: f64| {
        super::values::LengthPercentageOrAuto::LengthPercentage(LengthPercentage::Dimension(
            v,
            crate::values::Unit::Px,
        ))
    };
    assert_eq!(
        margin,
        vec![
            D::MarginTop(px(1.0)),
            D::MarginRight(px(2.0)),
            D::MarginBottom(px(3.0)),
            D::MarginLeft(px(2.0))
        ]
    );
    let border = parse("border", "1px solid red").unwrap();
    assert_eq!(border.len(), 12);
    assert!(border.contains(&D::BorderLeftStyle(BorderStyle::Solid)));
    let border = parse("border-top", "dashed").unwrap();
    assert_eq!(
        border[0],
        D::CssWide(LonghandId::BorderTopWidth, CssWideKeyword::Initial)
    );
    assert_eq!(parse("border-radius", "1px 2px / 3px").unwrap().len(), 4);
    assert_eq!(parse("inset", "0").unwrap().len(), 4);
    assert_eq!(parse("margin-inline", "1px auto").unwrap().len(), 2);
}

#[test]
fn flex_and_grid_shorthands() {
    let flex = |v: &str| parse("flex", v).unwrap();
    assert_eq!(flex("none")[0], D::FlexGrow(0.0));
    assert_eq!(flex("2")[0], D::FlexGrow(2.0));
    assert_eq!(flex("2")[1], D::FlexShrink(1.0));
    assert_eq!(
        flex("2")[2],
        D::FlexBasis(FlexBasis::Size(Size::LengthPercentage(
            LengthPercentage::Percentage(0.0)
        )))
    );
    assert_eq!(flex("auto")[2], D::FlexBasis(FlexBasis::Size(Size::Auto)));
    assert_eq!(flex("1 0 10px")[1], D::FlexShrink(0.0));
    assert!(valid("flex-flow", "column wrap"));
    assert!(valid(
        "grid-template-columns",
        "[a] 1fr [b] minmax(100px, 2fr) repeat(auto-fill, 10px)"
    ));
    assert!(valid("grid-template-columns", "repeat(3, [x] 1fr)"));
    assert!(valid("grid-template-columns", "subgrid [a] [b]"));
    assert!(valid("grid-template", "\"a a\" 10px \"b c\" / 1fr 2fr"));
    assert!(valid("grid", "auto-flow dense / 1fr 1fr"));
    assert!(valid("grid", "100px / auto-flow 50px"));
    let area = parse("grid-area", "header").unwrap();
    assert_eq!(area.len(), 4);
    assert!(
        matches!(&area[3], D::GridColumnEnd(GridLine { name: Some(n), .. }) if &**n == "header")
    );
    let row = parse("grid-row", "span 2 / 5").unwrap();
    assert!(matches!(
        &row[0],
        D::GridRowStart(GridLine {
            span: true,
            integer: 2,
            ..
        })
    ));
    assert!(valid("place-items", "center start"));
    assert!(valid("gap", "1em 2%"));
}

#[test]
fn text_and_font_shorthands() {
    let ws = parse("white-space", "pre-wrap").unwrap();
    assert_eq!(
        ws,
        vec![
            D::WhiteSpaceCollapse(WhiteSpaceCollapse::Preserve),
            D::TextWrapMode(TextWrapMode::Wrap)
        ]
    );
    assert!(valid(
        "font",
        "italic bold 12px/1.5 \"Helvetica Neue\", sans-serif"
    ));
    assert!(valid("font", "menu"));
    assert!(!valid("font", "bold"));
    assert!(valid("text-decoration", "underline dotted red"));
    assert!(valid("list-style", "square inside"));
    assert!(valid("list-style", "none"));
    assert!(valid(
        "background",
        "url(a.png) no-repeat center / cover, linear-gradient(to right, red, blue 50%) #fff"
    ));
    assert!(!valid("background", "red, url(a.png)"));
    assert!(valid("outline", "2px auto"));
    let overflow = parse("overflow", "hidden auto").unwrap();
    assert_eq!(
        overflow,
        vec![D::OverflowX(Overflow::Hidden), D::OverflowY(Overflow::Auto)]
    );
    assert!(valid("container", "sidebar / inline-size"));
    assert!(valid("all", "unset"));
    assert!(!valid("all", "red"));
}

#[test]
fn assorted_longhands() {
    for (name, value) in [
        (
            "transform",
            "translate(10px, 50%) rotate(45deg) scale(1.5) matrix(1, 0, 0, 1, 0, 0)",
        ),
        ("transform", "none"),
        (
            "box-shadow",
            "inset 0 1px 2px rgba(0,0,0,.5), 0 0 0 1px red",
        ),
        ("text-shadow", "1px 1px 2px black"),
        (
            "content",
            "\"a\" counter(item, upper-roman) attr(title) open-quote",
        ),
        ("counter-reset", "item 3 other"),
        ("cursor", "url(a.cur) 2 2, pointer"),
        ("font-family", "Arial, \"Times New Roman\", serif"),
        ("line-height", "1.5"),
        ("vertical-align", "-2px"),
        ("width", "calc(100% - 2em)"),
        ("width", "min(50%, 300px)"),
        ("width", "fit-content(20em)"),
        ("max-width", "none"),
        ("aspect-ratio", "16 / 9"),
        ("aspect-ratio", "auto 4/3"),
        ("color", "color-mix(in oklch, red 30%, blue)"),
        ("background-color", "light-dark(white, black)"),
        ("color-scheme", "light dark"),
        ("contain", "layout paint"),
        ("object-position", "right 10px top"),
        ("transform-origin", "left top"),
        ("quotes", "\"«\" \"»\""),
        ("tab-size", "4"),
        ("word-wrap", "break-word"),
        ("-webkit-user-select", "none"),
        ("justify-content", "safe center"),
        ("justify-items", "legacy left"),
        ("align-self", "last baseline"),
        ("text-indent", "2em hanging"),
        ("writing-mode", "vertical-rl"),
        ("inline-size", "10px"),
        ("border-block-start-color", "red"),
    ] {
        assert!(valid(name, value), "{name}: {value}");
    }
}

#[test]
fn style_attribute_blocks() {
    let block = PropertyDeclarationBlock::parse_style_attribute(
        "color: red; color: blue; margin: 0 !important; bogus: 1; width: 10",
    );
    // `color` keeps only the later declaration; the invalid ones are dropped.
    assert_eq!(block.len(), 5);
    assert!(block.has_important());
    let colors = block
        .iter()
        .filter(|(d, _)| d.id() == Some(LonghandId::Color))
        .count();
    assert_eq!(colors, 1);
}

#[test]
fn flex_wrap_balance_and_line_count() {
    use super::keywords::FlexWrap;
    assert_eq!(
        parse("flex-wrap", "balance"),
        Some(vec![D::FlexWrap(FlexWrap::Balance)])
    );
    assert_eq!(
        parse("flex-wrap", "wrap-reverse balance"),
        Some(vec![D::FlexWrap(FlexWrap::BalanceReverse)])
    );
    assert_eq!(
        parse("flex-wrap", "balance wrap"),
        Some(vec![D::FlexWrap(FlexWrap::Balance)])
    );
    assert!(valid("flex-flow", "row balance"));
    assert!(valid("flex-line-count", "3"));
    assert!(!valid("flex-line-count", "0"));
}

#[test]
fn multicol_properties() {
    assert!(valid("column-rule", "1px solid red"));
    assert!(valid("column-rule", "dotted"));
    assert!(valid("column-span", "all"));
    assert!(valid("column-fill", "auto"));
    assert!(!valid("column-span", "2"));
}

#[test]
fn fragmentation_properties_and_legacy_aliases() {
    use super::keywords::{BoxDecorationBreak, BreakBetween, BreakInside};
    use super::values::PageName;
    assert_eq!(
        parse("break-before", "avoid-column").as_deref(),
        Some(&[D::BreakBefore(BreakBetween::AvoidColumn)][..])
    );
    assert_eq!(
        parse("page-break-after", "always").as_deref(),
        Some(&[D::BreakAfter(BreakBetween::Page)][..])
    );
    assert_eq!(
        parse("page-break-inside", "avoid").as_deref(),
        Some(&[D::BreakInside(BreakInside::Avoid)][..])
    );
    assert!(!valid("page-break-inside", "left"));
    assert_eq!(
        parse("box-decoration-break", "clone").as_deref(),
        Some(&[D::BoxDecorationBreak(BoxDecorationBreak::Clone)][..])
    );
    assert_eq!(
        parse("page", "chapter").as_deref(),
        Some(&[D::Page(PageName(Some("chapter".into())))][..])
    );
    assert_eq!(
        parse("page", "auto").as_deref(),
        Some(&[D::Page(PageName(None))][..])
    );
    assert!(!valid("page", "inherit chapter"));
}
