use super::logs_watch::active_log_file_path;
use bmux_config::ConfigPaths;
use bmux_error::{Context, Result};
use moosicbox_log_watch::{line_matches_since, parse_since_cutoff};
use std::io::{self, Read, Seek, Write};
use std::time::Duration;

pub fn run_logs_tail(lines: usize, since: Option<&str>, follow: bool) -> Result<u8> {
    let path = active_log_file_path();
    if !path.exists() {
        println!(
            "no log file in {} (expected prefix: bmux.log)",
            ConfigPaths::default().logs_dir().display()
        );
        return Ok(0);
    }

    let since_cutoff = match since {
        Some(value) => Some(parse_since_cutoff(value)?),
        None => None,
    };

    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("failed reading log file {}", path.display()))?;
    let all_lines = content
        .lines()
        .filter(|line| line_matches_since(line, since_cutoff))
        .collect::<Vec<_>>();
    let start = all_lines.len().saturating_sub(lines.max(1));
    for line in &all_lines[start..] {
        println!("{line}");
    }

    if !follow {
        return Ok(0);
    }

    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .open(&path)
        .with_context(|| format!("failed opening log file {}", path.display()))?;
    let mut read_offset = file
        .metadata()
        .with_context(|| format!("failed reading metadata for {}", path.display()))?
        .len();

    loop {
        let metadata = file
            .metadata()
            .with_context(|| format!("failed reading metadata for {}", path.display()))?;
        let file_len = metadata.len();
        if file_len < read_offset {
            read_offset = 0;
        }
        if file_len > read_offset {
            file.seek(std::io::SeekFrom::Start(read_offset))
                .with_context(|| format!("failed seeking {}", path.display()))?;
            let mut chunk = String::new();
            file.read_to_string(&mut chunk)
                .with_context(|| format!("failed reading appended logs from {}", path.display()))?;
            if !chunk.is_empty() {
                print!("{chunk}");
                io::stdout().flush().context("failed flushing log output")?;
            }
            read_offset = file_len;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(test)]
mod tests {
    use crate::logs_watch::{
        LogFilterCaseMode, LogFilterKind, LogFilterRule, compile_filter_regex,
        line_visible_in_watch, logs_watch_filter_rule_to_state, logs_watch_filter_state_to_rule,
        normalize_logs_watch_profile,
    };

    #[test]
    fn compile_filter_regex_supports_case_modes() {
        let sensitive = compile_filter_regex("error", LogFilterCaseMode::Sensitive)
            .expect("sensitive regex should compile");
        let insensitive = compile_filter_regex("error", LogFilterCaseMode::Insensitive)
            .expect("insensitive regex should compile");

        assert!(sensitive.is_match("error line"));
        assert!(!sensitive.is_match("ERROR line"));
        assert!(insensitive.is_match("ERROR line"));
    }

    #[test]
    fn line_visible_in_watch_respects_include_and_exclude_rules() {
        let filters = vec![
            LogFilterRule::new(
                LogFilterKind::Include,
                "server".to_string(),
                LogFilterCaseMode::Sensitive,
            ),
            LogFilterRule::new(
                LogFilterKind::Exclude,
                "listening".to_string(),
                LogFilterCaseMode::Sensitive,
            ),
        ];

        assert!(!line_visible_in_watch(
            "INFO bmux server listening",
            &filters,
            None
        ));
        assert!(line_visible_in_watch(
            "INFO bmux server started",
            &filters,
            None
        ));
        assert!(!line_visible_in_watch("INFO unrelated", &filters, None));
    }

    #[test]
    fn line_visible_in_watch_supports_quick_filter() {
        assert!(line_visible_in_watch(
            "INFO subsystem ready",
            &[],
            Some("subsystem")
        ));
        assert!(!line_visible_in_watch(
            "INFO subsystem ready",
            &[],
            Some("error")
        ));
    }

    #[test]
    fn normalize_logs_watch_profile_defaults_and_validates() {
        assert_eq!(
            normalize_logs_watch_profile(None).expect("default profile should resolve"),
            "default"
        );
        assert_eq!(
            normalize_logs_watch_profile(Some("incident_db"))
                .expect("valid profile should resolve"),
            "incident_db"
        );
        assert!(normalize_logs_watch_profile(Some("bad name")).is_err());
        assert!(normalize_logs_watch_profile(Some("")).is_err());
    }

    #[test]
    fn logs_watch_filter_state_roundtrip_preserves_case_and_enabled() {
        let mut rule = LogFilterRule::new(
            LogFilterKind::Exclude,
            "server listening".to_string(),
            LogFilterCaseMode::Insensitive,
        );
        rule.enabled = false;
        let state = logs_watch_filter_rule_to_state(&rule);
        let roundtrip = logs_watch_filter_state_to_rule(state);
        assert!(matches!(roundtrip.kind, LogFilterKind::Exclude));
        assert!(matches!(
            roundtrip.case_mode,
            LogFilterCaseMode::Insensitive
        ));
        assert!(!roundtrip.enabled);
        assert_eq!(roundtrip.pattern, "server listening");
    }
}
