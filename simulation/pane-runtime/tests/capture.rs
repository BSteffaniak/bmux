//! An execution's output capture on a disk that fails and loses power: what was reported as
//! saved is there, and what is there was written.

use std::collections::BTreeSet;

use bmux_pane_runtime_plugin::simulation::capture_after_power_loss;

#[test]
fn a_capture_keeps_what_it_reported_as_saved() {
    let mut stages = BTreeSet::new();
    for seed in 0..3000 {
        let outcome = switchy_thread::simulator::run(seed, || {
            let stream = switchy_simulation::stream("pane-runtime-sim::capture");
            capture_after_power_loss(&mut |bound| {
                stream
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .below(bound)
            })
        });
        let result = match outcome.result {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        };
        match result {
            Ok(failure) => {
                stages.insert(failure.map_or_else(String::new, |failure| {
                    failure.split(':').next().unwrap_or_default().to_owned()
                }));
            }
            Err(error) => panic!("seed {seed}: {error}"),
        }
    }
    // The power went at every step of a save, and without a failure before it.
    let expected = [
        "",
        "create state staging file",
        "flush capture append",
        "flush state staging file",
        "publish durable state replacement",
        "start capture segment",
        "write capture frame",
        "write state staging file",
    ];
    assert_eq!(stages, expected.map(str::to_owned).into());
}
