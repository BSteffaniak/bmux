//! In a process of its own: the bound is the whole process's.
use bmux_plugin_runtime::{begin_shutdown, give_up_shutdown, shutdown_given_up, teardown_timeout};
use std::time::Duration;

/// A plugin that does not end costs a stop its limit once, not once for its
/// teardown and again for the runtime's release.
#[test]
fn a_process_that_ends_waits_once_for_its_plugins() {
    begin_shutdown();
    let first = teardown_timeout();
    assert!(first <= Duration::from_secs(10), "{first:?}");
    std::thread::sleep(Duration::from_millis(50));
    assert!(teardown_timeout() + Duration::from_millis(50) <= first);
    assert!(!shutdown_given_up());
    give_up_shutdown();
    assert!(shutdown_given_up());
    assert_eq!(teardown_timeout(), Duration::from_secs(1));
}
