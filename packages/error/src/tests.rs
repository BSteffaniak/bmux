//! The rendering and downcast behaviour bmux's output depends on. Expected
//! text was generated once from the error library bmux used before (anyhow
//! 1.0.104) with the same constructions, so messages users and logs see stay
//! byte-for-byte the same.

use std::backtrace::Backtrace;
use std::fmt;

use std::any::Any;

use super::{
    Absent, BoxedSource, Context, ContextRepr, Contextual, Error, Failure, Message, SourceLayer,
    SourceObject, Text, ThinBox,
};

#[derive(Debug)]
struct Leaf;

impl fmt::Display for Leaf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("leaf failure")
    }
}

impl std::error::Error for Leaf {}

#[derive(Debug)]
struct Middle {
    source: Leaf,
}

impl fmt::Display for Middle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("middle failure\nsecond line")
    }
}

impl std::error::Error for Middle {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Marker(u8);

impl fmt::Display for Marker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "marker {}", self.0)
    }
}

/// Every rendering of one error, in a fixed order.
struct Rendered {
    display: &'static str,
    alternate: &'static str,
    debug: &'static str,
    structure: &'static str,
    chain: &'static [&'static str],
    root: &'static str,
}

fn check(error: &Error, expected: &Rendered) {
    assert_eq!(format!("{error}"), expected.display, "display");
    assert_eq!(
        format!("{error:#}"),
        expected.alternate,
        "alternate display"
    );
    assert_eq!(format!("{error:?}"), expected.debug, "debug");
    assert_eq!(format!("{error:#?}"), expected.structure, "alternate debug");
    let chain: Vec<String> = error.chain().map(ToString::to_string).collect();
    assert_eq!(chain, expected.chain, "chain");
    assert_eq!(error.root_cause().to_string(), expected.root, "root cause");
    // Width and alignment do not apply.
    assert_eq!(format!("{error:>30}"), expected.display, "padded");
}

#[test]
fn literal_message() {
    check(
        &crate::err!("plain message"),
        &Rendered {
            display: "plain message",
            alternate: "plain message",
            debug: "plain message",
            structure: "\"plain message\"",
            chain: &["plain message"],
            root: "plain message",
        },
    );
}

#[test]
fn formatted_message() {
    let n = 3;
    check(
        &crate::err!("formatted {n} and {}", "x"),
        &Rendered {
            display: "formatted 3 and x",
            alternate: "formatted 3 and x",
            debug: "formatted 3 and x",
            structure: "\"formatted 3 and x\"",
            chain: &["formatted 3 and x"],
            root: "formatted 3 and x",
        },
    );
}

#[test]
fn owned_message() {
    check(
        &Error::msg(String::from("owned message")),
        &Rendered {
            display: "owned message",
            alternate: "owned message",
            debug: "owned message",
            structure: "\"owned message\"",
            chain: &["owned message"],
            root: "owned message",
        },
    );
}

#[test]
fn standard_error() {
    check(
        &Error::new(Leaf),
        &Rendered {
            display: "leaf failure",
            alternate: "leaf failure",
            debug: "leaf failure",
            structure: "Leaf",
            chain: &["leaf failure"],
            root: "leaf failure",
        },
    );
}

#[test]
fn standard_error_with_source() {
    check(
        &Error::from(Middle { source: Leaf }),
        &Rendered {
            display: "middle failure\nsecond line",
            alternate: "middle failure\nsecond line: leaf failure",
            debug: "middle failure\nsecond line\n\nCaused by:\n    leaf failure",
            structure: "Middle {\n    source: Leaf,\n}",
            chain: &["middle failure\nsecond line", "leaf failure"],
            root: "leaf failure",
        },
    );
}

#[test]
fn one_context() {
    check(
        &Error::new(Leaf).context("while reading"),
        &Rendered {
            display: "while reading",
            alternate: "while reading: leaf failure",
            debug: "while reading\n\nCaused by:\n    leaf failure",
            structure: "Error {\n    context: \"while reading\",\n    source: Leaf,\n}",
            chain: &["while reading", "leaf failure"],
            root: "leaf failure",
        },
    );
}

#[test]
fn context_over_a_source_chain_numbers_causes_and_indents_lines() {
    let result: Result<(), Middle> = Err(Middle { source: Leaf });
    check(
        &result.context("outer\nwrapped").unwrap_err(),
        &Rendered {
            display: "outer\nwrapped",
            alternate: "outer\nwrapped: middle failure\nsecond line: leaf failure",
            debug: "outer\nwrapped\n\nCaused by:\n    0: middle failure\n       second line\n    1: leaf failure",
            structure: "Error {\n    context: \"outer\\nwrapped\",\n    source: Middle {\n        source: Leaf,\n    },\n}",
            chain: &[
                "outer\nwrapped",
                "middle failure\nsecond line",
                "leaf failure",
            ],
            root: "leaf failure",
        },
    );
}

#[test]
fn stacked_contexts() {
    check(
        &crate::err!("base")
            .context(Marker(1))
            .context(format!("top {}", 2)),
        &Rendered {
            display: "top 2",
            alternate: "top 2: marker 1: base",
            debug: "top 2\n\nCaused by:\n    0: marker 1\n    1: base",
            structure: "Error {\n    context: \"top 2\",\n    source: Error {\n        context: \"marker 1\",\n        source: \"base\",\n    },\n}",
            chain: &["top 2", "marker 1", "base"],
            root: "base",
        },
    );
}

#[test]
fn context_for_none() {
    let none: Option<u8> = None;
    check(
        &none.context("nothing there").unwrap_err(),
        &Rendered {
            display: "nothing there",
            alternate: "nothing there",
            debug: "nothing there",
            structure: "nothing there",
            chain: &["nothing there"],
            root: "nothing there",
        },
    );
    check(
        &none.with_context(|| Marker(9)).unwrap_err(),
        &Rendered {
            display: "marker 9",
            alternate: "marker 9",
            debug: "marker 9",
            structure: "marker 9",
            chain: &["marker 9"],
            root: "marker 9",
        },
    );
}

#[test]
fn structure_escapes_context_and_message() {
    check(
        &crate::err!("tab\tquote\" nl\nend").context("ctx \"q\"\nline"),
        &Rendered {
            display: "ctx \"q\"\nline",
            alternate: "ctx \"q\"\nline: tab\tquote\" nl\nend",
            debug: "ctx \"q\"\nline\n\nCaused by:\n    tab\tquote\" nl\n    end",
            structure: "Error {\n    context: \"ctx \\\"q\\\"\\nline\",\n    source: \"tab\\tquote\\\" nl\\nend\",\n}",
            chain: &["ctx \"q\"\nline", "tab\tquote\" nl\nend"],
            root: "tab\tquote\" nl\nend",
        },
    );
}

#[test]
fn downcast_ref_finds_contexts_and_the_source_but_not_its_causes() {
    let error = Error::new(Leaf).context(Marker(4)).context("outer");
    assert_eq!(error.downcast_ref::<Marker>(), Some(&Marker(4)));
    assert!(error.downcast_ref::<Leaf>().is_some());
    assert_eq!(error.downcast_ref::<&str>(), Some(&"outer"));
    assert_eq!(error.downcast_ref::<String>(), None);
    assert!(error.is::<Marker>());

    let error = Error::new(Middle { source: Leaf });
    assert!(error.downcast_ref::<Leaf>().is_none());
    assert!(error.chain().any(<dyn std::error::Error>::is::<Leaf>));

    let error = Error::new(Leaf).context(Marker(5));
    assert!(error.chain().any(<dyn std::error::Error>::is::<Leaf>));
}

#[test]
fn messages_downcast_to_what_made_them() {
    assert_eq!(crate::err!("lit").downcast_ref::<&str>(), Some(&"lit"));
    let n = 1;
    assert_eq!(
        crate::err!("f{n}")
            .downcast_ref::<String>()
            .map(String::as_str),
        Some("f1")
    );
}

#[test]
fn downcast_takes_the_value_or_returns_the_error_unchanged() {
    let taken = Error::new(Leaf)
        .context(Marker(6))
        .context("x")
        .downcast::<Marker>();
    assert_eq!(taken.ok(), Some(Marker(6)));

    let kept = Error::new(Leaf)
        .context(Marker(7))
        .downcast::<String>()
        .unwrap_err();
    assert_eq!(format!("{kept:#}"), "marker 7: leaf failure");

    assert!(Error::new(Leaf).context("x").downcast::<Leaf>().is_ok());
}

#[test]
fn downcast_mut_reaches_a_context_value() {
    let mut error = Error::new(Leaf).context(Marker(1)).context("outer");
    if let Some(marker) = error.downcast_mut::<Marker>() {
        marker.0 = 2;
    }
    assert_eq!(format!("{error:#}"), "outer: marker 2: leaf failure");
}

#[test]
fn boxed_standard_error_keeps_text_and_source() {
    let boxed: Box<dyn std::error::Error + Send + Sync> =
        crate::err!("in box").context("boxctx").into();
    assert_eq!(boxed.to_string(), "boxctx");
    assert_eq!(format!("{boxed:?}"), "boxctx\n\nCaused by:\n    in box");
    assert_eq!(
        boxed.source().map(ToString::to_string).as_deref(),
        Some("in box")
    );
}

#[test]
fn ensure_and_bail_format_like_err() {
    fn ensured() -> crate::Result<()> {
        crate::ensure!(1 + 1 == 3, "math {} broke", "really");
        Ok(())
    }
    fn bailed() -> crate::Result<()> {
        crate::bail!("braces {{}} kept");
    }
    fn ensure_holds() -> crate::Result<u8> {
        crate::ensure!(1 + 1 == 2, "never");
        Ok(7)
    }
    assert_eq!(format!("{:#}", ensured().unwrap_err()), "math really broke");
    assert_eq!(format!("{:#}", bailed().unwrap_err()), "braces {} kept");
    assert_eq!(ensure_holds().ok(), Some(7));
}

#[test]
fn result_debug_through_context_matches_unwrap_output() {
    let result: crate::Result<()> = Err(crate::err!("unwrap"));
    let error = result.context("ctx").unwrap_err();
    assert_eq!(format!("{error:?}"), "ctx\n\nCaused by:\n    unwrap");
}

#[test]
fn captured_backtrace_follows_the_causes() {
    let error = Error {
        layer: ThinBox::new(SourceLayer {
            context: None,
            backtrace: Backtrace::force_capture(),
            object: Failure(Leaf),
        }),
    }
    .context("outer");
    let debug = format!("{error:?}");
    assert!(
        debug.starts_with("outer\n\nCaused by:\n    leaf failure\n\nStack backtrace:\n"),
        "{debug}"
    );
    assert_eq!(debug, debug.trim_end());
    assert_eq!(format!("{error:#}"), "outer: leaf failure");
}

#[test]
fn boxed_source_keeps_its_chain() {
    let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(Middle { source: Leaf });
    let error = Error::from_boxed(boxed).context("watching logs");
    assert_eq!(
        format!("{error:#}"),
        "watching logs: middle failure\nsecond line: leaf failure"
    );
    assert_eq!(
        format!("{error:?}"),
        "watching logs\n\nCaused by:\n    0: middle failure\n       second line\n    1: leaf failure"
    );
    assert!(error.chain().any(<dyn std::error::Error>::is::<Middle>));
}

#[test]
fn as_ref_is_the_outermost_layer_with_its_causes() {
    let error = Error::new(Leaf).context("binding");
    let as_std: &(dyn std::error::Error + 'static) = error.as_ref();
    assert_eq!(as_std.to_string(), "binding");
    assert_eq!(
        as_std.source().map(ToString::to_string).as_deref(),
        Some("leaf failure")
    );
}

/// A context value that is not text, so it is kept as its own type.
#[derive(Debug, PartialEq, Eq)]
struct Step(u8);

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "step {}", self.0)
    }
}

/// Every way into a stack of layers (the source's own and context layers
/// above it): finding, changing and taking out values at each depth, and
/// moving the error to another thread.
#[test]
fn every_layer_is_reached_found_and_taken_apart() {
    let stack = || {
        Error::new(Leaf)
            .context(Step(1))
            .context("two")
            .context(Step(3))
            .context(String::from("four"))
    };

    let mut error = stack();
    assert_eq!(error.downcast_ref::<Step>(), Some(&Step(3)));
    error.downcast_mut::<Step>().unwrap().0 = 30;
    assert_eq!(
        format!("{error:#}"),
        "four: step 30: two: step 1: leaf failure"
    );
    let error = std::thread::spawn(move || error).join().unwrap();
    assert_eq!(error.downcast::<Step>().ok(), Some(Step(30)));

    assert_eq!(stack().downcast::<&str>().ok(), Some("two"));
    assert_eq!(stack().downcast::<String>().ok().as_deref(), Some("four"));
    assert!(stack().downcast::<Leaf>().is_ok());
    let unchanged = stack().downcast::<u8>().unwrap_err();
    assert_eq!(unchanged.chain().count(), 5);
}

/// Each kind's `value_type` (used to find values without a virtual call) is
/// the type of the value it hands out.
#[test]
fn value_types_match_the_values() {
    fn check(object: &impl SourceObject) {
        assert_eq!(object.value_type(), Any::type_id(object.value()));
    }
    check(&Failure(Leaf));
    check(&BoxedSource(Box::new(Leaf)));
    check(&Message("text"));
    check(&Message(String::from("text")));
    check(&Message(7_u8));
    check(&Absent("text"));
    check(&Absent(Step(1)));
    for context in [
        ContextRepr::Text(Text::Static("text")),
        ContextRepr::Text(Text::Owned(String::from("text"))),
        ContextRepr::Boxed(Box::new(Contextual(Step(1)))),
    ] {
        assert_eq!(context.value_type(), Any::type_id(context.value()));
    }
}
