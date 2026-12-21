//! Every owned Unicode table in the text stack must use the same Unicode version as
//! `switchy_unicode_normalization` (and `switchy_url`), so version skew fails CI.

#[test]
fn unicode_versions_agree() {
    let expected = switchy_unicode_normalization::UNICODE_VERSION;
    assert_eq!(bmux_text::UNICODE_VERSION, expected, "bmux_text");
    assert_eq!(
        bmux_unicode_segmentation::UNICODE_VERSION,
        expected,
        "bmux_unicode_segmentation"
    );
    assert_eq!(
        bmux_cell_geometry::UNICODE_VERSION,
        expected,
        "bmux_cell_geometry"
    );
}
