//! Generated command handler sets (`commands::<dyn Commands>()`): typed and
//! `cli-command`s, outcome metadata, and the callback entry their bodies
//! hold.
use super::{
    BoxFuture, Call, CommandArgParser, CommandArgs, CommandSet, Declarations, DeclaredInstance,
    HandlesCommands, Plugin, Result,
};
use crate::definition::{LoadedInstanceId, PluginCallContext, PluginInstance};
use crate::{
    NativeCommandContext, PluginBlockingCallback, PluginCallbackAuthority,
    PluginCallbackAuthoritySource, PluginCallbackContext, PluginCallbackEntryGuard,
    PluginCallbackExecution, PluginCallbackExecutor, PluginCallbackSettlement, PluginCommandError,
    PluginResult,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const MANIFEST: &str = r#"
id = "example.commands"
version = "1"
component_roles = ["backend"]

[[commands]]
name = "greet"

[[commands]]
name = "status"
"#;

/// Counts live author entries; refuses entry when `refuse`.
#[derive(Default)]
struct Authority {
    live: Arc<AtomicUsize>,
    refuse: bool,
}

std::thread_local! {
    /// Set on a thread while the entry's thread context is installed there.
    static IN_ENTRY_CONTEXT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Restores [`IN_ENTRY_CONTEXT`] when dropped.
struct EntryContext(bool);
impl Drop for EntryContext {
    fn drop(&mut self) {
        IN_ENTRY_CONTEXT.with(|slot| slot.set(self.0));
    }
}

struct Live(Arc<AtomicUsize>);
impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl PluginCallbackAuthoritySource for Authority {
    fn check_live(&self) -> PluginResult<()> {
        Ok(())
    }
    fn enter_adapter_entry(&self, _: LoadedInstanceId) -> PluginResult<PluginCallbackEntryGuard> {
        if self.refuse {
            return Err(PluginCommandError::unavailable(
                "recursive callback dependency rejected",
            ));
        }
        self.live.fetch_add(1, Ordering::SeqCst);
        Ok(
            PluginCallbackEntryGuard::from_host(Live(self.live.clone())).with_thread_context(
                Arc::new(|| {
                    Box::new(EntryContext(
                        IN_ENTRY_CONTEXT.with(|slot| slot.replace(true)),
                    ))
                }),
            ),
        )
    }
    fn cancelled(&self) -> PluginCallbackSettlement {
        Box::pin(std::future::pending())
    }
}

struct Executor;
impl PluginCallbackExecution for Executor {
    fn execute(
        &self,
        _: PluginCallbackAuthority,
        _: LoadedInstanceId,
        _: PluginBlockingCallback,
    ) -> PluginCallbackSettlement {
        Box::pin(async { Err(PluginCommandError::unavailable("unused")) })
    }
    fn execute_entered(
        &self,
        _: PluginCallbackAuthority,
        _: LoadedInstanceId,
        _: PluginCallbackEntryGuard,
        _: PluginBlockingCallback,
    ) -> PluginCallbackSettlement {
        Box::pin(async { Err(PluginCommandError::unavailable("unused")) })
    }
}

fn execution(authority: Authority) -> PluginCallbackContext {
    PluginCallbackContext::from_host(
        PluginCallbackAuthority::from_host(Arc::new(authority)),
        PluginCallbackExecutor::from_host(Arc::new(Executor)),
    )
}

/// What `codegen_author::command_handlers` generates, written out by hand.
#[derive(Debug, PartialEq, Eq)]
struct GreetArgs {
    name: String,
}

impl CommandArgs for GreetArgs {
    fn parse(arguments: &[String]) -> Result<Self> {
        let parser = CommandArgParser::new(arguments, &[])?;
        parser.deny_unknown(&["name"])?;
        Ok(Self {
            name: parser.required("name")?,
        })
    }
}

trait Commands: Send + Sync + 'static {
    fn greet(
        &self,
        cx: &Call,
        args: GreetArgs,
    ) -> impl std::future::Future<Output = Result<()>> + Send
    where
        Self: Sized;
    fn status(
        &self,
        cx: &Call,
        context: NativeCommandContext,
    ) -> impl std::future::Future<Output = Result<i32>> + Send
    where
        Self: Sized;
}

impl CommandSet for dyn Commands {
    const NAMES: &'static [&'static str] = &["greet", "status"];
}

impl<P: Commands> HandlesCommands<P> for dyn Commands {
    fn dispatch<'a>(
        plugin: &'a P,
        call: &'a Call,
        name: &str,
        context: NativeCommandContext,
    ) -> Option<BoxFuture<'a, Result<i32>>> {
        match name {
            "greet" => Some(Box::pin(async move {
                let args = <GreetArgs as CommandArgs>::parse(&context.arguments)?;
                plugin.greet(call, args).await?;
                Ok(crate::EXIT_OK)
            })),
            "status" => Some(Box::pin(plugin.status(call, context))),
            _ => None,
        }
    }
}

#[derive(Default)]
struct Handlers {
    /// Live entries seen by the last handler body.
    seen: AtomicUsize,
    live: Arc<AtomicUsize>,
}

impl Commands for Handlers {
    async fn greet(&self, cx: &Call, args: GreetArgs) -> Result<()> {
        switchy_async::task::yield_now().await;
        self.seen
            .store(self.live.load(Ordering::SeqCst), Ordering::SeqCst);
        cx.set_status_message(format!("hello {}", args.name));
        Ok(())
    }

    async fn status(&self, cx: &Call, context: NativeCommandContext) -> Result<i32> {
        switchy_async::task::yield_now().await;
        cx.capture_outcome(|| {
            crate::record_command_outcome_metadata("legacy", serde_json::json!(context.command));
        });
        // Synchronous work runs inside the held entry's thread context.
        let entered = cx
            .blocking_entered("probe", || IN_ENTRY_CONTEXT.with(std::cell::Cell::get))
            .await?;
        cx.record_outcome("entered", serde_json::json!(entered));
        Ok(3)
    }
}

impl Plugin for Handlers {
    fn declare(d: &mut Declarations<Self>) {
        d.commands::<dyn Commands>();
    }
}

fn instance(live: Arc<AtomicUsize>) -> DeclaredInstance<Handlers> {
    let plugin = Handlers {
        seen: AtomicUsize::new(usize::MAX),
        live,
    };
    DeclaredInstance::new(plugin, MANIFEST, &[])
        .unwrap()
        .for_instance(LoadedInstanceId::from_uuid(switchy_uuid::Uuid::from_u128(
            9,
        )))
}

fn command(name: &str, arguments: &[&str]) -> NativeCommandContext {
    serde_json::from_value(serde_json::json!({
        "plugin_id": "example.commands",
        "command": name,
        "arguments": arguments,
        "required_capabilities": [],
        "provided_capabilities": [],
        "services": [],
        "available_capabilities": [],
        "enabled_plugins": [],
        "plugin_search_roots": [],
        "host": {"product_name": "test", "product_version": "1",
            "plugin_api_version": {"major": 1, "minor": 0},
            "plugin_abi_version": {"major": 2, "minor": 0}},
        "connection": {"config_dir": "", "runtime_dir": "", "data_dir": "", "state_dir": ""}
    }))
    .unwrap()
}

fn call(execution: Option<PluginCallbackContext>) -> PluginCallContext {
    PluginCallContext {
        callback_execution: execution,
        invocation_id: crate::PluginInvocationId::new(),
        cancellation: crate::ServiceCancellation::new(),
        host_services: None,
    }
}

#[test]
fn a_handler_set_declares_every_manifest_command() {
    let mut declarations = Declarations::<Handlers>::default();
    Handlers::declare(&mut declarations);
    declarations.validate(MANIFEST, &[]).unwrap();
    let missing = MANIFEST.replace("name = \"status\"", "name = \"other\"");
    assert!(declarations.validate(&missing, &[]).is_err());
}

#[switchy_async::test]
async fn typed_handler_parses_arguments_and_records_outcome_metadata_inside_its_entry() {
    let live = Arc::new(AtomicUsize::new(0));
    let instance = instance(live.clone());
    let authority = Authority {
        live: live.clone(),
        refuse: false,
    };
    let outcome = instance
        .command(
            call(Some(execution(authority))),
            command("greet", &["--name", "ada"]),
        )
        .await;
    assert_eq!(outcome.exit_code, 0, "{outcome:?}");
    assert_eq!(
        outcome
            .metadata
            .get(crate::COMMAND_OUTCOME_STATUS_MESSAGE_KEY),
        Some(&serde_json::json!("hello ada"))
    );
    // The body held its entry across its await, and released it after.
    assert_eq!(instance.plugin().seen.load(Ordering::SeqCst), 1);
    assert_eq!(live.load(Ordering::SeqCst), 0);

    let invalid = instance
        .command(call(None), command("greet", &["--nope", "x"]))
        .await;
    assert_ne!(invalid.exit_code, 0);
}

#[switchy_async::test]
async fn hand_declared_handler_returns_its_exit_code_and_captured_metadata() {
    let outcome = instance(Arc::default())
        .command(call(None), command("status", &[]))
        .await;
    assert_eq!(outcome.exit_code, 3);
    assert_eq!(outcome.error, None);
    assert_eq!(
        outcome.metadata.get("legacy"),
        Some(&serde_json::json!("status"))
    );
    // No host execution authority: the work runs without an entry.
    assert_eq!(
        outcome.metadata.get("entered"),
        Some(&serde_json::json!(false))
    );
}

#[switchy_async::test(flavor = "multi_thread")]
async fn blocking_work_runs_in_the_held_entrys_thread_context() {
    let live = Arc::new(AtomicUsize::new(0));
    let outcome = instance(live.clone())
        .command(
            call(Some(execution(Authority {
                live: live.clone(),
                refuse: false,
            }))),
            command("status", &[]),
        )
        .await;
    assert_eq!(outcome.exit_code, 3, "{outcome:?}");
    assert_eq!(
        outcome.metadata.get("entered"),
        Some(&serde_json::json!(true))
    );
    assert_eq!(live.load(Ordering::SeqCst), 0);
}

#[switchy_async::test]
async fn a_refused_entry_fails_the_command_without_running_it() {
    let live = Arc::new(AtomicUsize::new(0));
    let instance = instance(live.clone());
    let outcome = instance
        .command(
            call(Some(execution(Authority { live, refuse: true }))),
            command("greet", &["--name", "ada"]),
        )
        .await;
    assert_ne!(outcome.exit_code, 0);
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains("recursive callback dependency rejected"))
    );
    assert_eq!(instance.plugin().seen.load(Ordering::SeqCst), usize::MAX);
}
