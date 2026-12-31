//! The user-agent stylesheet that puts CSS layout on the terminal cell grid, for the native
//! engine's cascade.

use crate::models::CellPixels;

/// The user-agent stylesheet that puts layout on the cell grid.
///
/// With `force_metrics`, font metrics are forced in the cascade (every font size takes one
/// row); without it the cascade keeps the page's font metrics and the backend normalizes
/// them for layout itself, so computed values stay the page's.
#[allow(clippy::too_many_lines)]
// One stylesheet, kept whole so its rules read in order.
pub fn cell_stylesheet(cell: CellPixels, family: Option<&str>, force_metrics: bool) -> String {
    let (width, height) = (cell.width, cell.height);
    let family = family.map_or_default(|family| format!("  font-family: {family} !important;\n"));
    let metrics = if force_metrics {
        format!(
            "  font-size: {font}px !important;
  line-height: {height}px !important;
  letter-spacing: 0 !important;
  word-spacing: 0 !important;
",
            font = u32::from(width) * 2
        )
    } else {
        String::new()
    };
    // Without forced metrics the backend zeroes the body margin for layout itself.
    let body = if force_metrics {
        "body { margin: 0; }\n"
    } else {
        ""
    };
    // Generated boxes take one-cell borders here; without forced metrics the backend
    // normalizes generated boxes itself, and universal pseudo-element rules (which make every
    // element cascade its pseudo-elements) stay out of the sheet.
    let (all, generated) = if force_metrics {
        (
            "*, *::before, *::after, *::marker",
            format!(
                "/* Element borders are normalized to one cell after the cascade, which keeps
   the page's widths visible long enough to tell thick edges from thin ones;
   generated boxes take one cell directly. */
*::before, *::after, *::marker {{
  border-top-width: {height}px !important;
  border-bottom-width: {height}px !important;
  border-left-width: {width}px !important;
  border-right-width: {width}px !important;
}}
"
            ),
        )
    } else {
        ("*", String::new())
    };
    // Without forced metrics the backend takes outlines away itself too: a rule for every
    // element would give each a style of its own here, where most have the page's.
    let every = if force_metrics {
        format!(
            "{all} {{
{family}{metrics}  font-variant-ligatures: none !important;
  outline-width: 0 !important;
}}
"
        )
    } else if family.is_empty() {
        String::new()
    } else {
        format!("{all} {{\n{family}}}\n")
    };
    format!(
        "{every}{generated}/* Unstyled text keeps the host's foreground: this sentinel stands for it
   (see `style::rgba`). */
:root {{ color: rgb(1, 2, 3); }}
/* Tables draw one grid: cells keep their own borders without spacing and
   drop the border shared with a previous cell or row. The table's own border
   takes no space; it is drawn on the cells' outer edges (see `walk`). */
table {{
  border-collapse: separate !important;
  border-spacing: 0 !important;
  border-top-width: 0 !important;
  border-right-width: 0 !important;
  border-bottom-width: 0 !important;
  border-left-width: 0 !important;
}}
table[border]:not([border=\"0\"]) {{ border-style: solid; }}
table[border]:not([border=\"0\"]) td, table[border]:not([border=\"0\"]) th {{
  border-style: solid;
}}
td + td, td + th, th + td, th + th {{ border-left-style: none !important; }}
tr + tr > td, tr + tr > th,
thead + tbody > tr:first-child > td, thead + tbody > tr:first-child > th,
tbody + tbody > tr:first-child > td, tbody + tbody > tr:first-child > th,
thead + tfoot > tr:first-child > td, thead + tfoot > tr:first-child > th,
tbody + tfoot > tr:first-child > td, tbody + tfoot > tr:first-child > th {{
  border-top-style: none !important;
}}
/* A closed <details> shows only its summary. The default sheet hides the
   other elements; bare text has no selector, so its anonymous lines take no
   height here and are not painted (see `walk`). */
details:not([open]) {{ line-height: 0 !important; }}
/* A rule is one line: its top edge. */
hr {{
  border-right-style: none;
  border-bottom-style: none;
  border-left-style: none;
}}
/* List types given as attributes (presentational hints the default sheet
   leaves out). */
ol[type=\"1\"], li[type=\"1\"] {{ list-style-type: decimal; }}
ol[type=\"a\" s], li[type=\"a\" s] {{ list-style-type: lower-alpha; }}
ol[type=\"A\" s], li[type=\"A\" s] {{ list-style-type: upper-alpha; }}
ol[type=\"i\" s], li[type=\"i\" s] {{ list-style-type: lower-roman; }}
ol[type=\"I\" s], li[type=\"I\" s] {{ list-style-type: upper-roman; }}
ul[type=\"disc\" i], li[type=\"disc\" i] {{ list-style-type: disc; }}
ul[type=\"circle\" i], li[type=\"circle\" i] {{ list-style-type: circle; }}
ul[type=\"square\" i], li[type=\"square\" i] {{ list-style-type: square; }}
/* A legend is as wide as its text, as in browsers (it interrupts the
   fieldset's top edge; see `walk`). */
legend {{ width: fit-content; max-width: 100%; }}
{body}img, svg, canvas, video {{ max-width: 100%; }}
/* Form controls paint their state as text (see `controls`): boxes and
   radios take three cells, selects show their choice in a box. */
input[type=checkbox i], input[type=radio i] {{
  box-sizing: content-box !important;
  width: {control}px !important;
  height: {height}px !important;
  padding: 0 !important;
  margin: 0 {width}px 0 0 !important;
  border-style: none !important;
}}
select {{
  display: inline-block !important;
  box-sizing: content-box !important;
  min-width: {select}px;
  height: {height}px !important;
  border-style: solid !important;
}}
select > * {{ display: none !important; }}
/* A range input paints its track and thumb as text (see `controls`). */
input[type=range i] {{
  box-sizing: content-box !important;
  width: {range}px;
  height: {height}px !important;
  padding: 0 !important;
  margin: 0 {width}px 0 0 !important;
  border-style: none !important;
}}
/* Controls the page leaves unstyled take the host's colors, like unstyled
   text, instead of a light browser look (same selectors as the default
   sheet, so these win by order). */
input,
textarea {{
  background-color: transparent;
  color: inherit;
}}
button,
input[type=\"submit\"],
input[type=\"reset\"],
input[type=\"button\"] {{
  background-color: transparent;
  color: inherit;
}}
select {{ background-color: transparent; color: inherit; }}
",
        control = u32::from(width) * 3,
        select = u32::from(width) * 12,
        range = u32::from(width) * 12,
    )
}
