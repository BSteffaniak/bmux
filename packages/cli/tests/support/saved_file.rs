//! The file that a server saves its state in.
use super::support::{HANG_GUARD, ServerEnv, assert_success};
use bmux_snapshot_plugin_api::SNAPSHOT_FILE_NAME;
use std::time::{Duration, Instant};

pub fn snapshot_file(env: &ServerEnv) -> std::path::PathBuf {
    env.data_dir.join("runtime").join(SNAPSHOT_FILE_NAME)
}

/// The saved file as it is now, for [`put_back`].
pub fn kept_file(env: &ServerEnv) -> Vec<u8> {
    std::fs::read(snapshot_file(env)).expect("a saved file")
}

/// Put back a file that has what was closed since: what is closed leaves the server's file in
/// a moment, however long other changes wait.
pub async fn put_back(env: &ServerEnv, kept: &[u8]) {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        assert_success(&env.run(&["server", "save"]), "save what was closed");
        std::fs::write(snapshot_file(env), kept).expect("put the file back");
        // Longer than the server waits with something closed that it is told of late.
        switchy_async::time::sleep(Duration::from_secs(1)).await;
        if kept_file(env) == kept {
            return;
        }
        assert!(Instant::now() < deadline, "the server keeps saving");
    }
}
