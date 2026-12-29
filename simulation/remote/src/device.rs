//! A device: a machine of its own, whose bmux reaches the host as a paired device's does.

use std::time::Duration;

use bmux_client::{BmuxClient, ClientError};
use bmux_ipc::{
    ErrorCode, InvokeServiceKind, compression_policy::ConnectionLocality,
    transport::ErasedIpcStream,
};
use bmux_remote_transport::{
    command::{self, Outcome, Run, Size, Terminal, client::Event},
    identity::DeviceKey,
    link::PairingLink,
    pairing::client::{Paired, pair},
    relay::RelayPolicy,
    transport::{
        links::RoutePolicyOverrides,
        manager::{ClientTransport, ConnectionManager, HostRoute, Refused},
    },
    trust::Role,
};
use switchy_thread::sync::Arc;
use switchy_uuid::Uuid;

use crate::{
    commands::{Learned, Leave, PROGRAM},
    host::{CAPABILITY, INTERFACE, READ, WRITE},
    program::Program,
};

/// As `bmux connect` waits.
const CONNECT: Duration = Duration::from_secs(20);
const HELLO: Duration = Duration::from_secs(30);
/// How long a call waits for its answer.
const ANSWER: Duration = Duration::from_secs(30);

/// Why a call went unanswered.
#[derive(Debug)]
pub enum CallError {
    /// The host said this device may not connect: whether because it was revoked.
    Refused { revoked: bool, why: String },
    /// The host said it may not make this call.
    Denied,
    /// Anything else: the host may be down, or out of reach.
    Failed(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { revoked: true, why } => write!(f, "refused as revoked: {why}"),
            Self::Refused {
                revoked: false,
                why,
            } => write!(f, "refused as not paired: {why}"),
            Self::Denied => f.write_str("denied"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

/// A machine that pairs with the host.
pub struct Device {
    pub node: String,
    key: DeviceKey,
    program: Program,
    manager: Arc<ConnectionManager>,
    client: Option<BmuxClient>,
}

impl Device {
    /// A device on machine `node`, with a key of its own.
    ///
    /// # Errors
    ///
    /// * If the key cannot be kept
    pub fn new(node: &str) -> Result<Self, String> {
        let state = format!("/state/devices/{node}");
        switchy_fs::sync::create_dir_all(&state).map_err(|error| error.to_string())?;
        let key = DeviceKey::load_or_create(state.as_ref(), "default")
            .map_err(|error| format!("{error:#}"))?;
        let (program, manager) = start(node, &key);
        Ok(Self {
            node: node.to_owned(),
            key,
            program,
            manager,
            client: None,
        })
    }

    /// Its key, as the host lists it.
    #[must_use]
    pub fn key(&self) -> String {
        self.key.public().to_string()
    }

    /// End its bmux and start another, as closing and opening it does.
    pub fn restart(&mut self) {
        self.client = None;
        self.program.end();
        (self.program, self.manager) = start(&self.node, &self.key);
    }

    /// End its bmux, with the run.
    pub fn end(&self) {
        self.program.end();
    }

    /// Leave the host, and come back with the next call.
    pub fn disconnect(&mut self) {
        self.client = None;
    }

    /// Redeem `link`.
    ///
    /// # Errors
    ///
    /// * What the pairing failed with
    pub fn pair(
        &self,
        link: PairingLink,
        role: Role,
    ) -> impl Future<Output = Result<Paired, String>> + Send + use<> {
        let (program, manager) = (self.program.clone(), Arc::clone(&self.manager));
        let (key, name) = (self.key.public(), self.node.clone());
        async move {
            program
                .run(async move { pair(&manager, key, &link, &name, role, |_| {}).await })
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| format!("{error:#}"))
        }
    }

    /// Call the host's notes with `note`, over the connection it has or a new one.
    ///
    /// # Errors
    ///
    /// * Why there was no answer
    pub async fn call(
        &mut self,
        route: &HostRoute,
        principal: Uuid,
        write: bool,
        note: Vec<u8>,
    ) -> Result<Vec<u8>, CallError> {
        let (manager, route) = (Arc::clone(&self.manager), route.clone());
        let (client, name) = (self.client.take(), self.node.clone());
        let (client, answer) = self
            .program
            .run(async move {
                let mut client = match client {
                    Some(client) => client,
                    None => match connect(&manager, &route, principal, name).await {
                        Ok(client) => client,
                        Err(error) => return (None, Err(error)),
                    },
                };
                let (kind, operation) = if write {
                    (InvokeServiceKind::Command, WRITE)
                } else {
                    (InvokeServiceKind::Query, READ)
                };
                client.set_request_timeout(ANSWER);
                match client
                    .invoke_service_raw(CAPABILITY, kind, INTERFACE, operation, note)
                    .await
                {
                    Ok(answer) => (Some(client), Ok(answer)),
                    Err(ClientError::ServerError {
                        code: ErrorCode::PermissionDenied,
                        ..
                    }) => (Some(client), Err(CallError::Denied)),
                    Err(error) => (None, Err(CallError::Failed(format!("call: {error:?}")))),
                }
            })
            .await
            .unwrap_or_else(|error| (None, Err(CallError::Failed(error.to_string()))));
        self.client = client;
        answer
    }

    /// Run [`PROGRAM`] on the host as `id`: `lines` of output, then `code`; on a
    /// `terminal` there, or on pipes.
    pub fn command(
        &self,
        route: &HostRoute,
        id: &str,
        lines: usize,
        code: i32,
        terminal: bool,
        leave: (Leave, Duration),
    ) -> impl Future<Output = Learned> + Send + use<> {
        let (manager, route) = (Arc::clone(&self.manager), route.clone());
        let program = self.program.clone();
        let run = Run {
            id: id.to_owned(),
            command: [PROGRAM, id, &lines.to_string(), &code.to_string()]
                .map(ToOwned::to_owned)
                .to_vec(),
            ..Run::default()
        };
        async move {
            program.run(async move {
                let stream = match open(&manager, &route).await {
                    Ok(stream) => stream,
                    Err(error) => return Learned::Unreached(error),
                };
                let lost = |error: std::io::Error| Learned::Lost(error.to_string());
                let running = if terminal {
                    let terminal = Terminal {
                        size: Size {
                            columns: 80,
                            rows: 24,
                        },
                        kind: Some("xterm-256color".to_owned()),
                        ..Terminal::default()
                    };
                    command::client::run_on_terminal(stream, run, terminal).await
                } else {
                    command::client::run(stream, run).await
                };
                let (input, mut output) = match running {
                    Ok(Ok(running)) => running,
                    Ok(Err(refused)) => return Learned::Refused(refused),
                    Err(error) => return lost(error),
                };
                let (leave, after) = leave;
                let stopper = input.stopper();
                let screen = input.screen();
                let mut leaving = std::pin::pin!(switchy_async::time::sleep(after));
                let mut left = leave == Leave::Stays;
                let mut written = Vec::new();
                loop {
                    switchy_async::select! {
                        event = output.next() => match event {
                            Ok(Event::Output(bytes) | Event::Error(bytes)) => {
                                if let Some(screen) = &screen {
                                    // A lost stream is told by the next event.
                                    let _ = screen.shown(bytes.len()).await;
                                    let rows = u16::try_from(written.len()).unwrap_or(1);
                                    let _ = screen.resize(Size { columns: 80, rows }).await;
                                    let _ = screen.ping().await;
                                }
                                written.extend(bytes);
                            }
                            Ok(Event::Alive) => {}
                            Ok(Event::Ended(ending)) => {
                                return Learned::Ended { ending, output: written };
                            }
                            Err(error) => return lost(error),
                        },
                        () = &mut leaving, if !left => {
                            left = true;
                            match leave {
                                Leave::Stops(stop) => {
                                    let _ = stopper.stop(stop).await;
                                }
                                Leave::Goes | Leave::Stays => {
                                    return Learned::Lost("the device left".to_owned());
                                }
                            }
                        }
                    }
                }
            })
            .await
            .unwrap_or_else(|error| Learned::Lost(error.to_string()))
        }
    }

    /// Ask the host what became of the command `id`.
    ///
    /// # Errors
    ///
    /// * What kept it from answering
    pub fn outcome(
        &self,
        route: &HostRoute,
        id: &str,
    ) -> impl Future<Output = Result<Option<Outcome>, String>> + Send + use<> {
        let (manager, route, id) = (Arc::clone(&self.manager), route.clone(), id.to_owned());
        let program = self.program.clone();
        async move {
            program
                .run(async move {
                    let stream = open(&manager, &route).await?;
                    command::client::outcome(stream, &id)
                        .await
                        .map_err(|error| error.to_string())?
                        .map_err(|refused| refused.to_string())
                })
                .await
                .map_err(|error| error.to_string())?
        }
    }
}

/// A stream to what runs commands on the host.
async fn open(
    manager: &ConnectionManager,
    route: &HostRoute,
) -> Result<bmux_remote_transport::transport::forward::ForwardStream, String> {
    match manager.open_forward(route, command::TARGET, CONNECT).await {
        Ok(Ok(forwarded)) => Ok(forwarded.stream),
        Ok(Err(refusal)) => Err(format!("forward: {refusal}")),
        Err(error) => Err(format!("connect: {error:#}")),
    }
}

/// Start its bmux.
fn start(node: &str, key: &DeviceKey) -> (Program, Arc<ConnectionManager>) {
    (
        Program::on(node),
        ConnectionManager::separate_process(
            key.secret(),
            &ClientTransport {
                relay: RelayPolicy::Auto,
                bind_addr: None,
                links: true,
                link_tuning: RoutePolicyOverrides::default(),
            },
        ),
    )
}

async fn connect(
    manager: &ConnectionManager,
    route: &HostRoute,
    principal: Uuid,
    name: String,
) -> Result<BmuxClient, CallError> {
    let (stream, _path) = manager.open_stream(route, CONNECT).await.map_err(|error| {
        error
            .chain()
            .find_map(|cause| cause.downcast_ref::<Refused>())
            .filter(|refused| refused.is_permanent())
            .map_or_else(
                || CallError::Failed(format!("connect: {error:#}")),
                |refused| CallError::Refused {
                    revoked: refused.is_revoked(),
                    why: format!("{error:#}"),
                },
            )
    })?;
    BmuxClient::connect_with_bridge_stream(
        ErasedIpcStream::new(Box::new(stream)),
        HELLO,
        name,
        principal,
        ConnectionLocality::Remote(
            bmux_config::BmuxConfig::default()
                .behavior
                .compression
                .policy(),
        ),
    )
    .await
    .map_err(|error| CallError::Failed(format!("hello: {error:?}")))
}
