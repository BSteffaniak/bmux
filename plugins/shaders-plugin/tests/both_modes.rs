//! The shaders plugin's providers and commands, run in both packaging modes by `TestHost`: a
//! window registers and is found, and what no window can carry out is refused.
//!
//! The test host keeps no retained state for clients, so commands do not reach a window here;
//! `registry` and `server` have their own tests, and bterm the window's side.

use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_shaders_plugin_api::shaders_late_types::{Late, Question, SlowAnswer};
use bmux_shaders_plugin_api::shaders_types::{Available, Report, ShaderCommand};
use bmux_shaders_plugin_api::{
    shaders_control_v1, shaders_late_state_v1, shaders_late_v1, shaders_state_v1, shaders_window_v1,
};

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_shaders_plugin::plugin_crate())
        .await?;
    let state = host.remote::<shaders_state_v1::v1::Client>();
    assert!(state.windows().await?.is_empty(), "{mode:?}");

    // Only an attached window can report, and only for itself.
    let nobody = host.remote::<shaders_window_v1::v1::Client>();
    let refused = nobody.report(0, Report::default()).await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.message.contains("only an attached window reports")),
        "{mode:?}: {refused:?}"
    );

    let client = switchy_uuid::Uuid::from_u128(0xF1);
    let window = host.remote_as_client::<shaders_window_v1::v1::Client>(client);
    let report = Report {
        on: true,
        adapter: "a GPU".into(),
        shaders: vec![Available {
            name: "crt".into(),
            origin: "built-in".into(),
        }],
        ..Report::default()
    };
    let orders = window.report(0, report.clone()).await?;
    assert!(orders.commands.is_empty(), "{mode:?}");
    let windows = state.windows().await?;
    assert_eq!(windows.len(), 1, "{mode:?}");
    assert_eq!(windows[0].client, client);
    assert_eq!(windows[0].report, report);

    // A window from before there were questions: it says nothing of them, and is asked none.
    let late = host.remote::<shaders_late_state_v1::v1::Client>();
    let mine = host.remote_as_client::<shaders_late_state_v1::v1::Client>(client);
    assert_eq!(mine.mine().await?, None, "{mode:?}");
    assert_eq!(late.windows().await?, [], "{mode:?}");
    let answers = host.remote::<shaders_late_v1::v1::Client>();
    let shader = || "crt@window".to_owned();
    let refused = answers.answer(Some(client), shader(), None, SlowAnswer::Keep);
    assert!(refused.await?.is_err(), "{mode:?}");
    assert!(host.command("bmux.shaders", "status", &[]).await.is_ok());

    let said = Late {
        question: Some(Question {
            number: 1,
            key: shader(),
            ..Question::default()
        }),
        ..Late::default()
    };
    let window = host.remote_as_client::<shaders_late_v1::v1::Client>(client);
    let given = window.report(0, said.clone()).await?;
    assert!(given.given.is_empty(), "{mode:?}");
    assert_eq!(mine.mine().await?, Some(said), "{mode:?}");
    assert_eq!(late.windows().await?.len(), 1, "{mode:?}");

    let control = host.remote::<shaders_control_v1::v1::Client>();
    let other = switchy_uuid::Uuid::from_u128(0xF2);
    let refused = control.run(Some(other), ShaderCommand::Reset).await?;
    assert!(refused.is_err(), "{mode:?}: {refused:?}");

    let refused = host.command("bmux.shaders", "set", &["crt"]).await;
    assert!(refused.is_err(), "{mode:?}: {refused:?}");
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn shaders_contract_in_both_modes() {
    both_modes(contract).await.unwrap();
}
