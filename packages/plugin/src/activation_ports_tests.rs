use super::*;
use crate::action_dispatch::ActionDispatchError;
use crate::prompt::{PromptEvent, PromptRequest, PromptResponse, PromptSubmitError, PromptValue};
use bmux_plugin_runtime::background::BackgroundTasks;
use bmux_plugin_runtime::rt::guest::Client;
use bmux_plugin_runtime::rt::host::PlugRtHost;
use bmux_plugin_runtime::rt::services::StreamItem;
use bmux_plugin_runtime::{
    ActivationScope, InstanceScope, PluginConcurrencyConfig, PluginRuntimeScopeId,
};
use bmux_plugin_sdk::definition::ComponentRole;
use std::sync::atomic::{AtomicUsize, Ordering};

fn frontend() -> (ActivationScope, PluginCreateContext) {
    let instance = InstanceScope::new(PluginRuntimeScopeId::default());
    let owner = instance
        .begin_activation(PluginConcurrencyConfig::Concurrent)
        .unwrap();
    owner.mark_active().unwrap();
    let scope = PluginCreateContext {
        cli_command: None,
        runtime_scope: owner.runtime_id(),
        instance: owner.instance_id(),
        role: ComponentRole::Frontend,
    };
    (owner, scope)
}

#[switchy_async::test]
async fn binding_is_deferred_idempotent_owner_checked_and_revoked() {
    let (owner, scope) = frontend();
    let context = lifecycle_context(scope.clone(), owner.id());
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let inboxes = Arc::new(Mutex::new(None));
    let retained = inboxes.clone();
    let binding = ActivationPorts::deferred(
        scope,
        Arc::new(move |context| {
            assert_eq!(context.activation, owner.id());
            assert_eq!(context.scope.instance, owner.instance_id());
            observed.fetch_add(1, Ordering::SeqCst);
            let (prompt, prompts) = PromptPort::channel(owner.clone(), 2)
                .map_err(|error| unavailable(&error.to_string()))?;
            let (actions, action_inbox) = ActionDispatchPort::channel(owner.clone(), 2)
                .map_err(|error| unavailable(&error.to_string()))?;
            *retained.lock().unwrap() = Some((prompts, action_inbox));
            Ok((prompt, actions))
        }),
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(binding.ports().is_err());
    binding.activate(&context).unwrap();
    binding.activate(&context).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let (prompt, actions) = binding.ports().unwrap();
    let response = prompt.submit(PromptRequest::confirm("owned")).unwrap();
    let (mut prompts, mut action_inbox) = inboxes.lock().unwrap().take().unwrap();
    prompts
        .recv()
        .await
        .unwrap()
        .respond(PromptResponse::Cancelled)
        .unwrap();
    assert_eq!(response.await.unwrap(), PromptResponse::Cancelled);
    actions.dispatch("focus_next_pane").unwrap();
    assert_eq!(action_inbox.recv().await.unwrap().action, "focus_next_pane");
    let mut foreign = context.clone();
    foreign.scope.role = ComponentRole::Backend;
    assert!(binding.close(&foreign).is_err());
    assert!(binding.ports().is_ok());
    binding.close(&context).unwrap();
    assert!(binding.ports().is_err());
    assert!(binding.activate(&context).is_err());
    binding.drained(&context).unwrap();
    assert!(binding.activate(&context).is_err());
}

#[switchy_async::test]
async fn default_binding_takes_host_supplied_activation_capabilities() {
    let (owner, scope) = frontend();
    let binding = ActivationPorts::from_activation(scope.clone());
    // No host binder: activation fails explicitly, never a global channel.
    let context = lifecycle_context(scope.clone(), owner.id());
    let error = binding.activate(&context).err().unwrap();
    assert!(error.message.contains("not supplied"), "{}", error.message);
    assert!(binding.ports().is_err());

    let binding = ActivationPorts::from_activation(scope.clone());
    let context = lifecycle_context(scope, owner.id());
    let (prompt, mut prompts) = PromptPort::channel(owner.clone(), 1).unwrap();
    let (actions, mut action_inbox) = ActionDispatchPort::channel(owner.clone(), 1).unwrap();
    context.capabilities.insert(prompt).unwrap();
    context.capabilities.insert(actions).unwrap();
    binding.activate(&context).unwrap();
    assert!(context.capabilities.is_empty());
    let (prompt, actions) = binding.ports().unwrap();
    let _response = prompt.submit(PromptRequest::confirm("host")).unwrap();
    assert!(prompts.recv().await.is_ok());
    actions.dispatch("focus_next_pane").unwrap();
    assert_eq!(action_inbox.recv().await.unwrap().action, "focus_next_pane");
    drop((prompt, actions));
    // Deactivation releases the activation's ports.
    binding.close(&context).unwrap();
    assert!(binding.ports().is_err());
    binding.drained(&context).unwrap();
    assert!(prompts.recv().await.is_err());
    assert!(action_inbox.recv().await.is_err());
}

#[test]
fn missing_activation_port_is_an_error_not_a_global_fallback() {
    assert!(ActivationPorts::default().ports().is_err());
}

/// The exact plug-rt boundary in-process: the host serves one activation's
/// ports to that activation's scope only, and a dynamic plugin's prompt and
/// dispatch reach the activation's real inboxes.
#[switchy_async::test]
async fn dynamic_activations_reach_their_own_ports_over_plug_rt() {
    let (owner, _) = frontend();
    let host = PlugRtHost::new(switchy_async::runtime::Handle::current(), "test.frontend");
    let client: &'static Client =
        Box::leak(Box::new(unsafe { Client::adopt(host.table()) }.unwrap()));
    let tasks = BackgroundTasks::new();
    host.bind_scope(7, tasks.clone());
    host.bind_scope(8, BackgroundTasks::new());

    let (prompt, mut prompts) = PromptPort::channel(owner.clone(), 2).unwrap();
    let (actions, mut action_inbox) = ActionDispatchPort::channel(owner.clone(), 2).unwrap();
    let capabilities = ActivationCapabilities::default();
    capabilities.insert(prompt).unwrap();
    capabilities.insert(actions).unwrap();
    serve_dynamic(host, 7, &capabilities);
    assert!(capabilities.is_empty());
    assert!(client.scope_service_provided(7, crate::prompt::PROMPT_SERVICE));
    assert!(client.scope_service_provided(7, crate::action_dispatch::ACTION_DISPATCH_SERVICE));
    // Another activation's scope was bound nothing.
    assert!(!client.scope_service_provided(8, crate::prompt::PROMPT_SERVICE));

    // A dispatch lands in the activation's inbox before the call returns.
    let mut dispatched = client.scope_service_open(
        7,
        crate::action_dispatch::ACTION_DISPATCH_SERVICE,
        b"plugin:test:act --x 1",
        1,
    );
    assert_eq!(
        action_inbox.try_recv().unwrap().unwrap().action,
        "plugin:test:act --x 1"
    );
    let StreamItem::Terminal(outcome) = dispatched.next().await.unwrap() else {
        panic!("dispatch has no events");
    };
    assert_eq!(
        serde_json::from_slice::<Result<(), ActionDispatchError>>(&outcome).unwrap(),
        Ok(())
    );

    // A prompt is displayed by the activation's prompt host; its events
    // precede its answer.
    let request = serde_json::to_vec(&PromptRequest::text_input("Rename tab")).unwrap();
    let mut call = client.scope_service_open(7, crate::prompt::PROMPT_SERVICE, &request, 8);
    let shown = prompts.recv().await.unwrap();
    assert_eq!(shown.request().title, "Rename tab");
    let event = PromptEvent::SelectionChanged {
        index: 1,
        value: "n".to_string(),
    };
    shown.emit(event.clone()).unwrap();
    shown
        .respond(PromptResponse::Submitted(PromptValue::Text("new".into())))
        .unwrap();
    let StreamItem::Event(frame) = call.next().await.unwrap() else {
        panic!("expected the prompt event first");
    };
    assert_eq!(
        serde_json::from_slice::<PromptEvent>(&frame).unwrap(),
        event
    );
    let StreamItem::Terminal(outcome) = call.next().await.unwrap() else {
        panic!("expected the answer");
    };
    assert_eq!(
        serde_json::from_slice::<Result<PromptResponse, PromptSubmitError>>(&outcome).unwrap(),
        Ok(PromptResponse::Submitted(PromptValue::Text("new".into())))
    );

    // Dropping the plugin side cancels the displayed prompt.
    let mut call = client.scope_service_open(7, crate::prompt::PROMPT_SERVICE, &request, 8);
    let shown = prompts.recv().await.unwrap();
    assert!(!shown.is_cancelled());
    let pending = switchy_async::time::timeout(std::time::Duration::from_millis(20), call.next());
    assert!(pending.await.is_err(), "still waiting for the answer");
    drop(call);
    for _ in 0..100 {
        if shown.is_cancelled() {
            break;
        }
        switchy_async::task::yield_now().await;
    }
    assert!(shown.is_cancelled());

    // Releasing the scope releases its ports.
    host.unbind_scope(7);
    assert!(!client.scope_service_provided(7, crate::prompt::PROMPT_SERVICE));
    tasks
        .shutdown(bmux_test_support::wait::HANG_GUARD)
        .await
        .unwrap();
}
