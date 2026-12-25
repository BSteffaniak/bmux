//! What a plugin starts through the SDK's process API is a process of the run.

use bmux_plugin_runtime::{
    background::BackgroundTasks,
    rt::{
        io::HostIo,
        process::{Command, Stdio},
    },
};
use switchy_async::io::{AsyncReadExt as _, AsyncWriteExt as _};
use switchy_pty::simulator::{self, Config, Faults, Personality};

/// Run `plugin` as a plugin that may start processes, on a system of each kind.
fn on_every_system<F: Future<Output = ()> + Send + 'static>(plugin: fn(Personality) -> F) {
    for personality in [Personality::Linux, Personality::MacOs, Personality::Windows] {
        let outcome = switchy_thread::simulator::run(1, move || {
            switchy_time::simulator::set_step_multiplier(1);
            simulator::configure(Config {
                personality,
                pid_reuse: 0.0,
                faults: Faults::default(),
            });
            simulator::register_program("shout", |process| {
                let mut buffer = [0_u8; 64];
                while let Ok(read @ 1..) = process.read(&mut buffer) {
                    if process.write(&buffer[..read].to_ascii_uppercase()).is_err() {
                        return 1;
                    }
                }
                3
            });
            let runtime = switchy_async::runtime::Builder::new().build().unwrap();
            runtime.block_on(async move {
                let tasks = BackgroundTasks::new().with_host_io([HostIo::Process].iter().collect());
                tasks.scoped(plugin(personality)).await;
            });
        });
        if let Err(panic) = outcome.result {
            std::panic::resume_unwind(panic);
        }
    }
}

#[test]
fn a_plugins_child_reads_answers_and_exits() {
    on_every_system(|_| async {
        let mut child = Command::new("shout")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(child.id().is_some());
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"hello").await.unwrap();
        drop(stdin);
        let mut said = String::new();
        let mut stdout = child.stdout.take().unwrap();
        stdout.read_to_string(&mut said).await.unwrap();
        assert_eq!(said, "HELLO");
        assert_eq!(child.wait().await.unwrap().code(), Some(3));
    });
}

#[test]
fn a_killed_child_ends_as_its_system_says() {
    on_every_system(|personality| async move {
        let mut child = Command::new("shout").stdin(Stdio::piped()).spawn().unwrap();
        child.kill().await.unwrap();
        let code = child.wait().await.unwrap().code();
        let expected = (personality == Personality::Windows).then_some(1);
        assert_eq!(code, expected, "{personality:?}");
    });
}

#[test]
fn a_program_the_run_does_not_have_is_not_found() {
    on_every_system(|_| async {
        let error = Command::new("git").output().await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    });
}
