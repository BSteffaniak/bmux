//! The generated identifier, property and case tables must use the same Unicode version as
//! `switchy_unicode_normalization` (normalization and `Changes_When_NFKC_Casefolded`), so
//! version skew fails CI.

#[test]
fn unicode_versions_agree() {
    assert_eq!(
        bmux_js::UNICODE_VERSION,
        switchy_unicode_normalization::UNICODE_VERSION
    );
}
