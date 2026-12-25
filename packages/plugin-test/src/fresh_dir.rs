//! Directories of a host's own, for tests that do not name one.

/// A fresh, empty data directory for one host, under [`bmux_test_tmp::root`]
/// (`BMUX_TEST_TMP_ROOT` when set).
pub fn data_dir() -> bmux_test_tmp::FixtureDir {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    bmux_test_tmp::FixtureDir::create(&format!(
        "bmux-test-host-{}-{unique}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
    .expect("create the test host data directory")
}
