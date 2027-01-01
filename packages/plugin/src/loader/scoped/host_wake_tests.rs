//! Operations are driven by real wakers: static futures and native guests that
//! negotiated `CAP_HOST_WAKE_V1` complete from their own wake, with no
//! observer polling interval and no observer deadline. Legacy native guests
//! keep their ABI-mandated periodic repoll; unknown bits stay rejected.
use super::activation_parity_tests::{Recorder, lifecycle_context, metadata, selected_execution};
use super::*;
use bmux_plugin_runtime::PluginInstanceId;
use bmux_plugin_sdk::definition::{
    PluginCreateContext, PluginDefinition, PluginFuture, PluginInstance, PluginLifecycleContext,
    PluginResult,
};
use std::time::{Duration, Instant};

/// Completes after `delay` on a foreign thread, waking only the registered waker.
async fn completed_elsewhere(delay: Duration) {
    let state = Arc::new(Mutex::new((false, None::<Waker>)));
    let worker = Arc::clone(&state);
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        let waker = {
            let mut state = worker.lock().unwrap();
            state.0 = true;
            state.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    });
    std::future::poll_fn(|cx| {
        let mut state = state.lock().unwrap();
        if state.0 {
            Poll::Ready(())
        } else {
            state.1 = Some(cx.waker().clone());
            Poll::Pending
        }
    })
    .await;
}

const DELAY: Duration = Duration::from_millis(60);

/// A gate an operation waits on until the test releases it.
type Gate = Mutex<(bool, Option<Waker>)>;

/// What the `held` operation waits for.
static HELD: Gate = Mutex::new((false, None));
/// What the `depended` operation waits for.
static DEPENDED: Gate = Mutex::new((false, None));

fn release(gate: &'static Gate) {
    let waker = {
        let mut held = gate.lock().unwrap();
        held.0 = true;
        held.1.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

async fn held_until_released(gate: &'static Gate) {
    std::future::poll_fn(|cx| {
        let mut held = gate.lock().unwrap();
        if held.0 {
            Poll::Ready(())
        } else {
            held.1 = Some(cx.waker().clone());
            Poll::Pending
        }
    })
    .await;
}

/// Hold this call's callback entry across `body`, as generated async
/// provider bodies do.
async fn within_entry(call: &PluginCallContext, instance: PluginInstanceId, body: impl Future) {
    let execution = call
        .callback_execution
        .as_ref()
        .expect("native operation projects its callback authority");
    let entry = execution
        .enter_adapter_entry(instance)
        .expect("callback entry");
    body.await;
    drop(entry);
}

struct Delayed {
    instance: PluginInstanceId,
}
impl PluginInstance for Delayed {
    fn activate(&self, _: PluginLifecycleContext) -> PluginFuture<'_, PluginResult<()>> {
        Box::pin(async {
            completed_elsewhere(DELAY).await;
            Ok(())
        })
    }
    fn extension(
        &self,
        call: PluginCallContext,
        contract: String,
        _: Vec<u8>,
    ) -> PluginFuture<'_, PluginResult<Vec<u8>>> {
        Box::pin(async move {
            match contract.as_str() {
                // Paused-clock long operation: far beyond any former cap.
                "long" => switchy_async::time::sleep(Duration::from_secs(45)).await,
                // Cooperative cancellation that registers no waker of its own.
                "cooperative" => {
                    std::future::poll_fn(|_| {
                        if call.cancellation.is_cancelled() {
                            Poll::Ready(())
                        } else {
                            Poll::Pending
                        }
                    })
                    .await;
                }
                // Suspends while holding its callback entry.
                "entered" => within_entry(&call, self.instance, completed_elsewhere(DELAY)).await,
                // Holds its callback entry until the test releases it.
                "held" => within_entry(&call, self.instance, held_until_released(&HELD)).await,
                "depended" => {
                    within_entry(&call, self.instance, held_until_released(&DEPENDED)).await;
                }
                _ => completed_elsewhere(DELAY).await,
            }
            Ok(contract.into_bytes())
        })
    }
}

fn definition() -> PluginDefinition {
    PluginDefinition::new(metadata(), |context: PluginCreateContext| {
        Ok(Arc::new(Delayed {
            instance: context.instance,
        }) as Arc<dyn PluginInstance>)
    })
}

mod native {
    use super::abi;
    use std::sync::OnceLock;

    fn adapter() -> &'static abi::NativeAdapter {
        static ADAPTER: OnceLock<abi::NativeAdapter> = OnceLock::new();
        ADAPTER.get_or_init(|| abi::NativeAdapter::new(super::definition()))
    }
    unsafe extern "C" fn declarations(out: *mut u8, cap: usize, len: *mut usize) -> i32 {
        abi::ffi_guard(|| unsafe { adapter().declarations(out, cap, len) })
    }
    unsafe extern "C" fn metadata(out: *mut u8, cap: usize, len: *mut usize) -> i32 {
        abi::ffi_guard(|| unsafe { adapter().metadata(out, cap, len) })
    }
    unsafe extern "C" fn create(input: *const u8, len: usize, out: *mut u64) -> i32 {
        abi::ffi_guard(|| unsafe { adapter().create(input, len, out) })
    }
    unsafe extern "C" fn destroy(id: u64) -> i32 {
        abi::ffi_guard(|| adapter().destroy(id))
    }
    unsafe extern "C" fn start(id: u64, op: u64, input: *const u8, len: usize) -> i32 {
        abi::ffi_guard(|| unsafe { adapter().start(id, op, input, len) })
    }
    type BeforeStart = Box<dyn FnOnce() -> Option<i32>>;
    thread_local! {
        /// What happens on this thread just before its next start reaches the
        /// guest; the start fails with the status it returns, if any.
        pub(super) static BEFORE_START: std::cell::Cell<Option<BeforeStart>> =
            const { std::cell::Cell::new(None) };
    }
    unsafe extern "C" fn start_scoped(
        id: u64,
        op: u64,
        input: *const u8,
        len: usize,
        ports: *const abi::NativeInvocationPorts,
    ) -> i32 {
        if let Some(status) = BEFORE_START.take().and_then(|before| before()) {
            return status;
        }
        abi::ffi_guard(|| unsafe { adapter().start_scoped(id, op, input, len, ports) })
    }
    unsafe extern "C" fn read(id: u64, op: u64, out: *mut u8, cap: usize, len: *mut usize) -> i32 {
        abi::ffi_guard(|| unsafe { adapter().read(id, op, out, cap, len) })
    }
    unsafe extern "C" fn read_wake(
        id: u64,
        op: u64,
        out: *mut u8,
        cap: usize,
        len: *mut usize,
        waker: *const abi::NativeHostWakerV1,
    ) -> i32 {
        abi::ffi_guard(|| unsafe { adapter().read_wake(id, op, out, cap, len, waker) })
    }
    unsafe extern "C" fn cancel(id: u64, op: u64) -> i32 {
        abi::ffi_guard(|| adapter().cancel(id, op))
    }
    unsafe extern "C" fn ack(id: u64, op: u64) -> i32 {
        abi::ffi_guard(|| adapter().ack(id, op))
    }
    const fn descriptor(size: u32, capabilities: u64) -> abi::NativePluginDescriptorV3HostWakeV1 {
        abi::NativePluginDescriptorV3HostWakeV1 {
            base: abi::NativePluginDescriptorV3 {
                base: abi::NativePluginDescriptor {
                    size,
                    version: abi::ABI_VERSION,
                    capabilities,
                    start_scoped,
                    metadata,
                    create,
                    destroy,
                    start,
                    read,
                    cancel,
                    ack,
                },
                declarations,
            },
            read_wake,
        }
    }
    pub(super) static WAKE: abi::NativePluginDescriptorV3HostWakeV1 = descriptor(
        abi::NATIVE_DESCRIPTOR_SIZE_HOST_WAKE_V1,
        abi::DESCRIPTOR_CAPABILITIES,
    );
    /// Legacy guest: same code, no wake bit, frozen v3 size.
    pub(super) static LEGACY: abi::NativePluginDescriptorV3HostWakeV1 =
        descriptor(abi::NATIVE_DESCRIPTOR_SIZE, abi::SCOPED_CAPABILITIES);
    /// Advertises the wake bit without the tail it requires.
    pub(super) static WAKE_WITHOUT_TAIL: abi::NativePluginDescriptorV3HostWakeV1 =
        descriptor(abi::NATIVE_DESCRIPTOR_SIZE, abi::DESCRIPTOR_CAPABILITIES);
    /// A waking guest that predates consumer-refusal statuses.
    pub(super) static WITHOUT_STREAM_REFUSAL: abi::NativePluginDescriptorV3HostWakeV1 = descriptor(
        abi::NATIVE_DESCRIPTOR_SIZE_HOST_WAKE_V1,
        abi::DESCRIPTOR_CAPABILITIES & !abi::CAP_STREAM_REFUSAL_V1,
    );
    /// Advertises a bit beyond every guest contract this host understands.
    pub(super) static UNKNOWN: abi::NativePluginDescriptorV3HostWakeV1 = descriptor(
        abi::NATIVE_DESCRIPTOR_SIZE_HOST_WAKE_V1,
        abi::DESCRIPTOR_CAPABILITIES | (abi::CAP_STREAM_CREDIT_V1 << 1),
    );
}

/// Observe one operation through its waker only, counting polls.
async fn observe(execution: &LoadedExecution, id: u64) -> (NativeOutcome, usize) {
    let signal = OperationSignal::new();
    let waker = signal.waker();
    let mut polls = 0;
    loop {
        polls += 1;
        if let Poll::Ready(outcome) = execution
            .poll(id, &mut Context::from_waker(&waker))
            .unwrap()
        {
            return (outcome, polls);
        }
        signal.wait().await.unwrap();
    }
}

async fn activate(execution: &Arc<LoadedExecution>) -> usize {
    let started = Instant::now();
    let activation = execution
        .begin_activation(lifecycle_context(), PluginConcurrencyConfig::Concurrent)
        .unwrap();
    // Test guard only: a lost wake fails the test instead of hanging it.
    let (outcome, polls) = switchy_async::time::timeout(
        bmux_test_support::wait::HANG_GUARD,
        observe(execution, activation),
    )
    .await
    .expect("activation is woken");
    assert!(matches!(outcome, NativeOutcome::Unit));
    assert!(started.elapsed() >= DELAY);
    execution.acknowledge(activation).await.unwrap();
    polls
}

async fn retire(execution: Arc<LoadedExecution>) {
    let deactivation = execution
        .begin_deactivation(lifecycle_context())
        .await
        .unwrap();
    let (outcome, _) = switchy_async::time::timeout(
        bmux_test_support::wait::HANG_GUARD,
        observe(&execution, deactivation),
    )
    .await
    .expect("deactivation is woken");
    assert!(matches!(outcome, NativeOutcome::Unit));
    execution.acknowledge(deactivation).await.unwrap();
    execution.destroy().await.unwrap();
}

fn load(
    descriptor: &'static abi::NativePluginDescriptorV3HostWakeV1,
) -> Result<DefinitionArtifact> {
    // SAFETY: the descriptor is this test binary's own in-process adapter,
    // owned by the process handle for the artifact's whole lifetime.
    unsafe { DefinitionArtifact::from_process_descriptor(&raw const descriptor.base.base) }
}

#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn negotiated_guest_completes_from_its_own_wake_without_repolling() {
    let artifact = load(&native::WAKE).unwrap();
    let execution = selected_execution(&artifact, &Arc::new(Recorder::default()));
    let polls = activate(&execution).await;
    // A 2ms repoll would need ~30 polls over the 60ms delay. Waker-driven
    // observation polls once before the guest wake and a bounded few after
    // (settlement and terminal drain), independent of elapsed time.
    assert!(polls <= 6, "observed {polls} polls");
    retire(execution).await;
}

#[test]
fn legacy_guest_without_wake_bit_is_rejected_at_load() {
    // Such a guest polls with a no-op waker and would need host repolling,
    // which no longer exists: every operation is driven by real wakers.
    let error = load(&native::LEGACY)
        .err()
        .expect("legacy repolled guests are refused")
        .to_string();
    assert!(error.contains("CAP_HOST_WAKE_V1"), "{error}");
}

#[test]
fn guest_without_stream_refusal_contract_is_rejected_at_load() {
    // Such a guest would read a consumer's refused frame as a dead port and
    // retire its instance.
    let error = load(&native::WITHOUT_STREAM_REFUSAL)
        .err()
        .expect("guests without the refusal contract are refused")
        .to_string();
    assert!(error.contains("CAP_STREAM_REFUSAL_V1"), "{error}");
}

#[test]
fn wake_bit_without_tail_and_unknown_bits_are_rejected_at_load() {
    for descriptor in [&native::WAKE_WITHOUT_TAIL, &native::UNKNOWN] {
        let error = load(descriptor)
            .err()
            .expect("malformed wake negotiation is rejected")
            .to_string();
        assert!(error.contains("unsupported native descriptor"), "{error}");
    }
}

fn static_execution() -> Arc<LoadedExecution> {
    let execution = DefinitionArtifact::from_definition(definition())
        .create(PluginRuntimeScopeId::new(), ComponentRole::Backend, &[])
        .unwrap();
    let activation = execution
        .scope
        .begin_activation(PluginConcurrencyConfig::Concurrent)
        .unwrap();
    activation.mark_active().unwrap();
    execution.state.lock().unwrap().activation = Some(activation);
    execution
}

fn extension(execution: &LoadedExecution, contract: &str) -> u64 {
    execution
        .begin(NativeOperation::Extension {
            invocation_id: PluginInvocationId::new(),
            contract: contract.into(),
            payload: vec![],
        })
        .unwrap()
}

async fn retire_static(execution: Arc<LoadedExecution>) {
    let activation = execution.state.lock().unwrap().activation.take().unwrap();
    activation.close().unwrap();
    activation.drain().await.unwrap();
    activation.finish().unwrap();
    execution.destroy().await.unwrap();
}

#[switchy_async::test]
async fn static_operation_completes_from_its_own_wake_without_repolling() {
    let execution = static_execution();
    let id = extension(&execution, "delayed");
    let started = Instant::now();
    let (outcome, polls) =
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, observe(&execution, id))
            .await
            .expect("operation is woken");
    assert!(started.elapsed() >= DELAY);
    assert!(matches!(outcome, NativeOutcome::Bytes(bytes) if bytes == b"delayed"));
    // Pending, woken once by the author future, then settlement: no interval.
    assert!(polls <= 4, "observed {polls} polls");
    execution.acknowledge(id).await.unwrap();
    retire_static(execution).await;
}

#[switchy_async::test(start_paused = true)]
async fn static_operation_far_beyond_former_cap_completes() {
    let execution = static_execution();
    let id = extension(&execution, "long");
    let started = switchy_async::time::Instant::now();
    // No timeout wrapper: the paused clock auto-advances only while every task
    // waits, so this completes exactly when the author's 45s timer fires.
    let (outcome, polls) = observe(&execution, id).await;
    assert!(started.elapsed() >= Duration::from_secs(45));
    assert!(matches!(outcome, NativeOutcome::Bytes(bytes) if bytes == b"long"));
    assert!(polls <= 4, "observed {polls} polls");
    execution.acknowledge(id).await.unwrap();
    retire_static(execution).await;
}

#[switchy_async::test]
async fn cancellation_wakes_observer_of_cooperative_operation() {
    let execution = static_execution();
    let id = extension(&execution, "cooperative");
    let observer = {
        let execution = Arc::clone(&execution);
        switchy_async::task::spawn(async move { observe(&execution, id).await })
    };
    // Let the observer reach its waker-driven wait before cancelling.
    while execution
        .call(id)
        .unwrap()
        .observer
        .lock()
        .unwrap()
        .is_none()
    {
        switchy_async::task::yield_now().await;
    }
    execution.cancel(id).unwrap();
    let (outcome, _) = switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, observer)
        .await
        .expect("cancellation wakes the observer")
        .unwrap();
    assert!(matches!(outcome, NativeOutcome::Bytes(bytes) if bytes == b"cooperative"));
    execution.acknowledge(id).await.unwrap();
    retire_static(execution).await;
}

#[switchy_async::test]
async fn observer_racing_a_poll_is_woken_when_the_slot_is_released() {
    let execution = static_execution();
    let id = extension(&execution, "delayed");
    let call = execution.call(id).unwrap();
    let held = std::mem::replace(&mut *call.state.lock().unwrap(), CallState::Polling);
    let signal = OperationSignal::new();
    let waker = signal.waker();
    assert!(
        execution
            .poll(id, &mut Context::from_waker(&waker))
            .unwrap()
            .is_pending()
    );
    // The racing poller restores the slot, then releases contenders.
    *call.state.lock().unwrap() = held;
    drop(ReleaseContended(&call));
    switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, signal.wait())
        .await
        .expect("contended observer is woken")
        .unwrap();
    let (outcome, _) = observe(&execution, id).await;
    assert!(matches!(outcome, NativeOutcome::Bytes(_)));
    execution.acknowledge(id).await.unwrap();
    retire_static(execution).await;
}

/// A call that was admitted just before its plugin began to stop, and reaches
/// the guest just after, came too late: nothing of it is left behind that
/// deactivation would wait for.
///
/// Before, it stayed as a failed operation that nobody could acknowledge:
/// deactivation waited its whole limit for it, then failed.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_overtaken_by_the_stop_does_not_hold_it_back() {
    let artifact = load(&native::WAKE).unwrap();
    let execution = selected_execution(&artifact, &Arc::new(Recorder::default()));
    activate(&execution).await;
    let stopping = Arc::clone(&execution);
    native::BEFORE_START.set(Some(Box::new(move || {
        stopping.cancel_background_tasks().unwrap();
        None
    })));
    let refused = start_extension(&execution, "delayed")
        .1
        .expect_err("the call came too late");
    assert!(refused.to_string().contains("scope is closed"), "{refused}");
    let started = Instant::now();
    execution.drain_background_tasks().await.unwrap();
    retire(execution).await;
    assert!(
        started.elapsed() < bmux_plugin_runtime::teardown_timeout() / 2,
        "the stop took {:?}",
        started.elapsed()
    );
}

/// An operation the guest failed to start stays as evidence, which nobody can
/// acknowledge: deactivation says so, and what was called, without waiting.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_nobody_can_collect_is_named_at_once() {
    let artifact = load(&native::WAKE).unwrap();
    let execution = selected_execution(&artifact, &Arc::new(Recorder::default()));
    activate(&execution).await;
    native::BEFORE_START.set(Some(Box::new(|| Some(abi::FAILED))));
    start_extension(&execution, "refused").1.unwrap_err();
    let started = Instant::now();
    let error = execution
        .begin_deactivation(lifecycle_context())
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("extension 'refused'"), "{error}");
    assert!(
        started.elapsed() < bmux_plugin_runtime::teardown_timeout() / 2,
        "deactivation took {:?}",
        started.elapsed()
    );
}

/// Start `contract` on a native execution under a root callback binding, so
/// the guest projects the operation's callback authority.
fn entered_extension(execution: &Arc<LoadedExecution>, contract: &str) -> u64 {
    entered_extension_with_binding(execution, contract).0
}

/// [`entered_extension`], also returning the operation's callback binding.
fn entered_extension_with_binding(
    execution: &Arc<LoadedExecution>,
    contract: &str,
) -> (u64, CallbackBinding) {
    let (binding, id) = start_extension(execution, contract);
    (id.unwrap(), binding)
}

/// [`entered_extension_with_binding`], for a start that may be refused; its
/// scope is then given up, as every dispatcher does.
fn start_extension(
    execution: &Arc<LoadedExecution>,
    contract: &str,
) -> (CallbackBinding, Result<u64>) {
    let invocation = execution.begin_invocation_scope().unwrap();
    let binding = execution
        .bind_root_callback(
            invocation.clone(),
            bmux_plugin_sdk::ServiceCancellation::new(),
        )
        .unwrap();
    let id = execution.begin_with_callback_dispatch(
        NativeOperation::Extension {
            invocation_id: PluginInvocationId::new(),
            contract: contract.into(),
            payload: vec![],
        },
        binding.clone(),
        None,
        None,
    );
    if id.is_err() {
        invocation.close().unwrap();
        // Fails while a failed operation still owns the scope.
        let _ = invocation.finish();
    }
    (binding, id)
}

/// Observe one operation through its waker.
///
/// Fails, rather than spinning, when it is woken far more often than it can
/// progress.
async fn observe_bounded(execution: &LoadedExecution, id: u64) -> NativeOutcome {
    let signal = OperationSignal::new();
    let waker = signal.waker();
    for _ in 0..64 {
        if let Poll::Ready(outcome) = execution
            .poll(id, &mut Context::from_waker(&waker))
            .unwrap()
        {
            return outcome;
        }
        // Test guard only: a lost wake fails instead of hanging the suite.
        switchy_async::time::timeout(bmux_test_support::wait::HANG_GUARD, signal.wait())
            .await
            .expect("the operation is woken")
            .unwrap();
    }
    panic!("operation {id} was woken repeatedly without progressing");
}

/// A native operation that suspends while holding its callback entry (as
/// every generated async provider body does) completes from its own wake.
///
/// Another operation's live entry does not hold back its settlement either.
/// Before, the guest wrapped any pending future whose instance still had a
/// live entry in a terminal drain and never polled it again.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_operation_suspended_inside_its_entry_completes() {
    let artifact = load(&native::WAKE).unwrap();
    let execution = selected_execution(&artifact, &Arc::new(Recorder::default()));
    activate(&execution).await;
    let held = entered_extension(&execution, "held");
    let signal = OperationSignal::new();
    let waker = signal.waker();
    assert!(
        execution
            .poll(held, &mut Context::from_waker(&waker))
            .unwrap()
            .is_pending()
    );
    let entered = entered_extension(&execution, "entered");
    let outcome = observe_bounded(&execution, entered).await;
    assert!(matches!(outcome, NativeOutcome::Bytes(bytes) if bytes == b"entered"));
    execution.acknowledge(entered).await.unwrap();
    // The held operation still holds its entry; releasing it completes it.
    assert!(
        execution
            .poll(held, &mut Context::from_waker(&waker))
            .unwrap()
            .is_pending()
    );
    release(&HELD);
    let outcome = observe_bounded(&execution, held).await;
    assert!(matches!(outcome, NativeOutcome::Bytes(bytes) if bytes == b"held"));
    execution.acknowledge(held).await.unwrap();
    retire(execution).await;
}

/// Operations started concurrently on one native instance (provider calls,
/// commands and events arrive on different threads) all reach the guest:
/// it requires ascending operation identities, so a later identity must
/// never be started before an earlier one.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_native_starts_reach_the_guest_in_identity_order() {
    const STARTS: usize = 16;
    let artifact = load(&native::WAKE).unwrap();
    let execution = selected_execution(&artifact, &Arc::new(Recorder::default()));
    activate(&execution).await;
    let barrier = Arc::new(std::sync::Barrier::new(STARTS));
    // Every starter is spawned before any is joined: they meet at the barrier.
    let mut starters = Vec::with_capacity(STARTS);
    for _ in 0..STARTS {
        let execution = Arc::clone(&execution);
        let barrier = Arc::clone(&barrier);
        starters.push(std::thread::spawn(move || {
            barrier.wait();
            entered_extension(&execution, "delayed")
        }));
    }
    let mut ids = Vec::with_capacity(STARTS);
    for starter in starters {
        ids.push(starter.join().expect("every start is admitted"));
    }
    for id in ids {
        let outcome = observe_bounded(&execution, id).await;
        assert!(matches!(outcome, NativeOutcome::Bytes(bytes) if bytes == b"delayed"));
        execution.acknowledge(id).await.unwrap();
    }
    retire(execution).await;
}

/// Counts the wakes of one observer.
#[derive(Default)]
struct Wakes(std::sync::atomic::AtomicUsize);
impl std::task::Wake for Wakes {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// A host-side dependent of a native operation's callback entry (the lease a
/// nested host call holds, which can outlive the delivery of its reply)
/// refuses the guest's terminal leave, so the guest parks the finished
/// operation in its terminal drain. The guest cannot observe the host
/// releasing that dependent, so the release must wake the operation's
/// observer; nothing else ever polls the operation again.
#[switchy_async::test(flavor = "multi_thread", worker_threads = 2)]
async fn releasing_a_host_dependent_of_a_finished_entry_wakes_its_observer() {
    let artifact = load(&native::WAKE).unwrap();
    let execution = selected_execution(&artifact, &Arc::new(Recorder::default()));
    activate(&execution).await;
    let (id, binding) = entered_extension_with_binding(&execution, "depended");
    let wakes = Arc::new(Wakes::default());
    let waker = Waker::from(Arc::clone(&wakes));
    let mut context = Context::from_waker(&waker);
    // The guest enters its callback entry and suspends inside it.
    assert!(execution.poll(id, &mut context).unwrap().is_pending());
    // The host retains the entry, as a nested call in flight does.
    let dependent = binding.active_entry().unwrap();
    release(&DEPENDED);
    // The body finishes and leaves its entry; the host refuses the leave
    // while its dependent lives, so the operation is parked, not finished.
    assert!(execution.poll(id, &mut context).unwrap().is_pending());
    let before = wakes.0.load(Ordering::SeqCst);
    drop(dependent);
    assert!(
        wakes.0.load(Ordering::SeqCst) > before,
        "releasing the host dependent must wake the parked operation's observer"
    );
    let outcome = observe_bounded(&execution, id).await;
    assert!(matches!(outcome, NativeOutcome::Bytes(bytes) if bytes == b"depended"));
    execution.acknowledge(id).await.unwrap();
    retire(execution).await;
}
