//! What a plugin stored is there after a power cut.

use std::path::Path;

use bmux_plugin::host_storage;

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
