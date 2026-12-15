//! Same-machine A/B latency comparison of two `bmux` builds.
//!
//! `ab-sample` runs one command under a baseline and a candidate build in
//! interleaved rounds, alternating which build goes first, so drift on the
//! machine (CPU frequency, a noisy neighbour, a cache warming up) lands on
//! both builds' observations of a round alike. `ab-compare` pairs each round's
//! two observations and asks `bmux_bench`'s paired bootstrap whether the
//! candidate is slower beyond a practical threshold.

use crate::{count_runtime_faults, parse_f64, parse_u64, read_json_file};
use bmux_bench::{Change, analysis};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

/// One build's side of an A/B run.
struct Side {
    bin: String,
    sandbox: PathBuf,
    out_json: String,
}

impl Side {
    /// The variables that keep every invocation inside this side's sandbox, so
    /// neither build reads state the other wrote.
    fn envs(&self) -> Result<Vec<(String, PathBuf)>, String> {
        let envs = [
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_RUNTIME_DIR", "runtime"),
            ("BMUX_STATE_DIR", "state"),
            ("BMUX_LOG_DIR", "logs"),
            ("TMPDIR", "tmp"),
        ]
        .into_iter()
        .map(|(key, dir)| (key.to_string(), self.sandbox.join(dir)))
        .collect::<Vec<_>>();
        for (_, dir) in &envs {
            fs::create_dir_all(dir)
                .map_err(|error| format!("failed creating {}: {error}", dir.display()))?;
        }
        Ok(envs)
    }
}

struct Observation {
    elapsed_ms: f64,
    stderr: String,
}

fn run_once(
    bin: &str,
    args: &[String],
    envs: &[(String, PathBuf)],
    allow_nonzero: bool,
    label: &str,
) -> Result<Observation, String> {
    let started = Instant::now();
    let output = Command::new(bin)
        .args(args)
        .envs(envs.iter().map(|(key, value)| (key, value)))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("failed executing {label} command {bin}: {error}"))?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    if !allow_nonzero && !output.status.success() {
        return Err(format!(
            "{label} command exited with status {}: {}",
            output.status.code().unwrap_or(1),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(Observation {
        elapsed_ms,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

fn next_value<'a>(args: &'a [String], index: usize, flag: &str) -> Result<&'a str, String> {
    args.get(index + 1)
        .map(String::as_str)
        .ok_or_else(|| format!("{flag} requires a value"))
}

/// `ab-sample`: interleaved rounds of one command under both builds.
///
/// Each side's observations are written in `sample`'s format, in round order,
/// so `report-latency`, `report-faults` and `report-json` read them unchanged
/// and observation `i` of both files belongs to round `i`.
pub fn run_ab_sample(args: &[String]) -> Result<(), String> {
    let mut iterations = None;
    let mut warmup = 0_usize;
    let mut allow_nonzero = false;
    let mut baseline_bin = None;
    let mut candidate_bin = None;
    let mut baseline_sandbox = None;
    let mut candidate_sandbox = None;
    let mut baseline_out = None;
    let mut candidate_out = None;

    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        if flag == "--" {
            index += 1;
            break;
        }
        let value = next_value(args, index, flag)?;
        match flag {
            "--iterations" => {
                iterations = Some(usize::try_from(parse_u64(value, flag)?).unwrap_or(usize::MAX));
            }
            "--warmup" => warmup = usize::try_from(parse_u64(value, flag)?).unwrap_or(usize::MAX),
            "--allow-nonzero" => {
                allow_nonzero = match value {
                    "0" => false,
                    "1" => true,
                    _ => return Err("--allow-nonzero expects 0 or 1".to_string()),
                };
            }
            "--baseline-bin" => baseline_bin = Some(value.to_string()),
            "--candidate-bin" => candidate_bin = Some(value.to_string()),
            "--baseline-sandbox" => baseline_sandbox = Some(PathBuf::from(value)),
            "--candidate-sandbox" => candidate_sandbox = Some(PathBuf::from(value)),
            "--baseline-out-json" => baseline_out = Some(value.to_string()),
            "--candidate-out-json" => candidate_out = Some(value.to_string()),
            other => return Err(format!("unknown argument for ab-sample: {other}")),
        }
        index += 2;
    }
    let command = &args[index..];
    if command.is_empty() {
        return Err("ab-sample requires bmux args after --".to_string());
    }
    let iterations = iterations.ok_or("--iterations is required")?;
    if iterations == 0 {
        return Err("--iterations must be positive".to_string());
    }
    let sides = [
        Side {
            bin: baseline_bin.ok_or("--baseline-bin is required")?,
            sandbox: baseline_sandbox.ok_or("--baseline-sandbox is required")?,
            out_json: baseline_out.ok_or("--baseline-out-json is required")?,
        },
        Side {
            bin: candidate_bin.ok_or("--candidate-bin is required")?,
            sandbox: candidate_sandbox.ok_or("--candidate-sandbox is required")?,
            out_json: candidate_out.ok_or("--candidate-out-json is required")?,
        },
    ];
    let labels = ["baseline", "candidate"];
    let envs = [sides[0].envs()?, sides[1].envs()?];

    let mut samples = [
        Vec::with_capacity(iterations),
        Vec::with_capacity(iterations),
    ];
    let mut faults = [(0_u64, 0_u64, 0_u64); 2];
    for round in 0..warmup + iterations {
        // Alternate which build goes first, so neither always inherits the
        // other's page cache or wakes the CPU from idle.
        let order = if round % 2 == 0 { [0, 1] } else { [1, 0] };
        for side in order {
            let observation = run_once(
                &sides[side].bin,
                command,
                &envs[side],
                allow_nonzero,
                labels[side],
            )?;
            if round < warmup {
                continue;
            }
            let counted = count_runtime_faults(&observation.stderr);
            faults[side].0 += counted.retries;
            faults[side].1 += counted.respawns;
            faults[side].2 += counted.timeouts;
            samples[side].push(observation.elapsed_ms);
        }
    }

    for side in 0..2 {
        let payload = json!({
            "samples_ms": samples[side],
            "runtime_faults": {
                "retries": faults[side].0,
                "respawns": faults[side].1,
                "timeouts": faults[side].2,
            },
            "phase_samples": [],
            "ab": {
                "side": labels[side],
                "bin": sides[side].bin,
                "command": command,
                "warmup_rounds": warmup,
                "interleaved": "alternating order; observation i of both sides is round i",
            },
        });
        let encoded = serde_json::to_vec_pretty(&payload)
            .map_err(|error| format!("failed encoding ab sample json: {error}"))?;
        fs::write(&sides[side].out_json, encoded)
            .map_err(|error| format!("failed writing {}: {error}", sides[side].out_json))?;
    }
    Ok(())
}

fn samples_of(path: &Path) -> Result<Vec<f64>, String> {
    let payload = read_json_file(&path.to_string_lossy())?;
    payload
        .get("samples_ms")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{} has no samples_ms array", path.display()))?
        .iter()
        .map(|value| {
            value
                .as_f64()
                .ok_or_else(|| format!("{} has a non-numeric sample", path.display()))
        })
        .collect()
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_unstable_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        f64::midpoint(sorted[mid - 1], sorted[mid])
    } else {
        sorted[mid]
    }
}

fn change_label(change: Change) -> &'static str {
    match change {
        Change::Faster => "FASTER",
        Change::Slower => "SLOWER",
        Change::NoMeaningfulChange => "NO_CHANGE",
        Change::Inconclusive => "INCONCLUSIVE",
        Change::Incompatible => "INCOMPATIBLE",
        Change::Unsupported => "UNSUPPORTED",
    }
}

fn fmt_percent(value: Option<f64>) -> String {
    value.map_or_else(|| "n/a".to_string(), |value| format!("{value:+.1}%"))
}

/// `ab-compare`: pair each scenario's baseline and candidate observations from
/// `ab-sample` and fail when the candidate is confidently slower than the
/// threshold.
pub fn run_ab_compare(args: &[String]) -> Result<(), String> {
    let mut input_dir = None;
    let mut threshold = None;
    let mut seed = 0x6a62_6d75_785f_6162_u64;
    let mut json_output = None;
    let mut markdown_output = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        let value = next_value(args, index, flag)?;
        match flag {
            "--input-dir" => input_dir = Some(PathBuf::from(value)),
            "--threshold-percent" => threshold = Some(parse_f64(value, flag)?),
            "--seed" => seed = parse_u64(value, flag)?,
            "--json-output" => json_output = Some(value.to_string()),
            "--markdown-output" => markdown_output = Some(value.to_string()),
            other => return Err(format!("unknown argument for ab-compare: {other}")),
        }
        index += 2;
    }
    let input_dir = input_dir.ok_or("--input-dir is required")?;
    let threshold = threshold.ok_or("--threshold-percent is required")?;

    let mut names = fs::read_dir(&input_dir)
        .map_err(|error| format!("failed reading {}: {error}", input_dir.display()))?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(".baseline.json"))
                .map(str::to_string)
        })
        .collect::<Vec<_>>();
    names.sort();
    if names.is_empty() {
        return Err(format!(
            "no <scenario>.baseline.json files in {}",
            input_dir.display()
        ));
    }

    let mut rows = Vec::new();
    let mut slower = Vec::new();
    let mut markdown = String::from(
        "| Scenario | Baseline median | Candidate median | Paired change | 95% CI | Verdict |\n\
         | --- | ---: | ---: | ---: | --- | --- |\n",
    );
    println!(
        "A/B paired comparison (threshold {threshold}%: SLOWER when the whole 95% CI exceeds it)"
    );
    for name in &names {
        let baseline = samples_of(&input_dir.join(format!("{name}.baseline.json")))?;
        let candidate = samples_of(&input_dir.join(format!("{name}.candidate.json")))?;
        let comparison = analysis::compare_paired(
            name, "wall_ms", "ms", &baseline, &candidate, threshold, seed,
        );
        let verdict = change_label(comparison.change);
        let base_median = median(&baseline);
        let cand_median = median(&candidate);
        let ci = format!(
            "[{}, {}]",
            fmt_percent(comparison.ci_low),
            fmt_percent(comparison.ci_high)
        );
        println!(
            "{name}: baseline={base_median:.1}ms candidate={cand_median:.1}ms pairs={} change={} ci={ci} verdict={verdict}",
            baseline.len(),
            fmt_percent(comparison.percent_change),
        );
        markdown.push_str(&format!(
            "| {name} | {base_median:.1} ms | {cand_median:.1} ms | {} | {ci} | {verdict} |\n",
            fmt_percent(comparison.percent_change)
        ));
        if comparison.change == Change::Slower {
            slower.push(name.clone());
        }
        rows.push(json!({
            "scenario": name,
            "pairs": baseline.len(),
            "baseline_median_ms": base_median,
            "candidate_median_ms": cand_median,
            "comparison": comparison,
        }));
    }

    if let Some(path) = json_output {
        let encoded = serde_json::to_vec_pretty(&json!({
            "threshold_percent": threshold,
            "seed": seed,
            "scenarios": rows,
        }))
        .map_err(|error| format!("failed encoding ab compare json: {error}"))?;
        fs::write(&path, encoded).map_err(|error| format!("failed writing {path}: {error}"))?;
    }
    if let Some(path) = markdown_output {
        fs::write(&path, &markdown).map_err(|error| format!("failed writing {path}: {error}"))?;
    }

    if slower.is_empty() {
        println!("A/B comparison passed: no scenario is slower beyond {threshold}%");
        Ok(())
    } else {
        Err(format!(
            "A/B comparison failed: candidate slower beyond {threshold}% in {}",
            slower.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::median;

    #[test]
    fn median_of_odd_and_even_counts() {
        assert!((median(&[3.0, 1.0, 2.0]) - 2.0).abs() < f64::EPSILON);
        assert!((median(&[4.0, 1.0, 3.0, 2.0]) - 2.5).abs() < f64::EPSILON);
    }
}
