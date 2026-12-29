//! The tab-bar plugin's generated providers and command handlers, and the
//! bar an attachment keeps, run in both packaging modes by `TestHost`.
//!
//! Status items and toasts are namespaced by the caller the host attributes
//! to each call (here the test host itself), the same bundled and as checked
//! frames from a dynamic library. Visibility commands belong to the attach
//! client's presentation, so the plugin refuses them. The plugin publishes
//! its retained snapshots on the activation's event bus in both modes.
//!
//! For the kept bar, `TestHost` stands in for the attachment: it declares the
//! attach presentation point and offers the bar's activation an attach
//! presentation port over presentation registries of its own, as an
//! attachment does. The bar follows the tab list published on the host's
//! bus, publishes its strip through the port, announces the input its own
//! registry takes, and takes the allocation, input and commands the host
//! forwards through the point.

use std::sync::{Arc, Mutex};

use bmux_attach_input_protocol::attach_input::InputResult;
use bmux_attach_input_protocol::extension_points::presentation_v1 as point;
use bmux_attach_view_protocol::AttachLocalPresentationSnapshot;
use bmux_plugin::attach_presentation_port::{
    AttachPresentationFacts, AttachPresentationHost, RegistryPresentationHost,
};
use bmux_plugin::surface::PluginSurface;
use bmux_plugin::{
    AttachInputEvent, AttachInputTarget, AttachPresentationResources, ExtensionRect,
    PresentationRoutes,
};
use bmux_plugin_sdk::author;
use bmux_plugin_test::{Mode, TEST_CALLER, TestHost, both_modes};
use bmux_tab_bar_plugin_api::status_items_list::{self, Severity};
use bmux_tab_bar_plugin_api::{
    notifications, presentation_actions, question_actions, questions, questions_list, status_items,
    status_items_state,
};
use switchy_uuid::Uuid;

async fn contract(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode)
        .load(bmux_tab_bar_plugin::plugin_crate())
        .await?;

    let items = host.remote::<status_items::v1::Client>();
    items
        .set_status_item("build".into(), "ok".into(), Severity::Success, 5, None)
        .await?
        .expect("the item is accepted");
    assert!(matches!(
        items
            .set_status_item(" ".into(), "x".into(), Severity::Normal, 0, None)
            .await?,
        Err(status_items::StatusItemError::InvalidArgument { .. })
    ));
    let listed = host
        .remote::<status_items_state::v1::Client>()
        .list_status_items(Some(TEST_CALLER.into()))
        .await?;
    assert_eq!(
        listed
            .iter()
            .map(|item| (item.owner.as_str(), item.id.as_str(), item.text.as_str()))
            .collect::<Vec<_>>(),
        [(TEST_CALLER, "build", "ok")],
        "{mode:?}: items belong to the caller the host attributed"
    );
    // The retained status item snapshot is published on the activation's
    // bus in both modes (over plug-rt as a dylib).
    let mut published = host.subscribe::<status_items_list::StatusItemSnapshot>()?;
    let snapshot = published
        .next()
        .await
        .expect("the retained snapshot replays")?;
    assert_eq!(
        snapshot
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["build"],
        "{mode:?}: the snapshot carries the caller's item"
    );
    assert!(items.clear_status_item("build".into()).await?);
    let cleared = published.next().await.expect("the clear is published")?;
    assert!(cleared.items.is_empty(), "{mode:?}: {cleared:?}");
    assert_eq!(items.clear_status_items().await?, 0);

    let toasts = host.remote::<notifications::v1::Client>();
    let id = toasts
        .notify("Deploy finished".into(), None, Severity::Info, Some(10_000))
        .await?
        .expect("the toast is accepted");
    assert!(!toasts.dismiss(Uuid::from_u128(1)).await?);
    assert!(toasts.dismiss(id).await?);

    // Nobody is attached who could be asked, and only who is asked answers.
    let questions = host.remote::<questions::v1::Client>();
    let choice = questions_list::Choice {
        id: "yes".into(),
        label: "Yes".into(),
    };
    let refused = questions
        .ask(
            Uuid::from_u128(1),
            "Sure?".into(),
            None,
            Severity::Info,
            vec![choice],
        )
        .await?;
    assert!(
        matches!(refused, Err(questions::QuestionError::Unreachable { .. })),
        "{mode:?}: {refused:?}"
    );
    assert!(!questions.withdraw(Uuid::from_u128(1)).await?);
    let answered = host
        .remote::<question_actions::v1::Client>()
        .answer(Uuid::from_u128(1), None)
        .await;
    assert!(!matches!(answered, Ok(true)), "{mode:?}: {answered:?}");

    // A group action validates its selection before any host call.
    let refused = host
        .remote::<presentation_actions::v2::Client>()
        .move_selection("left".into(), Vec::new(), Uuid::nil())
        .await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.message.contains("expected 1–4096 tabs")),
        "{mode:?}: {refused:?}"
    );

    for command in ["toggle", "show", "hide", "answer"] {
        let refused = host.command("bmux.tab_bar", command, &[]).await;
        assert!(
            refused.as_ref().is_err_and(|error| error
                .message
                .contains("only apply inside an attach client showing the tab bar")),
            "{mode:?} {command}: {refused:?}"
        );
    }
    host.shutdown().await
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn tab_bar_contract_in_both_modes() {
    both_modes(contract).await.unwrap();
}

const OWNER: &str = "bmux.tab_bar";
const TAB: Uuid = Uuid::from_u128(0x7AB);

fn failed(error: impl std::fmt::Display) -> author::Error {
    author::Error::failed(error.to_string())
}

/// The bar's surfaces the host holds now.
fn surfaces(resources: &AttachPresentationResources) -> Vec<PluginSurface> {
    resources
        .surfaces
        .owner_snapshot(OWNER)
        .map(|snapshot| snapshot.surfaces)
        .unwrap_or_default()
}

/// Wait until the host's registries satisfy `ready`.
async fn until(
    what: &str,
    resources: &AttachPresentationResources,
    ready: impl Fn(&AttachPresentationResources) -> bool,
) {
    bmux_test_support::wait::until_async(
        what,
        || ready(resources),
        || switchy_async::time::sleep(std::time::Duration::from_millis(5)),
    )
    .await;
}

fn shows_the_tab(resources: &AttachPresentationResources) -> Option<PluginSurface> {
    surfaces(resources).into_iter().find(|surface| {
        surface
            .interactive_regions
            .iter()
            .any(|region| region.local_id == format!("tab:{TAB}"))
    })
}

fn right_click(surface: &str, region: &str) -> AttachInputEvent {
    AttachInputEvent {
        event_kind: "pointer".into(),
        phase: "down".into(),
        button: Some("right".into()),
        hook_id: format!("{OWNER}:{surface}:{region}"),
        target: Some(AttachInputTarget {
            surface: surface.into(),
            region: region.into(),
            revision: 0,
            key: None,
        }),
        ..AttachInputEvent::default()
    }
}

/// The attachment's state before the bar is kept: one tab, an 80x24 view.
fn publish_attachment_state(bus: &bmux_plugin::EventBus) {
    bus.register_state_channel(
        bmux_tabs_plugin_api::tabs_list::STATE_KIND,
        bmux_tabs_plugin_api::tabs_list::TabListSnapshot {
            tabs: vec![bmux_tabs_plugin_api::tabs_list::TabListEntry {
                id: TAB,
                name: "kept-tab".into(),
                active: true,
                workspace: "default".into(),
                workspace_id: Uuid::nil(),
            }],
            revision: 1,
        },
    );
    bus.register_state_channel(
        bmux_plugin_sdk::PluginEventKind::from_static("bmux.attach/local-presentation"),
        AttachLocalPresentationSnapshot {
            viewport_cols: 80,
            viewport_rows: 24,
            ..AttachLocalPresentationSnapshot::initial()
        },
    );
}

async fn kept_bar(mode: Mode) -> author::Result<()> {
    let host = TestHost::new(mode).extension_point::<point::Point>()?;
    let bus = host.bus();
    publish_attachment_state(&bus);
    let resources = AttachPresentationResources {
        events: Arc::clone(&bus),
        ..AttachPresentationResources::isolated(64)
    };
    let facts = Arc::new(AttachPresentationFacts::new(Arc::clone(&bus)).map_err(failed)?);
    let routes = Arc::new(Mutex::new(PresentationRoutes::default()));
    let port = Arc::new(RegistryPresentationHost::new(
        OWNER,
        &resources,
        Arc::default(),
        facts,
        // The point carries allocations below; nothing to forward here.
        Arc::new(|_, _| {}),
        {
            let routes = Arc::clone(&routes);
            Arc::new(move |announced| {
                if let Ok(mut routes) = routes.lock() {
                    *routes = announced;
                }
            })
        },
    ));
    let offered = Arc::clone(&port);
    let host = host
        .host_port_for(
            OWNER,
            Arc::new(move |_scope, capabilities| {
                bmux_plugin::attach_presentation_port::offer(
                    capabilities,
                    Arc::clone(&offered) as Arc<dyn AttachPresentationHost>,
                )
                .map_err(|error| bmux_plugin_sdk::PluginError::ServiceProtocol {
                    details: error.message,
                })
            }),
        )
        .load(bmux_tab_bar_plugin::plugin_crate())
        .await?;

    // The kept activation asks for its row and shows the tab it follows.
    until("the bar's tab region", &resources, |resources| {
        !resources.layouts.requests().is_empty() && shows_the_tab(resources).is_some()
    })
    .await;
    let (endpoint, commands) = {
        let routes = routes.lock().map_err(failed)?;
        let endpoint = routes
            .endpoints
            .iter()
            .find(|routes| routes.input && routes.shortcut)
            .map(|routes| routes.endpoint.clone())
            .ok_or_else(|| failed("the bar announced no input endpoint"))?;
        (endpoint, routes.commands.clone())
    };
    assert!(
        commands.iter().any(|command| command == "hide"),
        "{mode:?}: the bar answers its visibility commands in the attachment: {commands:?}"
    );
    let bar = host
        .extensions::<point::Point>()?
        .snapshot()?
        .into_iter()
        .find(|extension| extension.plugin_id == OWNER)
        .ok_or_else(|| failed("the bar contributes no presentation"))?;

    // The host allocates the row the bar asked for; the bar hears of it
    // through the point.
    let layout = resources.layouts.requests()[0].id.clone();
    bar.call::<()>(&point::Request::Allocated {
        layout: layout.local_id,
        rect: ExtensionRect::new(0, 23, 80, 1).into(),
    })
    .await?;

    // A right click on the tab opens its menu, answered across the
    // packaging boundary with what the attachment should do.
    let surface = shows_the_tab(&resources).ok_or_else(|| failed("no tab surface"))?;
    let clicked = bar
        .call::<Option<InputResult>>(&point::Request::Input {
            endpoint: endpoint.into(),
            event: (&right_click(&surface.id.local_id, &format!("tab:{TAB}"))).into(),
        })
        .await?
        .ok_or_else(|| failed("the bar declined the click"))?;
    assert!(clicked.consumed, "{mode:?}: the bar takes the click");
    until("the tab's menu", &resources, |resources| {
        surfaces(resources)
            .iter()
            .any(|surface| surface.id.local_id == "menu")
    })
    .await;

    // A presentation command changes only what this attachment shows.
    let hidden = bar
        .call::<Option<InputResult>>(&point::Request::RunCommand {
            name: "hide".into(),
            arguments: Vec::new(),
        })
        .await?
        .ok_or_else(|| failed("the bar did not answer `hide`"))?;
    assert!(hidden.consumed, "{mode:?}: `hide` is the bar's");
    until("the hidden bar", &resources, |resources| {
        resources.layouts.requests().iter().all(|request| {
            matches!(
                request.operation,
                bmux_plugin::layout::LayoutOperation::Hidden
            )
        })
    })
    .await;

    host.shutdown().await?;
    port.withdraw();
    assert!(
        resources.surfaces.owner_snapshot(OWNER).is_none(),
        "{mode:?}: the bar's surfaces go with its attachment"
    );
    Ok(())
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attachment_keeps_the_bar_in_both_modes() {
    both_modes(kept_bar).await.unwrap();
}
