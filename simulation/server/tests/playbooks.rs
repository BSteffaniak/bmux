//! What becomes of a managed playbook whose program ends or breaks at any moment.

use std::{path::PathBuf, time::Duration};

use bmux_playbook::managed::{ManagedRun, OwnerGone};
use bmux_playbook_plugin::simulation::Attempts;
use bmux_playbook_plugin_api::playbook_types::Preparation;
use switchy_fs::sync as fs;
use switchy_pty::simulator::{self, Config, Faults, Personality, Process};
use switchy_thread::thread::sleep;
use switchy_uuid::Uuid;

const PROGRAM: &str = "/usr/bin/bmux";
const SOURCE: &str = "/state/one.playbook";

/// Answer the probe, or `run` with the attempt's directories and generation.
fn program(process: &Process, run: impl FnOnce(PathBuf, PathBuf, u64)) -> i32 {
    let variable = |name: &str| process.env(name).unwrap_or_default().to_owned();
    let probe = variable("BMUX_PLAYBOOK_PROTOCOL_PROBE");
    if !probe.is_empty() {
        fs::write(probe, b"bmux-playbook-worker-v1").unwrap();
        return 0;
    }
    run(
        variable("BMUX_PLAYBOOK_MANAGED_ROOT").into(),
        variable("BMUX_PLAYBOOK_MANAGED_RUNTIME_DIR").into(),
        variable("BMUX_PLAYBOOK_MANAGED_GENERATION")
            .parse()
            .unwrap(),
    );
    0
}

/// Run `scenario` with an attempt that `program` plays.
fn with_attempt(seed: u64, program: fn(&mut Process) -> i32, scenario: fn(&mut Attempts, u64)) {
    let outcome = switchy_thread::simulator::run(seed, move || {
        switchy_time::simulator::set_step_multiplier(1);
        simulator::configure(Config {
            personality: Personality::Linux,
            pid_reuse: 0.0,
            faults: Faults::default(),
        });
        simulator::register_program("bmux", program);
        for directory in ["/usr/bin", "/state", "/tmp"] {
            fs::create_dir_all(directory).unwrap();
        }
        fs::write(PROGRAM, "the program").unwrap();
        fs::write(SOURCE, "new-session\n").unwrap();
        let mut attempts = Attempts::default();
        let attempt = attempts
            .start(Preparation {
                request_id: Uuid::new_v4().to_string(),
                source: SOURCE.to_owned(),
                allowed_root: "/state".to_owned(),
                expected_closure_sha256: bmux_playbook::parser::source_closure_sha256(
                    SOURCE.as_ref(),
                    "/state".as_ref(),
                )
                .unwrap(),
                executable: PROGRAM.to_owned(),
                attempts_root: "/state".to_owned(),
                playback_speed: String::new(),
                trusted_executable_input: true,
            })
            .unwrap();
        scenario(&mut attempts, attempt);
        simulator::kill_all();
    });
    if let Err(panic) = outcome.result {
        eprintln!("seed {seed}");
        std::panic::resume_unwind(panic);
    }
}

/// The program's last report is there before the program is gone, so one that is gone was
/// never "without acknowledgement", whenever the plugin looks.
#[test]
fn a_program_that_cleaned_up_and_ended_is_settled() {
    for seed in 0..500 {
        with_attempt(
            seed,
            |process| {
                program(process, |root, runtime, generation| {
                    let run =
                        ManagedRun::new(root, Some(runtime), generation, OwnerGone::default())
                            .unwrap();
                    run.publish("stopping", 1, None, false, None).unwrap();
                    run.publish("settled", 1, None, true, None).unwrap();
                })
            },
            |attempts, attempt| {
                loop {
                    let seen = attempts.status(attempt).unwrap();
                    assert_ne!(seen.phase, "cleanup-failed", "{seen:?}");
                    if !attempts.has_program(attempt) {
                        assert_eq!(seen.phase, "settled", "{seen:?}");
                        assert!(seen.cleanup_acknowledged, "{seen:?}");
                        assert!(!switchy_fs::exists(&seen.runtime_dir), "{seen:?}");
                        break;
                    }
                }
            },
        );
    }
}

/// A report nobody can read neither hides that the program ended nor saves it from being
/// killed when it does not stop.
#[test]
fn a_program_whose_report_is_garbled_is_seen_to_end() {
    for hangs in [false, true] {
        with_attempt(
            1,
            if hangs {
                |process| {
                    let code = program(process, |root, _, _| {
                        fs::write(root.join("runner.json"), "{").unwrap();
                    });
                    if process.env("BMUX_PLAYBOOK_PROTOCOL_PROBE").is_none() {
                        process.sleep(Duration::from_hours(1));
                    }
                    code
                }
            } else {
                |process| {
                    program(process, |root, _, _| {
                        fs::write(root.join("runner.json"), "{").unwrap();
                    })
                }
            },
            |attempts, attempt| {
                // Its report cannot be read, which is told.
                while attempts.status(attempt).is_ok() {
                    sleep(Duration::from_millis(1));
                }
                for _ in 0..200 {
                    let _ = attempts.stop(attempt);
                    let _ = attempts.status(attempt);
                    if !attempts.has_program(attempt) {
                        return;
                    }
                    sleep(Duration::from_millis(100));
                }
                panic!("its end was never seen");
            },
        );
    }
}
