//! Earlier builds' stable links are removed only once no process runs them.
#[path = "support/stable_executable.rs"]
mod stable_executable;

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const HOLDER: &str = "BMUX_STABLE_EXECUTABLE_HOLDER";

/// A fake build of `name` whose identity is its `length`.
fn fake_build(directory: &Path, name: &str, length: usize) -> PathBuf {
    let build = directory.join(format!("build-{length}"));
    std::fs::create_dir_all(&build).expect("create build directory");
    let path = build.join(name);
    std::fs::write(&path, vec![b'x'; length]).expect("write fake build");
    path
}

#[test]
fn earlier_build_survives_while_another_process_runs_it() {
    if let Some(uplifted) = std::env::var_os(HOLDER) {
        // Holder: resolve the build, report its link, and keep running until the
        // parent closes stdin.
        let link = stable_executable::cargo_bin(uplifted.to_str().expect("utf-8 path"));
        println!("{}", link.display());
        std::io::stdout().flush().expect("flush");
        let _ = std::io::stdin().lines().count();
        return;
    }
    let name = format!("reaper-probe-{}", std::process::id());
    // Beside the published links, so they can be hard links of these builds.
    let scratch = Path::new(env!("CARGO_TARGET_TMPDIR")).join(&name);
    let first = fake_build(&scratch, &name, 1);
    let second = fake_build(&scratch, &name, 2);
    let third = fake_build(&scratch, &name, 3);

    let mut holder = Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "earlier_build_survives_while_another_process_runs_it",
            "--nocapture",
        ])
        .env(HOLDER, &first)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn holder");
    let mut line = String::new();
    // The holder prints its link once it holds it; test harness lines may precede.
    let mut reader = BufReader::new(holder.stdout.take().expect("holder stdout"));
    let first_link = loop {
        line.clear();
        assert_ne!(
            reader.read_line(&mut line).expect("read holder"),
            0,
            "holder exited"
        );
        let candidate = PathBuf::from(line.trim());
        if candidate.ends_with(&name) {
            break candidate;
        }
    };
    assert_ne!(first_link, first, "holder fell back to the uplifted path");

    let second_link = stable_executable::cargo_bin(second.to_str().expect("utf-8 path"));
    assert_ne!(second_link, second, "fell back to the uplifted path");
    assert!(
        first_link.exists(),
        "a newer build removed an earlier build another process still runs"
    );

    drop(holder.stdin.take());
    assert!(
        holder.wait().expect("wait holder").success(),
        "holder failed"
    );

    // A test's scratch directory beside the links, named after the executable but
    // not a published build, is never reaped.
    let unrelated = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("stable-executables")
        .join(format!("{name}-git-source-scratch"));
    std::fs::create_dir_all(&unrelated).expect("create unrelated scratch directory");

    let third_link = stable_executable::cargo_bin(third.to_str().expect("utf-8 path"));
    assert_ne!(third_link, third, "fell back to the uplifted path");
    assert!(
        unrelated.exists(),
        "the reaper removed a directory that is not a published build"
    );
    let _ = std::fs::remove_dir_all(&unrelated);
    assert!(
        !first_link.exists(),
        "an earlier build no process runs was kept"
    );
    assert!(
        second_link.exists(),
        "a newer build removed an earlier build this process still runs"
    );
    for link in [second_link, third_link] {
        let _ = std::fs::remove_dir_all(link.parent().expect("build directory"));
    }
    let _ = std::fs::remove_dir_all(scratch);
}
