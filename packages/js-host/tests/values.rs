//! `v8.serialize` and what belongs to it: `values_cases.txt` holds scripts and what Node 24 prints
//! for them.

mod support;

use bmux_js_host::Limits;
use support::{check, run_with};

#[test]
fn values_are_written_and_read_as_by_node() {
    check(include_str!("values_cases.txt"), |program| {
        let argv = vec!["bmux".to_string()];
        run_with(Limits::default(), argv, |host| host.run_code(program))
    });
}
