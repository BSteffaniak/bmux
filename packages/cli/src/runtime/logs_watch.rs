use bmux_config::ConfigPaths;
use std::path::PathBuf;

pub fn active_log_file_path() -> PathBuf {
    active_log_file_path_at(&ConfigPaths::default())
}

pub(super) fn active_log_file_path_at(paths: &ConfigPaths) -> PathBuf {
    let segmented = paths
        .logs_dir()
        .join("server")
        .join("latest")
        .join("latest.log");
    if switchy_fs::exists(&segmented) {
        return segmented;
    }
    bmux_diagnostic_log::newest_segment(&paths.logs_dir().join("bmux.log"))
}
