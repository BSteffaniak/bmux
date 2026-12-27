//! The host port a bmux program offers the playbook plugin: [`HostAdapter`] in
//! process, and the same adapter as messages to a dynamic library.
use super::{
    AttachInput, AttachSimulation, HostAdapter, HostFuture, KeyProcessor, LocatedText, RealAttach,
    RealAttachRequest, Roots, SimulationState, SimulationStep, remaining,
};
use bmux_config::{BmuxConfig, ConfigPaths};
use bmux_error::{Context as _, Error, Result, err};
use bmux_keybind::RuntimeAction;
use bmux_keyboard::KeyStroke;
use bmux_plugin::host_ports::{self, Route};
use bmux_plugin_runtime::rt::services::{
    ScopeServices, ServiceOutcome, StreamEvents, StreamItem, open_scope_service,
};
use bmux_plugin_sdk::definition::ActivationCapabilities;
use bmux_plugin_sdk::{decode_service_message, encode_service_message};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::time::Duration;
// simulation-safe: deadlines of attaches, which a server has none of.
use std::time::Instant;
use switchy_async::sync::RwLock;
use switchy_thread::sync::atomic::{AtomicU64, Ordering};
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError};
use switchy_uuid::Uuid;

/// The activation service a dynamic plugin reaches the port through.
const SERVICE: &str = "bmux.playbook.host";

/// The port as its host offers it, in process.
struct Offered(Arc<dyn HostAdapter>);

/// Offer `host` to every activation this binder is bound to.
#[must_use]
pub fn binder(host: Arc<dyn HostAdapter>) -> Arc<bmux_plugin::ActivationBinder> {
    Arc::new(move |_scope, capabilities| {
        let served = Arc::new(Served(Arc::new(Objects {
            host: Arc::clone(&host),
            next: AtomicU64::new(1),
            open: Mutex::default(),
        })));
        host_ports::offer(capabilities, SERVICE, Offered(Arc::clone(&host)), served).map_err(
            |error| bmux_plugin_sdk::PluginError::ServiceProtocol {
                details: error.message,
            },
        )
    })
}

/// The host of the activation of `capabilities`: only the ones a program makes
/// for its own commands have it.
#[must_use]
pub fn take(capabilities: &ActivationCapabilities) -> Option<Arc<dyn HostAdapter>> {
    Some(match host_ports::take::<Offered>(capabilities, SERVICE)? {
        Route::Local(Offered(host)) => host,
        Route::Remote { scope } => Arc::new(Remote(scope)),
    })
}

// ---- Messages -----------------------------------------------------------------

/// A call the host answers at once, with a `Result<_, String>` of the type the
/// guest's caller names, or (for the last three) when it is done.
#[derive(Serialize, Deserialize)]
enum Call {
    SelectedRuntime,
    ParseKeyChord(String),
    /// A configuration as JSON: its fields are optional and defaulted, which
    /// only a self-describing format carries.
    OpenKeys(String),
    Keys(u64, KeysCall),
    OpenSimulation(u16, u16),
    Simulation(u64, SimulationCall),
    Attach(u64, AttachCall),
    /// The guest dropped the object.
    Close(u64),
    OpenAttach(RealAttachRequest),
    AttachWait(u64, AttachWait),
    Detach(u64),
}

#[derive(Serialize, Deserialize)]
enum KeysCall {
    SetScrollMode(bool),
    Stroke(KeyStroke),
    Flush,
}

#[derive(Serialize, Deserialize)]
enum SimulationCall {
    Apply(SimulationStep),
    SendChord(String),
    State,
    Locate(String),
    SelectedText,
}

#[derive(Serialize, Deserialize)]
enum AttachCall {
    EnsureInputResolved,
    AttachedSession,
    RenderedText,
    DrainOutput,
    OutputByteCount,
}

/// Attach work that takes time. An `Instant` means nothing to another image,
/// so deadlines travel as the time left.
#[derive(Serialize, Deserialize)]
enum AttachWait {
    Input(AttachInput, Duration),
    Action(String, Duration),
    Ready,
    Resize(u16, u16, Duration),
}

#[derive(Serialize, Deserialize)]
struct Selected {
    config: String,
    roots: Roots,
}

#[derive(Serialize, Deserialize)]
struct OpenedAttach {
    id: u64,
    prefix: String,
}

// ---- Host side ----------------------------------------------------------------

/// Serves one activation: what it opened lives here until it closes it or its
/// scope ends.
struct Served(Arc<Objects>);

struct Objects {
    host: Arc<dyn HostAdapter>,
    next: AtomicU64,
    open: Mutex<BTreeMap<u64, Object>>,
}

/// An attach the guest drives; empty once detached.
type SharedAttach = Arc<RwLock<Option<Box<dyn RealAttach>>>>;

#[derive(Clone)]
enum Object {
    Keys(Arc<Mutex<Box<dyn KeyProcessor>>>),
    Simulation(Arc<Mutex<Box<dyn AttachSimulation>>>),
    Attach(SharedAttach),
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the guest decodes as the `Result` of its call.
fn encode<T: Serialize>(result: Result<T>) -> Vec<u8> {
    encode_service_message(&result.map_err(|error| format!("{error:#}"))).unwrap_or_default()
}

fn attach_ended() -> Error {
    err!("the attach has ended")
}

impl Objects {
    fn insert(&self, object: Object) -> u64 {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        lock(&self.open).insert(id, object);
        id
    }

    fn get(&self, id: u64) -> Result<Object> {
        lock(&self.open)
            .get(&id)
            .cloned()
            .ok_or_else(|| err!("playbook host object {id} is closed"))
    }

    fn attach(&self, id: u64) -> Result<SharedAttach> {
        match self.get(id)? {
            Object::Attach(attach) => Ok(attach),
            Object::Keys(_) | Object::Simulation(_) => Err(err!("{id} is not an attach")),
        }
    }

    fn selected(&self) -> Result<Option<Selected>> {
        self.host
            .selected_runtime()?
            .map(|(config, paths)| {
                Ok(Selected {
                    config: serde_json::to_string(&config)?,
                    roots: Roots::from(&paths),
                })
            })
            .transpose()
    }

    fn open_keys(&self, config: &str) -> Result<u64> {
        let keys = self.host.key_processor(&serde_json::from_str(config)?)?;
        Ok(self.insert(Object::Keys(Arc::new(Mutex::new(keys)))))
    }

    fn open_simulation(&self, cols: u16, rows: u16) -> Result<u64> {
        let simulation = self.host.simulation(cols, rows)?;
        Ok(self.insert(Object::Simulation(Arc::new(Mutex::new(simulation)))))
    }

    fn keys(&self, id: u64, call: KeysCall) -> Vec<u8> {
        let keys = match self.get(id) {
            Ok(Object::Keys(keys)) => keys,
            Ok(_) => return encode::<()>(Err(err!("{id} is not a keymap"))),
            Err(error) => return encode::<()>(Err(error)),
        };
        let mut keys = lock(&keys);
        match call {
            KeysCall::SetScrollMode(active) => encode(keys.set_scroll_mode(active)),
            KeysCall::Stroke(stroke) => encode(keys.process_stroke(stroke)),
            KeysCall::Flush => encode(keys.flush()),
        }
    }

    fn simulation(&self, id: u64, call: SimulationCall) -> Vec<u8> {
        let simulation = match self.get(id) {
            Ok(Object::Simulation(simulation)) => simulation,
            Ok(_) => return encode::<()>(Err(err!("{id} is not a simulation"))),
            Err(error) => return encode::<()>(Err(error)),
        };
        let mut simulation = lock(&simulation);
        match call {
            SimulationCall::Apply(step) => encode(simulation.apply(step)),
            SimulationCall::SendChord(chord) => encode(simulation.send_attach_chord(&chord)),
            SimulationCall::State => encode(simulation.state()),
            SimulationCall::Locate(text) => encode(simulation.locate_text(&text)),
            SimulationCall::SelectedText => encode(simulation.selected_text()),
        }
    }

    fn attach_now(&self, id: u64, call: &AttachCall) -> Vec<u8> {
        let attach = match self.attach(id) {
            Ok(attach) => attach,
            Err(error) => return encode::<()>(Err(error)),
        };
        // Only detaching takes the lock exclusively.
        let guard = attach.try_read();
        let Some(attach) = guard.as_ref().ok().and_then(|guard| guard.as_ref()) else {
            return encode::<()>(Err(attach_ended()));
        };
        match call {
            AttachCall::EnsureInputResolved => encode(attach.ensure_input_resolved()),
            AttachCall::AttachedSession => encode(attach.attached_session_id()),
            AttachCall::RenderedText => encode(attach.rendered_text()),
            AttachCall::DrainOutput => encode(attach.drain_output()),
            AttachCall::OutputByteCount => encode(attach.output_byte_count()),
        }
    }

    async fn open_attach(&self, request: RealAttachRequest) -> Result<OpenedAttach> {
        let attach = self.host.start_real_attach(request).await?;
        let prefix = attach.prefix_chord().to_owned();
        let id = self.insert(Object::Attach(Arc::new(RwLock::new(Some(attach)))));
        Ok(OpenedAttach { id, prefix })
    }

    async fn attach_wait(&self, id: u64, call: AttachWait) -> Result<Option<Uuid>> {
        let attach = self.attach(id)?;
        let guard = attach.read().await;
        let attach = guard.as_ref().ok_or_else(attach_ended)?;
        let at = |left: Duration| Instant::now() + left;
        match call {
            AttachWait::Input(input, left) => attach.send_input(input, at(left)).await.map(Some),
            AttachWait::Action(name, left) => attach.send_action(name, at(left)).await.map(Some),
            AttachWait::Resize(cols, rows, left) => {
                attach.resize(cols, rows, at(left)).await.map(Some)
            }
            AttachWait::Ready => attach.wait_until_ready().await.map(|()| None),
        }
    }

    async fn detach(&self, id: u64) -> Result<()> {
        let attach = self.attach(id)?;
        lock(&self.open).remove(&id);
        let attach = attach.write().await.take().ok_or_else(attach_ended)?;
        attach.detach().await
    }
}

impl ScopeServices for Served {
    fn provides(&self, name: &str) -> bool {
        name == SERVICE
    }

    fn open(&self, name: &str, request: Vec<u8>, events: StreamEvents) -> Option<ServiceOutcome> {
        if name != SERVICE {
            return None;
        }
        let objects = &self.0;
        let call = match decode_service_message::<Call>(&request) {
            Ok(call) => call,
            Err(error) => {
                let refusal = encode::<()>(Err(err!("undecodable playbook host call: {error}")));
                return Some(host_ports::answer(&events, refusal));
            }
        };
        let answer = match call {
            Call::SelectedRuntime => encode(objects.selected()),
            Call::ParseKeyChord(chord) => encode(objects.host.parse_key_chord(&chord)),
            Call::OpenKeys(config) => encode(objects.open_keys(&config)),
            Call::Keys(id, call) => objects.keys(id, call),
            Call::OpenSimulation(cols, rows) => encode(objects.open_simulation(cols, rows)),
            Call::Simulation(id, call) => objects.simulation(id, call),
            Call::Attach(id, call) => objects.attach_now(id, &call),
            Call::Close(id) => {
                let closed = lock(&objects.open).remove(&id);
                drop(closed);
                encode(Ok(()))
            }
            Call::OpenAttach(request) => {
                let objects = Arc::clone(objects);
                return Some(Box::pin(async move {
                    encode(objects.open_attach(request).await)
                }));
            }
            Call::AttachWait(id, call) => {
                let objects = Arc::clone(objects);
                return Some(Box::pin(async move {
                    encode(objects.attach_wait(id, call).await)
                }));
            }
            Call::Detach(id) => {
                let objects = Arc::clone(objects);
                return Some(Box::pin(async move { encode(objects.detach(id).await) }));
            }
        };
        Some(host_ports::answer(&events, answer))
    }
}

// ---- Guest side ---------------------------------------------------------------

fn gone() -> Error {
    err!("the bmux this playbook runs in is not available")
}

fn decode<T: DeserializeOwned>(answer: &[u8]) -> Result<T> {
    decode_service_message::<std::result::Result<T, String>>(answer)
        .context("undecodable playbook host answer")?
        .map_err(Error::msg)
}

/// Make a call the host answers at once.
fn ask<T: DeserializeOwned>(scope: u64, call: &Call) -> Result<T> {
    let request = encode_service_message(call)?;
    decode(&host_ports::query(scope, SERVICE, &request).ok_or_else(gone)?)
}

/// Make a call the host answers when it is done. Dropping it cancels the work.
async fn wait<T: DeserializeOwned>(scope: u64, call: Call) -> Result<T> {
    let request = encode_service_message(&call)?;
    let mut call = open_scope_service(scope, SERVICE, &request, 1).ok_or_else(gone)?;
    if call.refused().is_some() {
        return Err(gone());
    }
    match call.next().await {
        Ok(StreamItem::Terminal(answer) | StreamItem::Event(answer)) => decode(&answer),
        Err(_) => Err(gone()),
    }
}

/// The host of the instance scope it names.
#[derive(Debug)]
struct Remote(u64);

/// An object the host keeps for the guest until this is dropped.
struct Handle {
    scope: u64,
    id: u64,
}

impl Drop for Handle {
    fn drop(&mut self) {
        // Nothing is left to close once the host is gone.
        let _ = ask::<()>(self.scope, &Call::Close(self.id));
    }
}

impl HostAdapter for Remote {
    fn selected_runtime(&self) -> Result<Option<(BmuxConfig, ConfigPaths)>> {
        ask::<Option<Selected>>(self.0, &Call::SelectedRuntime)?
            .map(|selected| {
                Ok((
                    serde_json::from_str(&selected.config)?,
                    ConfigPaths::from(selected.roots),
                ))
            })
            .transpose()
    }

    fn parse_key_chord(&self, chord: &str) -> Result<Vec<KeyStroke>> {
        ask(self.0, &Call::ParseKeyChord(chord.to_owned()))
    }

    fn key_processor(&self, config: &BmuxConfig) -> Result<Box<dyn KeyProcessor>> {
        let id = ask(self.0, &Call::OpenKeys(serde_json::to_string(config)?))?;
        Ok(Box::new(RemoteKeys(Handle { scope: self.0, id })))
    }

    fn start_real_attach(&self, request: RealAttachRequest) -> HostFuture<'_, Box<dyn RealAttach>> {
        Box::pin(async move {
            let opened: OpenedAttach = wait(self.0, Call::OpenAttach(request)).await?;
            Ok(Box::new(RemoteAttach {
                handle: Handle {
                    scope: self.0,
                    id: opened.id,
                },
                prefix: opened.prefix,
            }) as Box<dyn RealAttach>)
        })
    }

    fn simulation(&self, cols: u16, rows: u16) -> Result<Box<dyn AttachSimulation>> {
        let id = ask(self.0, &Call::OpenSimulation(cols, rows))?;
        Ok(Box::new(RemoteSimulation(Handle { scope: self.0, id })))
    }
}

struct RemoteKeys(Handle);

impl RemoteKeys {
    fn ask<T: DeserializeOwned>(&self, call: KeysCall) -> Result<T> {
        ask(self.0.scope, &Call::Keys(self.0.id, call))
    }
}

impl KeyProcessor for RemoteKeys {
    fn set_scroll_mode(&mut self, active: bool) -> Result<()> {
        self.ask(KeysCall::SetScrollMode(active))
    }
    fn process_stroke(&mut self, stroke: KeyStroke) -> Result<Vec<RuntimeAction>> {
        self.ask(KeysCall::Stroke(stroke))
    }
    fn flush(&mut self) -> Result<Vec<RuntimeAction>> {
        self.ask(KeysCall::Flush)
    }
}

struct RemoteSimulation(Handle);

impl RemoteSimulation {
    fn ask<T: DeserializeOwned>(&self, call: SimulationCall) -> Result<T> {
        ask(self.0.scope, &Call::Simulation(self.0.id, call))
    }
}

impl AttachSimulation for RemoteSimulation {
    fn apply(&mut self, step: SimulationStep) -> Result<()> {
        self.ask(SimulationCall::Apply(step))
    }
    fn send_attach_chord(&mut self, chord: &str) -> Result<Vec<String>> {
        self.ask(SimulationCall::SendChord(chord.to_owned()))
    }
    fn state(&self) -> Result<SimulationState> {
        self.ask(SimulationCall::State)
    }
    fn locate_text(&self, text: &str) -> Result<Option<LocatedText>> {
        self.ask(SimulationCall::Locate(text.to_owned()))
    }
    fn selected_text(&mut self) -> Result<Option<String>> {
        self.ask(SimulationCall::SelectedText)
    }
}

struct RemoteAttach {
    handle: Handle,
    prefix: String,
}

impl RemoteAttach {
    fn ask<T: DeserializeOwned>(&self, call: AttachCall) -> Result<T> {
        ask(self.handle.scope, &Call::Attach(self.handle.id, call))
    }

    async fn wait(&self, call: AttachWait) -> Result<Option<Uuid>> {
        wait(self.handle.scope, Call::AttachWait(self.handle.id, call)).await
    }

    async fn wait_for_target(&self, call: AttachWait) -> Result<Uuid> {
        self.wait(call)
            .await?
            .context("the host acknowledged input without a target")
    }
}

impl RealAttach for RemoteAttach {
    fn send_input(&self, input: AttachInput, deadline: Instant) -> HostFuture<'_, Uuid> {
        Box::pin(self.wait_for_target(AttachWait::Input(input, remaining(deadline))))
    }
    fn send_action(&self, action: String, deadline: Instant) -> HostFuture<'_, Uuid> {
        Box::pin(self.wait_for_target(AttachWait::Action(action, remaining(deadline))))
    }
    fn prefix_chord(&self) -> &str {
        &self.prefix
    }
    fn ensure_input_resolved(&self) -> Result<()> {
        self.ask(AttachCall::EnsureInputResolved)
    }
    fn wait_until_ready(&self) -> HostFuture<'_, ()> {
        Box::pin(async move { self.wait(AttachWait::Ready).await.map(|_| ()) })
    }
    fn resize(&self, cols: u16, rows: u16, deadline: Instant) -> HostFuture<'_, Uuid> {
        Box::pin(self.wait_for_target(AttachWait::Resize(cols, rows, remaining(deadline))))
    }
    fn attached_session_id(&self) -> Result<Option<Uuid>> {
        self.ask(AttachCall::AttachedSession)
    }
    fn rendered_text(&self) -> Result<String> {
        self.ask(AttachCall::RenderedText)
    }
    fn drain_output(&self) -> Result<Vec<Vec<u8>>> {
        self.ask(AttachCall::DrainOutput)
    }
    fn output_byte_count(&self) -> Result<usize> {
        self.ask(AttachCall::OutputByteCount)
    }
    fn detach(self: Box<Self>) -> HostFuture<'static, ()> {
        Box::pin(async move { wait(self.handle.scope, Call::Detach(self.handle.id)).await })
    }
}
