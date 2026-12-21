//! `Intl` end to end (the conformance suite is test262's intl402 in `tests/test262.rs`).

use bmux_js::{Runtime, RuntimeOptions};

fn eval_with(options: RuntimeOptions, src: &str) -> String {
    let mut rt = Runtime::new(options);
    match rt.eval_script(src, "intl.js") {
        Ok(v) => rt.display_value(&v),
        Err(e) => format!("error: {e}"),
    }
}

fn eval(src: &str) -> String {
    eval_with(RuntimeOptions::default(), src)
}

#[test]
fn numbers() {
    assert_eq!(eval("(1234567.891).toLocaleString()"), "1,234,567.891");
    assert_eq!(
        eval("new Intl.NumberFormat('en-US', {style:'currency', currency:'USD'}).format(-1234.5)"),
        "-$1,234.50"
    );
    assert_eq!(
        eval("new Intl.NumberFormat('en', {notation:'compact'}).format(1234567)"),
        "1.2M"
    );
    assert_eq!(
        eval("new Intl.NumberFormat('en', {maximumFractionDigits: 2}).format('1.005')"),
        "1.01"
    );
    assert_eq!(
        eval("new Intl.NumberFormat('en', {maximumFractionDigits: 2}).format(1.005)"),
        "1"
    );
    assert_eq!(eval("new Intl.NumberFormat('en').formatRange(3, 5)"), "3–5");
}

#[test]
fn plural_rules_lists_and_relative_times() {
    assert_eq!(
        eval("new Intl.PluralRules('en', {type:'ordinal'}).select(23)"),
        "few"
    );
    assert_eq!(
        eval("new Intl.ListFormat('en').format(['a','b','c'])"),
        "a, b, and c"
    );
    assert_eq!(
        eval("new Intl.RelativeTimeFormat('en', {numeric:'auto'}).format(-1, 'day')"),
        "yesterday"
    );
}

#[test]
fn dates_in_fixed_zones() {
    assert_eq!(
        eval(
            "new Date(Date.UTC(2020, 0, 15, 13, 5, 9)).toLocaleString('en-US', {timeZone: 'UTC'})"
        ),
        "1/15/2020, 1:05:09\u{202f}PM"
    );
    assert_eq!(
        eval("new Intl.DateTimeFormat('en', {hour:'numeric', timeZone:'Etc/GMT-3'}).format(0)"),
        "3\u{202f}AM"
    );
}

#[test]
fn collation_and_segments() {
    assert_eq!(
        eval("['b','a','B','á','A'].sort(new Intl.Collator('en').compare).join()"),
        "a,A,á,b,B"
    );
    assert_eq!(
        eval(
            "[...new Intl.Segmenter('en', {granularity:'word'}).segment('Hi, you')].filter(s => s.isWordLike).length"
        ),
        "2"
    );
}

#[cfg(feature = "intl-tzdb")]
#[test]
fn named_time_zones() {
    let src = "new Intl.DateTimeFormat('en-US', {timeZone: 'America/New_York', hour: 'numeric', \
               minute: '2-digit', timeZoneName: 'short'}).format(Date.UTC(2024, 6, 1, 16))";
    assert_eq!(eval(src), "12:00\u{202f}PM EDT");
    let src = "new Intl.DateTimeFormat('en-US', {timeZone: 'Asia/Kolkata', hour: 'numeric', minute: '2-digit'}).format(0)";
    assert_eq!(eval(src), "5:30\u{202f}AM");
    // The host's zone drives Date local time.
    let opts = RuntimeOptions {
        time_zone: Some("Europe/Berlin".into()),
        ..RuntimeOptions::default()
    };
    assert_eq!(
        eval_with(
            opts,
            "[new Date(2024, 0, 1).getTimezoneOffset(), new Date(2024, 6, 1).getTimezoneOffset(), new Date(2024, 6, 1).getHours()].join()"
        ),
        "-60,-120,0"
    );
    assert_eq!(
        eval("Intl.supportedValuesOf('timeZone').includes('Europe/Paris')"),
        "true"
    );
}

#[test]
fn intl_is_a_lazy_but_ordinary_global() {
    assert_eq!(
        eval(
            "const d = Object.getOwnPropertyDescriptor(globalThis, 'Intl'); [typeof d.value, d.writable, d.enumerable, d.configurable].join()"
        ),
        "object,true,false,true"
    );
    assert_eq!(eval("typeof Intl.NumberFormat"), "function");
    assert_eq!(eval("Intl = 1; Intl"), "1");
    assert_eq!(eval("delete globalThis.Intl; typeof Intl"), "undefined");
    assert_eq!(
        eval("(5).toLocaleString('en', {minimumFractionDigits: 1})"),
        "5.0"
    );
}
