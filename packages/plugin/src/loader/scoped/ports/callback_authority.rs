//! Opaque native projection of actual host callback authority.
#[cfg(test)]
#[path = "callback_authority_tests.rs"]
mod tests;
use super::{HostPorts, guarded, lookup};
use crate::loader::scoped::{
    Result,
    callbacks::{CallbackBinding, CallbackEntryLease},
    failure,
    wake::RefusedReaders,
};
use abi::callback_authority::{NativeCallbackAuthorityV1, NativeCallbackCancelNotifyV1};
use bmux_plugin_runtime::run_shared::{RunShared, Shared};
use bmux_plugin_sdk::abi::{self, AbiStatus};
use std::collections::BTreeMap;
use switchy_thread::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

// simulation-safe: one per run
static NEXT: RunShared<AtomicU64> = RunShared::new(|| AtomicU64::new(1));
// simulation-safe: one per run
static OWNERS: RunShared<Mutex<BTreeMap<u64, Arc<Owner>>>> = RunShared::new(Mutex::default);
fn owners() -> Shared<Mutex<BTreeMap<u64, Arc<Owner>>>> {
    OWNERS.get()
}
struct Owner {
    binding: CallbackBinding,
    port: Arc<HostPorts>,
    state: Mutex<State>,
}
struct State {
    references: usize,
    next: u64,
    entries: BTreeMap<u64, CallbackEntryLease>,
    subscriptions: BTreeMap<u64, Subscription>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Waiting,
    Notifying,
    Done,
}
struct Subscription {
    phase: Arc<Mutex<Phase>>,
    stop: Arc<switchy_async::sync::Notify>,
    /// Native readers whose unsubscribe was refused while notifying.
    refused: Arc<RefusedReaders>,
}
fn owner(handle: u64) -> Result<Arc<Owner>> {
    owners()
        .lock()
        .map_err(|_| failure("callback authority registry poisoned"))?
        .get(&handle)
        .cloned()
        .ok_or_else(|| failure("unknown callback authority"))
}
fn next() -> Result<u64> {
    let next = NEXT.get();
    let mut current = next.load(Ordering::Acquire);
    loop {
        let successor = current
            .checked_add(1)
            .ok_or_else(|| failure("callback identity exhausted"))?;
        match next.compare_exchange(current, successor, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Ok(current),
            Err(observed) => current = observed,
        }
    }
}
impl State {
    fn allocate(&mut self) -> Result<u64> {
        let id = self.next;
        self.next = id
            .checked_add(1)
            .ok_or_else(|| failure("callback child identity exhausted"))?;
        Ok(id)
    }
}
pub(super) unsafe extern "C" fn open(
    handle: u64,
    version: u16,
    output: *mut NativeCallbackAuthorityV1,
) -> AbiStatus {
    if version != 1 || output.is_null() {
        return abi::INVALID_ARGUMENT;
    }
    guarded(|| {
        let port = lookup(handle)?;
        let binding = port
            .callback
            .as_ref()
            .ok_or_else(|| failure("callback authority not bound"))?
            .clone();
        // Opening requires the actual live callback port, never its payload IDs.
        let _admission =
            super::host_start_admission(&port)?.map_err(|_| failure("callback port cancelled"))?;
        {
            let state = port
                .state
                .lock()
                .map_err(|_| failure("native port state poisoned"))?;
            if state.closed || !state.retained {
                return Err(failure("callback port closed"));
            }
        }
        binding.validate()?;
        let handle = next()?;
        let owner = Arc::new(Owner {
            binding,
            port,
            state: Mutex::new(State {
                references: 1,
                next: 1,
                entries: BTreeMap::new(),
                subscriptions: BTreeMap::new(),
            }),
        });
        let shared = owners();
        let mut registry = shared
            .lock()
            .map_err(|_| failure("callback authority registry poisoned"))?;
        if registry.len() >= 4096 {
            return Err(failure("callback authority capacity exhausted"));
        }
        registry.insert(handle, owner);
        drop(registry);
        unsafe {
            output.write(NativeCallbackAuthorityV1 {
                size: u32::try_from(std::mem::size_of::<NativeCallbackAuthorityV1>())
                    .map_err(|e| failure(e.to_string()))?,
                version: 1,
                handle,
                retain,
                release,
                check_live,
                enter,
                leave,
                subscribe_cancel,
                unsubscribe_cancel,
                bind_entry_ports,
            });
        }
        Ok(())
    })
}
unsafe extern "C" fn retain(handle: u64) -> AbiStatus {
    guarded(|| {
        let owner = owner(handle)?;
        let mut state = owner
            .state
            .lock()
            .map_err(|_| failure("callback authority poisoned"))?;
        if state.references == 0 {
            return Err(failure("callback authority released"));
        }
        state.references = state
            .references
            .checked_add(1)
            .ok_or_else(|| failure("callback refcount exhausted"))?;
        drop(state);
        Ok(())
    })
}
unsafe extern "C" fn release(handle: u64) -> AbiStatus {
    let mut status = abi::OK;
    let result = guarded(|| {
        let shared = owners();
        let mut registry = shared
            .lock()
            .map_err(|_| failure("callback authority registry poisoned"))?;
        let owner = registry
            .get(&handle)
            .cloned()
            .ok_or_else(|| failure("unknown callback authority"))?;
        let mut state = owner
            .state
            .lock()
            .map_err(|_| failure("callback authority poisoned"))?;
        if state.references == 1 && (!state.entries.is_empty() || !state.subscriptions.is_empty()) {
            status = abi::BUSY;
        } else {
            state.references = state
                .references
                .checked_sub(1)
                .ok_or_else(|| failure("callback authority already released"))?;
            if state.references == 0 {
                registry.remove(&handle);
            }
        }
        drop(state);
        drop(registry);
        Ok(())
    });
    if result == abi::OK { status } else { result }
}
unsafe extern "C" fn check_live(handle: u64) -> AbiStatus {
    guarded(|| owner(handle)?.binding.validate())
}
unsafe extern "C" fn enter(handle: u64, output: *mut u64) -> AbiStatus {
    if output.is_null() {
        return abi::INVALID_ARGUMENT;
    }
    unsafe {
        output.write(0);
    }
    guarded(|| {
        let owner = owner(handle)?;
        let entry = owner.binding.enter().map_err(|e| failure(e.message))?;
        // Native authority v1 has no way to tell the component's adapter that
        // this lease is a same-instance re-entry, so its instance gate would
        // queue behind the live ancestor. Reject instead of risking deadlock.
        if entry.is_reentrant() {
            return Err(failure(
                "reentrant entry unsupported over native callback authority v1: the component \
                 adapter cannot be told to skip its instance gate wait",
            ));
        }
        let mut state = owner
            .state
            .lock()
            .map_err(|_| failure("callback authority poisoned"))?;
        if state.references == 0 {
            return Err(failure("callback authority released"));
        }
        let id = state.allocate()?;
        state.entries.insert(id, entry);
        drop(state);
        unsafe {
            output.write(id);
        }
        Ok(())
    })
}
unsafe extern "C" fn leave(handle: u64, lease: u64) -> AbiStatus {
    let mut status = abi::OK;
    let result = guarded(|| {
        let owner = owner(handle)?;
        let mut state = owner
            .state
            .lock()
            .map_err(|_| failure("callback authority poisoned"))?;
        if state
            .entries
            .get(&lease)
            .ok_or_else(|| failure("unknown callback entry lease"))?
            .refuse_leave()
        {
            status = abi::BUSY;
            return Ok(());
        }
        let entry = state
            .entries
            .remove(&lease)
            .ok_or_else(|| failure("unknown callback entry lease"))?;
        drop(state);
        drop(entry);
        Ok(())
    });
    if result == abi::OK { status } else { result }
}
unsafe extern "C" fn subscribe_cancel(
    handle: u64,
    notify: NativeCallbackCancelNotifyV1,
    userdata: u64,
    output: *mut u64,
) -> AbiStatus {
    if output.is_null() {
        return abi::INVALID_ARGUMENT;
    }
    unsafe {
        output.write(0);
    }
    guarded(|| {
        let owner = owner(handle)?;
        let runtime = owner
            .binding
            .runtime()
            .ok_or_else(|| failure("callback cancellation needs the selected callback runtime"))?;
        let mut state = owner
            .state
            .lock()
            .map_err(|_| failure("callback authority poisoned"))?;
        if state.references == 0 || state.subscriptions.len() >= 32 {
            return Err(failure(
                "callback cancellation subscription capacity exhausted",
            ));
        }
        let budget = owner.binding.subscription()?;
        let id = state.allocate()?;
        let subscription = Subscription {
            phase: Arc::new(Mutex::new(Phase::Waiting)),
            stop: Arc::new(switchy_async::sync::Notify::new()),
            refused: Arc::new(RefusedReaders::default()),
        };
        let phase = Arc::clone(&subscription.phase);
        let stop = Arc::clone(&subscription.stop);
        let refused = Arc::clone(&subscription.refused);
        state.subscriptions.insert(id, subscription);
        unsafe {
            output.write(id);
        }
        drop(state);
        let cancelled = owner.binding.context().cancelled();
        // A task on the selected host runtime, woken by the cancellation (or
        // by unsubscribe), never a parked thread per subscription.
        drop(runtime.spawn(async move {
            let _budget = budget;
            switchy_async::select! {
                _ = cancelled => {}
                () = stop.notified() => {}
            }
            // The phase decides under its lock, so unsubscribe either sees
            // the notification in flight (BUSY) or prevents it entirely.
            let notifying = {
                let mut phase = phase
                    .lock()
                    .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner);
                let start = *phase == Phase::Waiting;
                if start {
                    *phase = Phase::Notifying;
                }
                start
            };
            if notifying {
                // Exactly once; it never executes author work.
                unsafe {
                    notify(userdata);
                }
                *phase
                    .lock()
                    .unwrap_or_else(switchy_thread::sync::PoisonError::into_inner) = Phase::Done;
                // An unsubscribe refused meanwhile may now succeed.
                refused.release();
            }
        }));
        Ok(())
    })
}
unsafe extern "C" fn unsubscribe_cancel(handle: u64, subscription: u64) -> AbiStatus {
    let mut status = abi::OK;
    let result = guarded(|| {
        let owner = owner(handle)?;
        let mut state = owner
            .state
            .lock()
            .map_err(|_| failure("callback authority poisoned"))?;
        let sub = state
            .subscriptions
            .get(&subscription)
            .ok_or_else(|| failure("unknown callback cancellation subscription"))?;
        {
            let mut phase = sub
                .phase
                .lock()
                .map_err(|_| failure("callback cancellation notifier poisoned"))?;
            match *phase {
                // Fenced: the notifier can no longer start the external call.
                Phase::Waiting => *phase = Phase::Done,
                // The external call is running; the reader is woken to
                // retry once it ends (registered under the phase lock the
                // notifier ends it under).
                Phase::Notifying => {
                    sub.refused.refuse_if(|| true);
                    status = abi::BUSY;
                    return Ok(());
                }
                Phase::Done => {}
            }
        }
        let sub = state
            .subscriptions
            .remove(&subscription)
            .ok_or_else(|| failure("subscription disappeared"))?;
        drop(state);
        // Let a still-waiting notifier task finish now.
        sub.stop.notify_one();
        Ok(())
    });
    if result == abi::OK { status } else { result }
}
unsafe extern "C" fn bind_entry_ports(
    handle: u64,
    lease: u64,
    output: *mut abi::callback_authority::NativeInvocationPortsV3CallbackAuthorityV1,
) -> AbiStatus {
    if output.is_null() {
        return abi::INVALID_ARGUMENT;
    }
    guarded(|| {
        let owner = owner(handle)?;
        owner.binding.validate()?;
        let entry = owner
            .state
            .lock()
            .map_err(|_| failure("callback authority poisoned"))?
            .entries
            .get(&lease)
            .cloned()
            .ok_or_else(|| failure("unknown callback entry lease"))?;
        entry.validate_binding(&owner.binding)?;
        let table = owner.port.bind_entry(entry)?;
        unsafe {
            output.write(table);
        }
        Ok(())
    })
}
