//! Modules whose `*_cases.txt` holds scripts and what Node 24 prints for them.

mod support;

use std::time::Duration;

use bmux_js_host::Limits;
use support::{SLOW_CLOCK, check, run_with};

fn check_all(cases: &str) {
    check(cases, |program| {
        let argv = vec!["bmux".to_string()];
        // A script that never ends is a failure like others.
        let limits = Limits {
            turn_time: Some(Duration::from_secs(60)),
            ..Limits::default()
        };
        run_with(limits, argv, |host| host.run_code(program))
    });
}

#[test]
fn values_are_written_and_read_as_by_node() {
    check_all(include_str!("values_cases.txt"));
}

#[test]
fn a_console_of_its_own_prints_as_in_node() {
    check_all(include_str!("console_cases.txt"));
}

#[test]
fn domains_get_the_errors_that_node_gives_them() {
    check_all(include_str!("domain_cases.txt"));
}

#[test]
fn modules_that_cannot_act_answer_as_in_node() {
    check_all(include_str!("stand_ins_cases.txt"));
}

#[test]
fn marks_and_measures_are_as_in_node() {
    check_all(include_str!("performance_cases.txt"));
}

/// Of the exact times, the cases print tens of milliseconds.
#[test]
fn timers_come_when_they_do_in_node() {
    check(include_str!("timers_cases.txt"), |program| {
        let argv = vec!["bmux".to_string(), SLOW_CLOCK.to_string()];
        run_with(Limits::default(), argv, |host| host.run_code(program))
    });
}

#[test]
fn contexts_and_their_scripts_are_as_in_node() {
    check_all(include_str!("vm_cases.txt"));
}

/// Before the first case is what all begin with.
#[test]
fn lines_are_read_and_edited_as_in_node() {
    let mut all = include_str!("readline_cases.txt").replace("\r\n", "\n");
    if cfg!(windows) {
        // As in Node, Ctrl-Z does nothing there.
        all = all.replace("\nSIGTSTP\n", "\n");
    }
    let (tools, _) = all.split_once("### ").unwrap();
    check(&all, |program| {
        let argv = vec!["bmux".to_string()];
        let limits = Limits {
            turn_time: Some(Duration::from_secs(60)),
            ..Limits::default()
        };
        run_with(limits, argv, |host| {
            host.run_code(&format!("{tools}{program}"))
        })
    });
}
