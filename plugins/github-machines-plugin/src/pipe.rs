//! [dumbpipe](https://github.com/n0-computer/dumbpipe), which reaches computers
//! that take no incoming connections. It only carries SSH, which protects itself.
use crate::github::{failed, unsupported};
use bmux_machines_plugin_api::machine_types::MachineError;
use bmux_plugin_sdk::rt::process::{Command, Stdio};
use std::path::{Path, PathBuf};

const VERSION: &str = "0.40.4";
/// The published builds with their checksums, as in `machine.yml`.
const BUILDS: [(&str, &str, &str); 4] = [
    (
        "linux",
        "x86_64",
        "579cca9f0a52fe5ffff4e5872afa70c5d7c35f9400e271d5fdfc2f2eb0799d46",
    ),
    (
        "linux",
        "aarch64",
        "71da64f13fec9f429626ea42df36d91fbed3b3b8e8dedd4038f41661d0eed9d7",
    ),
    (
        "macos",
        "aarch64",
        "5d445cc123d9d615ae12f0e2a8e98d256cbc0692ff43b44d7418df6abccb6a77",
    ),
    (
        "macos",
        "x86_64",
        "4152777ec2a53aa625db23eaeb0315d01f8c06074c7564f0970f079a5ca60c99",
    ),
];

/// Runs as `sh -c INSTALL HOME PROGRAM ADDRESS CHECKSUM`. It works in a directory
/// of its own, because another process may do the same.
const INSTALL: &str = r#"set -e
new=$(mktemp -d "$0/dumbpipe-new.XXXXXX")
trap 'rm -rf "$new"' EXIT
curl -fsSL --retry 2 -o "$new/archive" "$2"
if command -v sha256sum >/dev/null; then sum=$(sha256sum <"$new/archive"); else sum=$(shasum -a 256 <"$new/archive"); fi
if [ "${sum%% *}" != "$3" ]; then echo "the download does not match its checksum" >&2; exit 1; fi
tar -xzf "$new/archive" -C "$new"
mv "$new/dumbpipe" "$1"
"#;

/// The program in `home`, downloaded when it is not there yet.
pub async fn ensure(home: &Path) -> Result<PathBuf, MachineError> {
    let program = home.join(format!("dumbpipe-{VERSION}"));
    if program.exists() {
        return Ok(program);
    }
    let (system, machine) = (std::env::consts::OS, std::env::consts::ARCH);
    let sum = BUILDS
        .iter()
        .find(|(os, arch, _)| (*os, *arch) == (system, machine))
        .map(|(_, _, sum)| *sum)
        .ok_or_else(|| {
            unsupported(&format!(
                "GitHub machines cannot be reached from {system} on {machine}"
            ))
        })?;
    let system = if system == "macos" { "darwin" } else { system };
    let address = format!(
        "https://github.com/n0-computer/dumbpipe/releases/download/v{VERSION}/dumbpipe-v{VERSION}-{system}-{machine}.tar.gz"
    );
    install(home, &program, &address, sum)
        .await
        .map_err(|error| failed(format!("could not install dumbpipe: {error}")))?;
    Ok(program)
}

async fn install(home: &Path, program: &Path, address: &str, sum: &str) -> Result<(), String> {
    std::fs::create_dir_all(home).map_err(|error| error.to_string())?;
    let output = Command::new("sh")
        .args(["-c", INSTALL])
        .arg(home)
        .arg(program)
        .args([address, sum])
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|error| error.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use bmux_plugin_runtime::background::BackgroundTasks;
    use bmux_plugin_sdk::rt::io::{HostIo, HostIoSet};
    use switchy_fs::standard::temp_dir::tempdir;

    async fn granted<T>(work: impl Future<Output = T>) -> T {
        BackgroundTasks::new()
            .with_host_io(HostIoSet::NONE.with(HostIo::Process))
            .scoped(work)
            .await
    }

    #[switchy_async::test]
    async fn only_the_expected_download_is_installed() {
        let home = tempdir().unwrap();
        let archive = home.path().join("archive.tar.gz");
        let packed = std::process::Command::new("sh")
            .current_dir(home.path())
            .args([
                "-c",
                "mkdir source && printf program >source/dumbpipe && tar -czf archive.tar.gz -C source ./dumbpipe &&
                if command -v sha256sum >/dev/null; then sha256sum archive.tar.gz; else shasum -a 256 archive.tar.gz; fi",
            ])
            .output()
            .unwrap();
        let sum = String::from_utf8(packed.stdout).unwrap();
        let sum = sum.split(' ').next().unwrap();
        let address = format!("file://{}", archive.display());
        let program = home.path().join("installed");
        granted(async {
            let wrong = install(home.path(), &program, &address, &"0".repeat(64)).await;
            assert!(wrong.unwrap_err().contains("checksum"));
            assert!(!program.exists());
            install(home.path(), &program, &address, sum).await.unwrap();
        })
        .await;
        assert_eq!(std::fs::read(&program).unwrap(), b"program");
    }

    #[test]
    fn runners_and_this_computer_use_the_same_builds() {
        assert!(crate::github::WORKFLOW.contains(&format!("/v{VERSION}/dumbpipe-v{VERSION}-")));
        for (_, _, sum) in BUILDS {
            assert!(crate::github::WORKFLOW.contains(sum));
        }
    }
}
