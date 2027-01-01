//! The performance plugin's generated providers, run in both packaging modes
//! by `TestHost`: its own state and commands, and the theme plugin's
//! settings-provider protocol, through which the performance theme edits the
//! header settings.

use std::collections::BTreeMap;

use bmux_pane_runtime_plugin_api::pane_runtime_state::{
    self, FloatingPaneList, ForegroundJob, PanePaddingState, PanePaddingStateError,
    PaneProcessIdentity, PaneProcessList, PaneScreenText, PaneSignals, PaneStateError, PaneSummary,
    SessionPaneList,
};
use bmux_performance_plugin_api::{
    METRICS_STATE_KIND, THEME_HEADER_STATE_KIND, ThemeHeaderSettings, performance_state,
};
use bmux_plugin_sdk::author::Call;
use bmux_plugin_sdk::{PromptRequest, author};
use bmux_plugin_test::{Mode, TestHost, both_modes};
use bmux_theme_plugin_api::{FormValue, theme_settings_commands, theme_settings_form};
use switchy_uuid::Uuid;

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_performance_plugin::plugin_crate())
        .await?;
    let state = host.remote::<performance_state::v1::Client>();
    let form = host.remote::<theme_settings_form::v1::Client>();
    let commands = host.remote::<theme_settings_commands::v1::Client>();

    // The form is filled from the defaults the theme passes.
    let built = form
        .build_form(br#"{"sample_interval_ms":2500}"#.to_vec())
        .await?;
    let request = PromptRequest::try_from(built).expect("the form decodes");
    let encoded = serde_json::to_string(&request).expect("the form encodes");
    assert!(encoded.contains("2500"), "{mode:?}: {encoded}");

    // Stored settings apply, normalized, and answer what is now in effect.
    let applied = commands
        .set_settings(br#"{"sample_interval_ms":1}"#.to_vec())
        .await?;
    let applied: ThemeHeaderSettings = serde_json::from_slice(&applied).expect("settings JSON");
    assert_eq!(applied.sample_interval_ms, 500, "{mode:?}");
    assert_eq!(
        state.get_theme_header_settings().await?,
        applied,
        "{mode:?}"
    );

    // A submitted form applies the same way.
    let values = BTreeMap::from([(
        "sample_interval_ms".to_string(),
        FormValue::Integer { value: 3_000 },
    )]);
    let applied: ThemeHeaderSettings =
        serde_json::from_slice(&commands.apply_form(values).await?).expect("settings JSON");
    assert_eq!(applied.sample_interval_ms, 3_000, "{mode:?}");

    // Reset returns to the defaults, as settings that set nothing do.
    commands.reset_settings().await?;
    let reset = state.get_theme_header_settings().await?;
    assert_ne!(reset.sample_interval_ms, 3_000, "{mode:?}");
    let defaults: ThemeHeaderSettings =
        serde_json::from_slice(&commands.set_settings(b"{}".to_vec()).await?)
            .expect("settings JSON");
    assert_eq!(reset, defaults, "{mode:?}");
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn performance_contract_in_both_modes() {
    both_modes(contract).await.unwrap();
}

/// The panes the fake pane runtime reports: one, running this test process.
const PANE: Uuid = Uuid::from_u128(0x9e7f);
const SESSION: Uuid = Uuid::from_u128(0x5e55);

/// A pane runtime that reports one pane whose process is this test.
struct FakePanes;

fn unserved<T>() -> author::Result<Result<T, PaneStateError>> {
    Ok(Err(PaneStateError::SessionNotFound))
}

impl pane_runtime_state::v1::PaneRuntimeState for FakePanes {
    async fn pane_padding(
        &self,
        _cx: &Call,
        _session_id: Uuid,
        _pane_id: Option<Uuid>,
    ) -> author::Result<Result<PanePaddingState, PanePaddingStateError>> {
        Err(author::Error::unavailable("not served by the fake"))
    }

    async fn padding_target_panes(
        &self,
        _cx: &Call,
        _session_id: Option<Uuid>,
    ) -> author::Result<Result<Vec<Uuid>, PanePaddingStateError>> {
        Err(author::Error::unavailable("not served by the fake"))
    }

    async fn list_panes(
        &self,
        _cx: &Call,
        _session_id: Option<Uuid>,
    ) -> author::Result<Result<SessionPaneList, PaneStateError>> {
        unserved()
    }

    async fn get_pane(
        &self,
        _cx: &Call,
        _session_id: Uuid,
        _pane_id: Uuid,
    ) -> author::Result<Result<PaneSummary, PaneStateError>> {
        unserved()
    }

    async fn list_floating_panes(
        &self,
        _cx: &Call,
        _session_id: Uuid,
    ) -> author::Result<Result<FloatingPaneList, PaneStateError>> {
        unserved()
    }

    async fn list_pane_processes(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<PaneProcessList, PaneStateError>> {
        Ok(Ok(PaneProcessList {
            panes: vec![PaneProcessIdentity {
                session_id: SESSION,
                pane_id: PANE,
                pid: Some(std::process::id()),
                process_group_id: None,
            }],
        }))
    }

    async fn get_pane_process(
        &self,
        _cx: &Call,
        _session_id: Uuid,
        _pane_id: Uuid,
    ) -> author::Result<Result<PaneProcessIdentity, PaneStateError>> {
        unserved()
    }

    async fn list_foreground_jobs(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<Vec<ForegroundJob>, PaneStateError>> {
        unserved()
    }

    async fn list_pane_signals(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<Vec<PaneSignals>, PaneStateError>> {
        unserved()
    }

    async fn pane_screen_text(
        &self,
        _cx: &Call,
        _session_id: Uuid,
        _pane_id: Uuid,
    ) -> author::Result<Result<PaneScreenText, PaneStateError>> {
        unserved()
    }
}

/// Wait for the next retained state value `accept` takes, as the JSON a
/// decoration script receives it.
async fn next_state(
    mode: Mode,
    metrics: &mut author::Subscription<serde_json::Value>,
    what: &str,
    accept: impl Fn(&serde_json::Value) -> bool,
) -> author::Result<serde_json::Value> {
    let wait = async {
        loop {
            match metrics.next().await {
                Some(Ok(value)) if accept(&value) => return Ok(value),
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error),
                None => return Err(author::Error::failed("the state channel closed")),
            }
        }
    };
    switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, wait)
        .await
        .map_err(|_| author::Error::failed(format!("{mode:?}: no state with {what}")))?
}

/// [`next_state`] of the sampler's, firing the timers it waits for: its
/// period, unless it was woken, and the time a first CPU figure is measured
/// over.
async fn next_sample(
    host: &TestHost,
    mode: Mode,
    metrics: &mut author::Subscription<serde_json::Value>,
    what: &str,
    accept: impl Fn(&serde_json::Value) -> bool,
) -> author::Result<serde_json::Value> {
    let mut sampled = std::pin::pin!(next_state(mode, metrics, what, accept));
    loop {
        switchy_async::select! {
            sampled = &mut sampled => return sampled,
            waiting = host.wait_for_timers(1) => {
                waiting?;
                // The sampler may have been woken since, and wait no more.
                let _ = host.advance_to_next_timer();
            }
        }
    }
}

/// The sampler measures each pane's process tree from the pane runtime's
/// process list and publishes it on the retained metrics channel the
/// performance theme's decoration script reads; beside it, the retained
/// header settings channel carries the settings chosen in the theme's form.
async fn metrics_flow(mode: Mode) -> author::Result<()> {
    // The sampler's period runs on the test host's virtual clock: the test
    // fires it instead of waiting it out.
    let host = TestHost::new(mode)
        .virtual_clock()
        .fake::<dyn pane_runtime_state::v1::PaneRuntimeState, _>(FakePanes)?
        .load(bmux_performance_plugin::plugin_crate())
        .await?;
    let mut metrics = author::subscribe::<serde_json::Value>(
        &host.services(),
        &METRICS_STATE_KIND,
        author::EventDelivery::State,
    )?;
    let mut header = author::subscribe::<serde_json::Value>(
        &host.services(),
        &THEME_HEADER_STATE_KIND,
        author::EventDelivery::State,
    )?;
    let pane = PANE.to_string();

    // The pane's figures are this process's: available, with its memory and
    // at least itself counted.
    let sampled = next_sample(&host, mode, &mut metrics, "the pane measured", |value| {
        value["panes"][&pane]["available"] == true
    })
    .await?;
    let figures = &sampled["panes"][&pane];
    assert!(
        figures["memory_bytes"].as_u64() > Some(0),
        "{mode:?}: {figures}"
    );
    assert!(
        figures["process_count"].as_u64() >= Some(1),
        "{mode:?}: {figures}"
    );
    assert!(
        figures["cpu_normalized_percent"].is_number(),
        "{mode:?}: {figures}"
    );
    let defaults = next_state(mode, &mut header, "the default settings", |_| true).await?;
    assert_eq!(
        defaults["metrics"],
        serde_json::json!(["cpu", "memory", "process_count"]),
        "{mode:?}: the default header shows every figure"
    );
    assert_eq!(defaults["enabled"], true, "{mode:?}: {defaults}");

    // Settings submitted through the theme's form reach the header channel,
    // and the header's interval paces sampling instead of the default
    // watch's.
    let commands = host.remote::<theme_settings_commands::v1::Client>();
    let values = BTreeMap::from([
        (
            "metrics".to_string(),
            FormValue::Multi {
                values: vec!["memory".to_string()],
            },
        ),
        (
            "sample_interval_ms".to_string(),
            FormValue::Integer { value: 5_000 },
        ),
    ]);
    commands.apply_form(values).await?;
    let applied = next_state(mode, &mut header, "the submitted settings", |value| {
        value["metrics"] == serde_json::json!(["memory"])
    })
    .await?;
    assert_eq!(applied["sample_interval_ms"], 5_000, "{mode:?}: {applied}");
    let sampled = next_sample(&host, mode, &mut metrics, "the header's watch", |value| {
        value["watches"]
            .as_array()
            .is_some_and(|watches| watches.iter().any(|watch| watch["interval_ms"] == 5_000))
            && value["panes"][&pane]["available"] == true
    })
    .await?;
    let watches = sampled["watches"].as_array().expect("watches");
    assert_eq!(watches.len(), 1, "{mode:?}: {watches:?}");
    assert_eq!(watches[0]["interval_ms"], 5_000, "{mode:?}: {watches:?}");
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(feature = "simulator", ignore = "measures this process, a real one")]
async fn metrics_reach_the_header_channel_in_both_modes() {
    both_modes(metrics_flow).await.unwrap();
}
