//! A standalone command must not acquire server identity or ingress authority.
#![cfg(feature = "bundled-plugin-connections")]

#[path = "support/stable_executable.rs"]
mod stable_executable;
use std::process::Command;

#[test]
fn revoke_without_device_on_a_fresh_install_reports_usage_not_lifecycle_failure() {
    let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let config = root.join("config.toml");
    std::fs::write(&config, "[plugins]\ndisabled = []\n").unwrap();
    let mut command = Command::new(stable_executable::cargo_bin(env!("CARGO_BIN_EXE_bmux")));
    command
        .current_dir(&root)
        .env_clear()
        // Executable digests are proofs shared by the run, not configuration.
        .envs(
            std::env::var_os("BMUX_EXECUTABLE_DIGEST_CACHE")
                .map(|cache| ("BMUX_EXECUTABLE_DIGEST_CACHE", cache)),
        )
        .env("HOME", &root)
        .env("BMUX_CONFIG", config)
        .env("BMUX_LOG_LEVEL", "error")
        .env("TOKIO_WORKER_THREADS", "1")
        .env("NO_COLOR", "1");
    for kind in ["config", "runtime", "data", "state", "log"] {
        command.env(
            format!("BMUX_{}_DIR", kind.to_ascii_uppercase()),
            root.join(kind),
        );
    }
    let output = command.args(["remote", "revoke"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("required arguments were not provided")
            && stderr.contains(&format!(
                "Usage: bmux{} remote revoke <DEVICE>",
                std::env::consts::EXE_SUFFIX
            )),
        "unexpected usage error: {stderr}"
    );
    assert!(
        !root.join("runtime").exists(),
        "validation created a server runtime"
    );
}
