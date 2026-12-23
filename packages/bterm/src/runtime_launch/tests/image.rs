//! A launch executes the verified file, or nothing.
use super::*;
use crate::compatibility::TestBundle;

fn spec(root: &Root, bundle: &TestBundle) -> RuntimeLaunchSpec {
    // The shell reports which file it runs from, then stays until told to go. It also
    // ends with its directory (a test that panics) and with this process (one killed).
    let mut spec = shell_spec(
        root,
        &format!(
            "readlink /proc/$$/exe > done; echo \"$0\" >> done; tr '\\0' '\\n' < /proc/$$/cmdline | head -n 1 >> done; : > ready; while [ -f ready ] && [ ! -f release ] && kill -0 {}; do sleep 0.01; done",
            std::process::id()
        ),
    );
    spec.executable = bundle.companion();
    spec.image = Some(bundle.admitted());
    spec
}

fn probe(root: &Root) -> RuntimeProbe {
    if root.0.join("ready").exists() {
        RuntimeProbe::Compatible
    } else {
        RuntimeProbe::Absent
    }
}

#[switchy_async::test]
async fn the_companion_runs_from_its_verified_file_under_its_own_name() {
    let root = Root::new();
    let bundle = TestBundle::new();
    let spec = spec(&root, &bundle);
    let outcome = ensure_runtime(&spec, || async { Ok(probe(&root)) })
        .await
        .unwrap();
    assert!(matches!(outcome, RuntimeLaunchOutcome::Started { .. }));
    std::fs::write(root.0.join("release"), b"").unwrap();
    let path = bundle.companion().display().to_string();
    // What the kernel says runs, and the name the process was given, are the bundle's path.
    assert_eq!(
        std::fs::read_to_string(root.0.join("done")).unwrap(),
        format!("{path}\n{path}\n{path}\n")
    );
}

#[switchy_async::test]
async fn a_companion_swapped_just_before_the_launch_never_runs() {
    let root = Root::new();
    let bundle = TestBundle::new();
    let spec = spec(&root, &bundle);
    let error = ensure_runtime(&spec, || async {
        // The launcher looks for a running companion right before it starts one.
        if bundle.companion().exists() {
            std::fs::rename(bundle.impostor(), bundle.companion()).unwrap();
        }
        Ok(RuntimeProbe::Absent)
    })
    .await
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("verify companion before launch"),
        "{error:#}"
    );
    assert_eq!(std::fs::read(&spec.diagnostic_file).unwrap(), b"");
}
