//! What a plugin stored is there after a power cut.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bmux_plugin::host_storage;
use bmux_tabs_plugin::storage_migration::migrate;
use switchy_fs::simulator::{CrashPolicy, Fault, current_filesystem, set_operation_hook};

/// Run `body` as a simulated run for each of many seeds: what a power cut keeps is drawn.
fn for_many_seeds(body: fn()) {
    for seed in 0..64 {
        if let Err(panic) = switchy_thread::simulator::run(seed, body).result {
            eprintln!("seed {seed}");
            std::panic::resume_unwind(panic);
        }
    }
}

#[test]
fn a_stored_value_survives_a_power_cut() {
    for_many_seeds(|| {
        server::host::prepare_machine().unwrap();
        let path = host_storage::path(Path::new("/state/plugins"), "bmux.example", "value");
        assert_eq!(host_storage::read(&path).unwrap(), None);
        for value in [b"first", b"later"] {
            host_storage::write(&path, value).unwrap();
            server::host::cut_power().unwrap();
            assert_eq!(
                host_storage::read(&path).unwrap().as_deref(),
                Some(&value[..])
            );
        }
    });
}

#[test]
fn a_directory_someone_else_made_is_no_exception() {
    for_many_seeds(|| {
        server::host::prepare_machine().unwrap();
        let path = host_storage::path(Path::new("/state/plugins"), "bmux.example", "value");
        switchy_fs::sync::create_dir_all(path.parent().unwrap()).unwrap();
        host_storage::write(&path, b"value").unwrap();
        server::host::cut_power().unwrap();
        assert_eq!(
            host_storage::read(&path).unwrap().as_deref(),
            Some(&b"value"[..])
        );
    });
}

/// The machine or the process ends, as `end` says, at the `operation`th thing `body` asks of
/// the disk, and nothing it asks from then on is done. Returns whether `body` was still at it.
fn ends_during(operation: u64, end: CrashPolicy, body: impl FnOnce()) -> bool {
    let left = Arc::new(AtomicU64::new(operation));
    let counted = Arc::clone(&left);
    set_operation_hook(Some(Arc::new(move |class| {
        let disk = current_filesystem();
        match counted.load(Ordering::Relaxed) {
            0 => disk.inject_fault(class, Fault::Io),
            1 => {
                counted.store(0, Ordering::Relaxed);
                disk.crash(&end);
                disk.inject_fault(class, Fault::Io);
            }
            more => counted.store(more - 1, Ordering::Relaxed),
        }
    })));
    body();
    set_operation_hook(None);
    current_filesystem().clear_injected_faults();
    left.load(Ordering::Relaxed) == 0
}

#[test]
fn a_power_cut_during_a_write_leaves_the_old_or_the_new_value_whole() {
    for_many_seeds(|| {
        for operation in 1.. {
            let path = host_storage::path(
                Path::new("/state/plugins"),
                &format!("bmux.example{operation}"),
                "value",
            );
            server::host::prepare_machine().unwrap();
            let mut stored: Vec<&[u8]> = Vec::new();
            let interrupted = ends_during(operation, CrashPolicy::power_loss(), || {
                for value in [&b"first"[..], b"later"] {
                    if host_storage::write(&path, value).is_err() {
                        break;
                    }
                    stored.push(value);
                }
            });
            server::host::cut_power().unwrap();
            let found = host_storage::read(&path).unwrap();
            let next = [&b"first"[..], b"later"].get(stored.len()).copied();
            assert!(
                found.as_deref() == stored.last().copied()
                    || (interrupted && found.as_deref() == next),
                "at operation {operation}, after {stored:?}: {found:?}"
            );
            if !interrupted {
                break;
            }
        }
    });
}

#[test]
fn tabs_stored_under_the_old_name_survive_every_interrupted_migration() {
    const FILES: [(&str, &str); 2] = [("windows.order", "tabs.order"), ("other", "other")];
    fn found(data: &Path, name: &str) -> Option<Vec<u8>> {
        host_storage::read(&host_storage::path(data, "bmux.tabs", name)).unwrap()
    }
    for end in [CrashPolicy::process_crash, CrashPolicy::power_loss] {
        for seed in 0..16 {
            let run = switchy_thread::simulator::run(seed, move || {
                server::host::prepare_machine().unwrap();
                for operation in 1.. {
                    let data = format!("/state/plugins{operation}");
                    let data = Path::new(&data);
                    for (old, _) in FILES {
                        let path = host_storage::path(data, "bmux.windows", old);
                        host_storage::write(&path, old.as_bytes()).unwrap();
                    }
                    let interrupted = ends_during(operation, end(), || {
                        let _ = migrate(data);
                    });
                    // The next start stores something, and then the power goes.
                    migrate(data).unwrap();
                    let new = host_storage::path(data, "bmux.tabs", "new");
                    host_storage::write(&new, b"new").unwrap();
                    server::host::cut_power().unwrap();
                    migrate(data).unwrap();
                    assert_eq!(found(data, "new").as_deref(), Some(&b"new"[..]));
                    for (old, new) in FILES {
                        assert_eq!(found(data, new).as_deref(), Some(old.as_bytes()));
                    }
                    if !interrupted {
                        break;
                    }
                }
            });
            if let Err(panic) = run.result {
                eprintln!("seed {seed}");
                std::panic::resume_unwind(panic);
            }
        }
    }
}
