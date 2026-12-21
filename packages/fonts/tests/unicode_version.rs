//! The shaper's Unicode property tables must use the same Unicode version as the
//! normalization data from `switchy_unicode_normalization` (and as `bmux_text`'s tables,
//! which `bmux_text`'s own `unicode_version` test ties to the rest of the stack).

#[test]
fn shaping_tables_match_normalization() {
    assert_eq!(
        bmux_fonts::shape::UNICODE_VERSION,
        switchy_unicode_normalization::UNICODE_VERSION
    );
}

#[cfg(feature = "text")]
#[test]
fn shaping_tables_match_bmux_text() {
    assert_eq!(
        bmux_fonts::shape::UNICODE_VERSION,
        bmux_text::UNICODE_VERSION
    );
}
