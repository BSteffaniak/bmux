use crate::diagnostics_cli::WatchOptions;
use bmux_error::Result;

use crate::logs_watch::log_watch_error;
use std::path::Path;

const BMUX_DIAGNOSTICS_TITLE: &str = "bmux diagnostics";
/// What the names of the segments begin with: `events.jsonl`, `events.1.jsonl`
/// and so on. The one written to last is the one to watch.
const BMUX_DIAGNOSTICS_EVENTS_PREFIX: &str = "events.";

pub fn run_diagnostics_watch(state_dir: &Path, options: WatchOptions) -> Result<u8> {
    let dir = state_dir.join("diagnostics");
    moosicbox_log_watch::run_watch(moosicbox_log_watch::WatchRunConfig {
        title: BMUX_DIAGNOSTICS_TITLE.to_string(),
        source: Some(moosicbox_log_watch::WatchSource::DirectoryPrefix {
            log_dir: dir.clone(),
            log_file_prefix: BMUX_DIAGNOSTICS_EVENTS_PREFIX.to_string(),
        }),
        input_format: moosicbox_log_watch::WatchInputFormat::JsonLines(
            moosicbox_log_watch::JsonLinesWatchConfig {
                columns: vec![
                    moosicbox_log_watch::JsonLineColumn::new("TIME", "timestamp_ms").width(14),
                    moosicbox_log_watch::JsonLineColumn::new("LVL", "level").width(5),
                    moosicbox_log_watch::JsonLineColumn::new("COMPONENT", "component").width(28),
                    moosicbox_log_watch::JsonLineColumn::new("MESSAGE", "message"),
                ],
            },
        ),
        log_dir: dir.clone(),
        log_file_prefix: BMUX_DIAGNOSTICS_EVENTS_PREFIX.to_string(),
        lines: options.lines,
        since: options.since,
        profile: options.profile,
        include: options.include,
        include_i: options.include_i,
        exclude: options.exclude,
        exclude_i: options.exclude_i,
        state_file: Some(dir.join("watch-profiles.json")),
    })
    .map_err(log_watch_error)?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::BMUX_DIAGNOSTICS_EVENTS_PREFIX;
    use moosicbox_log_watch::active_log_file_path;
    use std::time::{Duration, SystemTime};

    #[test]
    fn watches_the_segment_written_to_last() {
        let dir = std::env::temp_dir().join(format!("bmux-events-watch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let written = SystemTime::now() - Duration::from_secs(60);
        let watched = [
            ("events.jsonl", 0),
            ("events.1.jsonl", 1),
            // Neither is a segment.
            (".events.jsonl.lock", 2),
            ("watch-profiles.json", 3),
        ]
        .map(|(name, seconds)| {
            let file = std::fs::File::create(dir.join(name)).unwrap();
            file.set_modified(written + Duration::from_secs(seconds))
                .unwrap();
            active_log_file_path(&dir, BMUX_DIAGNOSTICS_EVENTS_PREFIX)
        });
        std::fs::remove_dir_all(&dir).unwrap();
        let next = dir.join("events.1.jsonl");
        assert_eq!(
            watched,
            [dir.join("events.jsonl"), next.clone(), next.clone(), next]
        );
    }
}
