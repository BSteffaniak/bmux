//! When a companion's start runs out of time.
use super::super::startup_budget::record_launched;
use super::*;

fn claim(spec: &RuntimeLaunchSpec) -> std::fs::File {
    OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&spec.ownership_file)
        .unwrap()
}

#[test]
fn diagnostics_and_a_claimed_runtime_are_progress_and_waiting_is_not() {
    let root = Root::new();
    let mut spec = root.spec();
    spec.limit = HANG_GUARD * 10;
    let mut budget = StartupBudget::new(&spec);
    let mut deadline = budget.deadline();
    let mut progressed = |budget: &mut StartupBudget, state: &RuntimeProbe| {
        budget.observe(Some(state), None);
        let moved = budget.deadline() > deadline;
        deadline = budget.deadline();
        moved
    };
    assert!(!progressed(&mut budget, &RuntimeProbe::Absent));
    assert!(progressed(&mut budget, &RuntimeProbe::Starting));
    assert!(!progressed(&mut budget, &RuntimeProbe::Starting));
    std::fs::write(&spec.diagnostic_file, "phase one\n").unwrap();
    assert!(progressed(&mut budget, &RuntimeProbe::Starting));
    assert!(!progressed(&mut budget, &RuntimeProbe::Starting));
}

/// The companion's own work counts for the window that launched it and, through the claim, for
/// one that waits; a process doing nothing counts for neither.
#[test]
fn a_working_companion_keeps_its_start_alive_and_an_idle_one_does_not() {
    let root = Root::new();
    let mut spec = root.spec();
    spec.limit = HANG_GUARD * 10;
    let mut launcher = StartupBudget::new(&spec);
    let mut waiter = StartupBudget::new(&spec);
    let mut idle = if cfg!(windows) {
        let mut ping = Command::new("ping");
        ping.args(["-n", "600", "127.0.0.1"]).stdout(Stdio::null());
        ping
    } else {
        let mut sleep = Command::new("sleep");
        sleep.arg("600");
        sleep
    }
    .spawn()
    .unwrap();
    launcher.observe(None, Some(idle.id()));
    let deadline = launcher.deadline();
    launcher.observe(None, Some(idle.id()));
    assert_eq!(launcher.deadline(), deadline);
    idle.kill().unwrap();
    idle.wait().unwrap();

    record_launched(&spec.ownership_file, &claim(&spec), std::process::id()).unwrap();
    let (launched, waited) = (launcher.deadline(), waiter.deadline());
    let hang = Instant::now() + HANG_GUARD;
    for _ in 0..3 {
        let before = (launcher.deadline(), waiter.deadline());
        // Observing is work too: this ends once this process has done enough of it.
        while launcher.deadline() == before.0 || waiter.deadline() == before.1 {
            assert!(Instant::now() < hang);
            launcher.observe(None, Some(std::process::id()));
            waiter.observe(None, None);
        }
    }
    assert!(launcher.deadline() > launched && waiter.deadline() > waited);
}

#[test]
fn a_busy_start_still_ends_at_its_limit_and_says_which_bound_ran_out() {
    let root = Root::new();
    let mut spec = root.spec();
    spec.limit = Duration::from_nanos(1);
    let mut busy = StartupBudget::new(&spec);
    std::fs::write(&spec.diagnostic_file, "still busy\n").unwrap();
    busy.observe(None, None);
    let limit = busy.check().unwrap_err().to_string();
    assert!(limit.contains("still not ready after"), "{limit}");

    let mut spec = root.spec();
    spec.timeout = Duration::from_nanos(1);
    let stalled = StartupBudget::new(&spec).check().unwrap_err().to_string();
    assert!(stalled.contains("no progress for"), "{stalled}");
    for message in [limit, stalled] {
        assert!(message.contains(spec.diagnostic_file.to_str().unwrap()));
        assert!(message.contains("left running"));
    }
}
