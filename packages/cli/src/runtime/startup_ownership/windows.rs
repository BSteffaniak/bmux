//! A managed companion's fence and proof on Windows.
use std::fs::File;
use std::path::Path;

use bmux_error::{Context as _, Result, ensure};
use bmux_windows_launch::{detached, files};

use super::bundle::{Selected, hash};

/// Keep the startup fence the launcher took and gave as standard input: nobody else can open
/// the file at `path` until the returned copy and the launcher's are closed.
pub(super) fn inherit_fence(path: &Path) -> Result<File> {
    let fence = detached::take_standard_input().context("cannot retain companion startup fence")?;
    ensure!(
        std::fs::symlink_metadata(path)?.is_file() && files::names(path, &fence),
        "companion startup fence descriptor does not match selected file"
    );
    ensure!(
        files::take(path)
            .context("inspect companion startup fence")?
            .is_none(),
        "companion startup fence is not held"
    );
    Ok(fence)
}

/// Prove that this process runs the selected companion. While the returned file is open,
/// nobody can change, rename or replace it.
pub(super) fn verify() -> Result<File> {
    let selected = Selected::from_environment()?;
    let executable = switchy_env::current_exe().context("locate candidate managed image")?;
    let open = |path: &Path| {
        files::open_unchanging(path)
            .with_context(|| format!("open managed artifact {}", path.display()))
    };
    let image = open(&executable)?;
    // Nothing can take the program's name any more, so this stays as it is found here.
    ensure!(
        files::is_running_program(&image).context("identify the running program")?,
        "selected pathname is not the executing program; preserve the original bundle"
    );
    ensure!(
        hash(image.try_clone()?)? == selected.executable,
        "executing companion digest differs from selected target"
    );
    let root = executable
        .parent()
        .context("managed image has no bundle root")?
        .canonicalize()?;
    let abi = if cfg!(target_env = "gnu") {
        "gnu"
    } else {
        "msvc"
    };
    let target = format!("{}-pc-windows-{abi}", std::env::consts::ARCH);
    let identify = |file: &File| files::identity(file).context("identify managed artifact");
    selected.verify_bundle(&root, &target, &identify(&image)?, open, identify)?;
    Ok(image)
}
