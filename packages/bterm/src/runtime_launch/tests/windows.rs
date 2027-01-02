//! Starting a companion on Windows, where the claim on the start is a file nobody else can open.
//!
//! The companion is this test program again, run as [`companion`].
use super::*;

const ROOT: &str = "BTERM_TEST_COMPANION_ROOT";

/// Counts its starts, is ready at once and ends when told to. Like the real one it keeps the
/// claim it is given.
#[test]
fn companion() {
    use std::io::Write as _;
    let Some(root) = std::env::var_os(ROOT) else {
        return;
    };
    let root = PathBuf::from(root);
    let claim = bmux_windows_launch::detached::take_standard_input().unwrap();
    assert!(bmux_windows_launch::files::names(
        &root.join("startup.lock"),
        &claim
    ));
    let mut launched = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("launched"))
        .unwrap();
    launched.write_all(b"launch\n").unwrap();
    if root.join("fail").exists() {
        eprintln!("bmux error: no room left");
        std::process::exit(23);
    }
    std::fs::write(root.join("ready"), b"").unwrap();
    while !root.join("release").exists() {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn spec(root: &Root) -> RuntimeLaunchSpec {
    let mut spec = root.spec();
    spec.executable = std::env::current_exe().unwrap();
    spec.arguments = [
        "--exact",
        "--nocapture",
        "runtime_launch::tests::windows::companion",
    ]
    .map(OsString::from)
    .into();
    spec.environment = ["SystemRoot", "TEMP"]
        .into_iter()
        .filter_map(|name| Some((name.into(), std::env::var_os(name)?)))
        .collect();
    spec.environment.insert(ROOT.into(), root.0.clone().into());
    spec
}

fn held(spec: &RuntimeLaunchSpec) -> bool {
    bmux_windows_launch::files::take(&spec.ownership_file)
        .unwrap()
        .is_none()
}

async fn until_free(spec: &RuntimeLaunchSpec) {
    switchy_async::time::timeout(HANG_GUARD, async {
        while held(spec) {
            switchy_async::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[switchy_async::test]
async fn two_windows_start_one_companion_which_keeps_the_claim() {
    let root = Root::new();
    let spec = spec(&root);
    let probe = || async {
        Ok(if root.0.join("ready").exists() {
            RuntimeProbe::Compatible
        } else {
            RuntimeProbe::Absent
        })
    };
    let (left, right) =
        switchy_async::join!(ensure_runtime(&spec, probe), ensure_runtime(&spec, probe));
    let outcomes = [left.unwrap(), right.unwrap()];
    let started =
        |outcome: &&RuntimeLaunchOutcome| matches!(outcome, RuntimeLaunchOutcome::Started { .. });
    assert_eq!(outcomes.iter().filter(started).count(), 1, "{outcomes:?}");
    assert_eq!(
        std::fs::read_to_string(root.0.join("launched")).unwrap(),
        "launch\n"
    );
    // Neither window holds it any more, but the companion does.
    assert!(held(&spec));
    std::fs::write(root.0.join("release"), b"").unwrap();
    until_free(&spec).await;
}

#[switchy_async::test]
async fn a_companion_that_ends_first_says_why_and_frees_the_claim() {
    let root = Root::new();
    let spec = spec(&root);
    std::fs::write(root.0.join("fail"), b"").unwrap();
    let error = ensure_runtime(&spec, || async { Ok(RuntimeProbe::Absent) })
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("exited before readiness"), "{error}");
    assert!(error.contains("bmux error: no room left"), "{error}");
    until_free(&spec).await;
}

/// A window that gives up leaves the companion running, and the claim with it.
#[switchy_async::test]
async fn a_cancelled_start_keeps_the_claim_until_the_companion_ends() {
    let root = Root::new();
    let spec = spec(&root);
    let mut launch = Box::pin(ensure_runtime(&spec, || async { Ok(RuntimeProbe::Absent) }));
    let launched = async {
        while !root.0.join("ready").exists() {
            switchy_async::time::sleep(Duration::from_millis(5)).await;
        }
    };
    switchy_async::select! {
        result = &mut launch => panic!("startup unexpectedly settled: {result:?}"),
        () = launched => {}
    }
    drop(launch);
    assert!(held(&spec));
    std::fs::write(root.0.join("release"), b"").unwrap();
    until_free(&spec).await;
}
