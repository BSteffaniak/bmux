//! The agents plugin's generated provider and command handlers, run in both
//! packaging modes by `TestHost`.
//!
//! The contract test has no pane runtime, so no pane runs an agent: the snapshot is
//! empty. That still proves the provided interface is declared, routed and
//! answered (directly when bundled, as checked frames from a dynamic
//! library), and that the commands run through the generated handler trait.

use bmux_agents_plugin_api::agent_states::{self, AgentSnapshot};
use bmux_agents_plugin_api::agents_state;
use bmux_pane_runtime_plugin_api::pane_runtime_events::{self, PaneEvent};
use bmux_pane_runtime_plugin_api::pane_runtime_state::{
    self, FloatingPaneList, ForegroundJob, ForegroundObservation, PanePaddingState,
    PanePaddingStateError, PaneProcessIdentity, PaneProcessList, PaneScreenText, PaneSignals,
    PaneStateError, PaneSummary, SessionPaneList,
};
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_test::{Mode, TestHost, both_modes};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use switchy_uuid::Uuid;

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_agents_plugin::plugin_crate())
        .await?;

    let snapshot = host
        .client::<agents_state::v1::Client>()
        .list_agents()
        .await?;
    assert!(snapshot.panes.is_empty());
    let snapshot = host
        .remote::<agents_state::v1::Client>()
        .list_agents()
        .await?;
    assert!(snapshot.panes.is_empty());

    // An agent without an integration is refused before anything is written.
    let refused = host
        .command("bmux.agents", "install", &["not-an-agent"])
        .await;
    assert!(
        refused.is_err_and(|error| error.message.contains("no integration for `not-an-agent`")),
        "an unknown agent is refused"
    );
    let refused = host.command("bmux.agents", "report", &["dancing"]).await;
    assert!(
        refused.is_err_and(|error| error.message.contains("unknown state `dancing`")),
        "an unknown state is refused"
    );
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn agents_contract_in_both_modes() {
    both_modes(contract).await.unwrap();
}

const PANE: Uuid = Uuid::from_u128(0xa9e7);
const SESSION: Uuid = Uuid::from_u128(0x5e55);

/// A pane runtime with one pane, which runs an agent once `agent` is set.
struct FakePanes {
    agent: Arc<AtomicBool>,
}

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
        unserved()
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
        let command = if self.agent.load(Ordering::SeqCst) {
            "claude"
        } else {
            "sh"
        };
        Ok(Ok(vec![ForegroundJob {
            session_id: SESSION,
            pane_id: PANE,
            process_group_id: 40,
            commands: vec![command.to_string()],
            observation: ForegroundObservation::Known,
        }]))
    }

    async fn list_pane_signals(
        &self,
        _cx: &Call,
    ) -> author::Result<Result<Vec<PaneSignals>, PaneStateError>> {
        Ok(Ok(vec![PaneSignals {
            session_id: SESSION,
            pane_id: PANE,
            revision: 1,
            title: None,
            working_directory: None,
            progress: None,
            exit_status: None,
            notifications: 0,
            last_notification: None,
            bells: 0,
            report: None,
            reports: 0,
            screen_revision: 0,
            foreground_revision: u64::from(self.agent.load(Ordering::SeqCst)),
        }]))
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

/// Without an agent the observer runs no timer, and an agent that starts is
/// shown at once: the clock stands still from its event to its publication.
async fn an_agent_is_seen_from_sleep(mode: Mode) -> author::Result<()> {
    let agent = Arc::new(AtomicBool::new(false));
    let host = TestHost::new(mode)
        .virtual_clock()
        .fake::<dyn pane_runtime_state::v1::PaneRuntimeState, _>(FakePanes {
            agent: Arc::clone(&agent),
        })?;
    let bus = host.bus();
    bus.register_channel::<PaneEvent>(pane_runtime_events::EVENT_KIND);
    let host = host.load(bmux_agents_plugin::plugin_crate()).await?;
    let mut states = author::subscribe::<AgentSnapshot>(
        &host.services(),
        &agent_states::STATE_KIND,
        author::EventDelivery::State,
    )?;

    // The first pass, a second after the start, and the pause after it.
    for _ in 0..2 {
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, host.wait_for_timers(1))
            .await
            .map_err(|_| author::Error::failed(format!("{mode:?}: no first pass")))??;
        host.advance_to_next_timer()?;
    }
    let idle = switchy_async::time::timeout(Duration::from_millis(300), host.wait_for_timers(1));
    assert!(idle.await.is_err(), "{mode:?}: a timer without an agent");

    agent.store(true, Ordering::SeqCst);
    bus.emit(
        &pane_runtime_events::EVENT_KIND,
        PaneEvent::ForegroundChanged {
            session_id: SESSION,
            pane_id: PANE,
            revision: 1,
        },
    )
    .map_err(|error| author::Error::failed(error.to_string()))?;
    let shown = async {
        loop {
            match states.next().await {
                Some(Ok(snapshot)) if !snapshot.panes.is_empty() => return Ok(()),
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error),
                None => return Err(author::Error::failed("the state channel closed")),
            }
        }
    };
    switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, shown)
        .await
        .map_err(|_| author::Error::failed(format!("{mode:?}: the agent is not shown")))??;
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_is_seen_from_sleep_in_both_modes() {
    both_modes(an_agent_is_seen_from_sleep).await.unwrap();
}
