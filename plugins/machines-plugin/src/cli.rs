//! The `bmux machine` commands, run in the invoking process.
use crate::setup::{self, SetupError};
use bmux_client::BmuxClient;
use bmux_connections_plugin_api::{peer_trust_commands, saved_hosts_state};
use bmux_error::{Context, Result, bail, ensure, err};
use bmux_machines_plugin_api::machine_types::{
    CreateRequest, Machine, MachineError, MachineState, Provider, Reach,
};
use bmux_machines_plugin_api::provider_types::ProviderStatus;
use bmux_machines_plugin_api::{machine_commands, provider_commands};
use bmux_plugin::{HostRuntimeApi as _, TypedServiceCaller};
use bmux_plugin_sdk::prelude::NativeCommandContext;
use bmux_plugin_sdk::rt;
use bmux_plugin_sdk::rt::process::Command;
use bmux_plugin_sdk::{CoreCliCommandRequest, StorageGetRequest, StorageKey, StorageSetRequest};
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::time::{Duration, UNIX_EPOCH};
use switchy_process::{eprintln, println};

const DEFAULT_HOURS: f64 = 2.0;
const POLL: Duration = Duration::from_secs(3);
/// Copying a large disk takes minutes.
const START_LIMIT: Duration = Duration::from_mins(20);
/// How long one provider operation may take.
const PROVIDER_LIMIT: Duration = Duration::from_mins(5);

/// The value of `--flag VALUE` or `--flag=VALUE`.
fn option<'a>(arguments: &'a [String], flag: &str) -> Option<&'a str> {
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        if argument == flag {
            return iter.next().map(String::as_str);
        }
        if let Some(value) = argument
            .strip_prefix(flag)
            .and_then(|rest| rest.strip_prefix('='))
        {
            return Some(value);
        }
    }
    None
}

/// The machine the command names: its first argument that is no option.
fn name(arguments: &[String]) -> Result<&str> {
    let mut iter = arguments.iter();
    while let Some(argument) = iter.next() {
        if !argument.starts_with('-') {
            return Ok(argument);
        }
        // Every option before the name takes a value.
        if !argument.contains('=') {
            iter.next();
        }
    }
    bail!("give the machine's name")
}

fn lifetime(arguments: &[String]) -> Result<u64> {
    let hours = match option(arguments, "--hours") {
        Some(hours) => hours
            .parse()
            .context("--hours is a number, such as 8 or 0.5")?,
        None => DEFAULT_HOURS,
    };
    let seconds: f64 = hours * 3600.0;
    ensure!(
        (60.0..=31_536_000.0).contains(&seconds),
        "--hours must be between a minute and a year"
    );
    Ok(Duration::from_secs_f64(seconds).as_secs())
}

/// The connection to the local server, whose machine providers do the work.
struct Session {
    client: BmuxClient,
    providers: Vec<Provider>,
    statuses: Vec<ProviderStatus>,
}

impl Session {
    async fn connect(context: &NativeCommandContext) -> Result<Self> {
        let connection = &context.connection;
        let paths = bmux_config::ConfigPaths::new(
            connection.config_dir.clone().into(),
            connection.runtime_dir.clone().into(),
            connection.data_dir.clone().into(),
            connection.state_dir.clone().into(),
        );
        let mut client = BmuxClient::connect_with_paths(&paths, "bmux-machine")
            .await
            .context(
                "the bmux server is not running; start it with `bmux server start --daemon`",
            )?;
        client.set_request_timeout(PROVIDER_LIMIT);
        let providers = machine_commands::client::providers(&mut client).await?;
        ensure!(
            !providers.is_empty(),
            "no machine provider plugin is enabled"
        );
        let statuses = provider_commands::client::statuses(&mut client).await?;
        Ok(Self {
            client,
            providers,
            statuses,
        })
    }

    fn status(&self, provider: &str) -> Option<&ProviderStatus> {
        self.statuses
            .iter()
            .find(|status| status.provider == provider)
    }

    /// Whether the provider's machines are computers the user already has.
    fn existing(&self, provider: &str) -> bool {
        self.status(provider).is_some_and(|status| status.existing)
    }

    fn ready(&self) -> impl Iterator<Item = &Provider> {
        self.providers
            .iter()
            .filter(|provider| provider.problem.is_none())
    }

    /// What keeps providers from being used, a line each: of those the user set
    /// up, or of all of them.
    fn problems(&self, all: bool) -> String {
        self.providers
            .iter()
            .filter(|provider| all || self.status(&provider.id).is_none_or(|status| status.set_up))
            .filter_map(|provider| {
                let problem = provider.problem.as_ref()?;
                Some(format!("\n{}: {problem}", provider.name))
            })
            .collect()
    }

    /// The provider to create a machine with, or with `existing` to add a
    /// computer with. Several ready ones are a choice for the user.
    fn choose(&self, named: Option<&str>, existing: bool) -> Result<String> {
        if let Some(named) = named {
            let provider = self
                .providers
                .iter()
                .find(|provider| provider.id == named)
                .with_context(|| {
                    let known: Vec<_> = self.providers.iter().map(|known| &*known.id).collect();
                    format!(
                        "no provider is called {named}; there is {}",
                        known.join(", ")
                    )
                })?;
            if let Some(problem) = &provider.problem {
                bail!("{}: {problem}", provider.name);
            }
            if self.existing(named) != existing {
                bail!(
                    "{}",
                    if existing {
                        format!(
                            "{} makes its own machines; use `bmux machine create`",
                            provider.name
                        )
                    } else {
                        format!(
                            "{} machines are computers you already have; use `bmux machine add`",
                            provider.name
                        )
                    }
                );
            }
            return Ok(provider.id.clone());
        }
        let ready: Vec<_> = self
            .ready()
            .map(|provider| &*provider.id)
            .filter(|provider| self.existing(provider) == existing)
            .collect();
        match ready.as_slice() {
            [] => bail!("no machine provider is ready{}", self.problems(true)),
            [provider] => Ok((*provider).to_owned()),
            several => bail!("choose a provider with --provider: {}", several.join(", ")),
        }
    }

    async fn machines(&mut self, provider: &str) -> Result<Vec<Machine>> {
        answered(
            machine_commands::client::list_machines(&mut self.client, provider.to_owned()).await?,
        )
    }

    /// The machine called `name` and its provider. Every ready provider is
    /// asked, so one name never stands for two machines.
    async fn find(&mut self, name: &str) -> Result<Option<Found>> {
        let ready: Vec<_> = self.ready().map(|provider| provider.id.clone()).collect();
        let mut found = Vec::new();
        for provider in ready {
            let machines = self.machines(&provider).await?;
            found.extend(
                machines
                    .into_iter()
                    .filter(|machine| machine.name == name)
                    .map(|machine| Found {
                        provider: provider.clone(),
                        machine,
                    }),
            );
        }
        ensure!(found.len() <= 1, "several machines are called {name}");
        Ok(found.pop())
    }

    async fn require(&mut self, name: &str) -> Result<Found> {
        let found = self.find(name).await?;
        found.with_context(|| format!("no machine is called {name}{}", self.problems(false)))
    }

    async fn reach(&mut self, found: &Found, terminal: bool) -> Result<Reach> {
        let (provider, id) = (found.provider.clone(), found.machine.id.clone());
        answered(machine_commands::client::reach(&mut self.client, provider, id, terminal).await?)
    }

    /// The host key saved under `alias`, if any.
    async fn saved_host(&mut self, alias: &str) -> Result<Option<String>> {
        let hosts = saved_hosts_state::client::list_saved_hosts(&mut self.client).await?;
        Ok(hosts
            .into_iter()
            .find(|host| host.alias == alias)
            .map(|host| host.host_key))
    }

    /// Forget a machine's saved host, under whatever name it has by now.
    async fn forget_host(&mut self, paired: &Paired) -> Result<()> {
        let hosts = saved_hosts_state::client::list_saved_hosts(&mut self.client).await?;
        for host in hosts {
            if host.host_key == paired.host_key {
                peer_trust_commands::client::forget_saved_host(
                    &mut self.client,
                    host.alias,
                    host.host_key,
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Wait until the machine runs.
    async fn wait(&mut self, mut found: Found) -> Result<Found> {
        let started = switchy_time::instant_now();
        let mut shown = String::new();
        loop {
            let Found { provider, machine } = &found;
            match machine.state {
                MachineState::Running => return Ok(found),
                MachineState::Starting => {}
                // A start that was only just accepted may still show the state
                // it began in.
                MachineState::Stopped | MachineState::Stopping
                    if started.elapsed() < Duration::from_secs(60) => {}
                _ => bail!("{} is {}", machine.name, status(machine)),
            }
            let status = status(machine);
            ensure!(
                started.elapsed() < START_LIMIT,
                "{} is still {status}",
                machine.name
            );
            if shown != status {
                eprintln!("{}: {status}", machine.name);
                shown = status;
            }
            rt::time::sleep(POLL).await;
            let (provider, id) = (provider.clone(), machine.id.clone());
            found.machine =
                answered(machine_commands::client::get(&mut self.client, provider, id).await?)?;
        }
    }

    /// Wait for a machine that is stopping. Any other is returned as it is.
    async fn stopped(&mut self, mut found: Found) -> Result<Found> {
        let started = switchy_time::instant_now();
        if found.machine.state == MachineState::Stopping {
            eprintln!("{}: stopping", found.machine.name);
        }
        while found.machine.state == MachineState::Stopping {
            ensure!(
                started.elapsed() < START_LIMIT,
                "{} is still stopping",
                found.machine.name
            );
            rt::time::sleep(POLL).await;
            let (provider, id) = (found.provider.clone(), found.machine.id.clone());
            found.machine =
                answered(machine_commands::client::get(&mut self.client, provider, id).await?)?;
        }
        Ok(found)
    }
}

struct Found {
    provider: String,
    machine: Machine,
}

impl Found {
    /// What tells this machine from every other, whatever they are called.
    fn identity(&self) -> String {
        format!("{}/{}", self.provider, self.machine.id)
    }
}

fn answered<T>(answer: Result<T, MachineError>) -> Result<T> {
    answer.map_err(|error| match error {
        MachineError::NotFound => err!("that machine no longer exists"),
        MachineError::Unsupported { reason } | MachineError::Failed { reason } => err!("{reason}"),
    })
}

/// The machine a saved host of the same name stands for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Paired {
    machine: String,
    host_key: String,
}

/// Which saved hosts are machines, kept in this plugin's storage.
struct Records<'a>(&'a NativeCommandContext);

impl Records<'_> {
    fn key(name: &str) -> Result<StorageKey> {
        format!("machine.{name}")
            .parse()
            .map_err(|_| err!("{name} cannot be a machine's name"))
    }

    async fn get(&self, name: &str) -> Result<Option<Paired>> {
        let host = TypedServiceCaller::from_command_context(self.0);
        let request = StorageGetRequest::new(Self::key(name)?);
        let stored = blocking(move || Ok(host.storage_get(&request)?)).await?;
        // A forgotten machine's record is an empty one.
        stored.value.map_or(Ok(None), |bytes| {
            serde_json::from_slice(&bytes).context("the record of paired machines is damaged")
        })
    }

    async fn set(&self, name: &str, paired: Option<&Paired>) -> Result<()> {
        let host = TypedServiceCaller::from_command_context(self.0);
        let request = StorageSetRequest::new(Self::key(name)?, serde_json::to_vec(&paired)?);
        blocking(move || Ok(host.storage_set(&request)?)).await
    }
}

/// Synchronous host calls, off the runtime's workers.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    rt::spawn_blocking_named("machine-command", work)
        .await
        .map_err(|error| err!("{error}"))?
}

/// The name a machine's host is saved under: its own, as far as saved hosts can
/// be called that. Other tools may have named the machine more freely.
fn alias(name: &str) -> String {
    name.chars()
        .map(|character| match character {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => character,
            _ => '_',
        })
        .take(64)
        .collect()
}

/// A machine made here is named as its host can be saved.
fn check_name(name: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&name.len())
            && !name.starts_with('-')
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte)),
        "a machine's name has up to 64 letters, digits, dashes and underscores"
    );
    Ok(())
}

pub async fn create(context: &NativeCommandContext) -> Result<i32> {
    let arguments = &context.arguments;
    let name = name(arguments)?;
    check_name(name)?;
    let lifetime_seconds = lifetime(arguments)?;
    let mut session = Session::connect(context).await?;
    let named = option(arguments, "--provider");
    // A copy is made where the original is.
    let (provider, original) = match option(arguments, "--copy-of") {
        Some(source) => {
            let original = session.require(source).await?;
            ensure!(
                named.is_none_or(|named| named == original.provider),
                "{source} is on {}, and a copy stays with its provider",
                original.provider
            );
            (original.provider.clone(), Some(original))
        }
        None => (session.choose(named, false)?, None),
    };
    unused(context, &mut session, name).await?;
    let copied = original.is_some();
    let copy_of = match original {
        // Until it has stopped, a copy would have its disk as it was some time before.
        Some(original) => Some(session.stopped(original).await?.machine.id),
        None => None,
    };
    let request = CreateRequest {
        name: name.to_owned(),
        copy_of,
        size: option(arguments, "--size").map(ToOwned::to_owned),
        lifetime_seconds,
    };
    let answer =
        machine_commands::client::create(&mut session.client, provider.clone(), request).await?;
    let machine = answered(answer)?;
    let found = session.wait(Found { provider, machine }).await?;
    if copied {
        // The first `open` sees to it too; this only makes it sooner.
        let reach = session.reach(&found, false).await?;
        match setup::own_identity(&reach, &found.identity()).await {
            Ok(()) | Err(SetupError::NotInstalled) => {}
            Err(error) => eprintln!(
                "{name} still has the identity of the machine it was copied from ({error}); `bmux machine open {name}` replaces it"
            ),
        }
    }
    println!("{name} is {}", status(&found.machine));
    Ok(0)
}

pub async fn add(context: &NativeCommandContext) -> Result<i32> {
    let arguments = &context.arguments;
    let address = name(arguments).context("give the computer's address")?;
    let name = option(arguments, "--name").unwrap_or_else(|| host_name(address));
    // Its host is saved under a name of its own.
    check_name(&name.replace('.', "_")).context("choose a name with --name")?;
    let mut session = Session::connect(context).await?;
    let provider = session.choose(option(arguments, "--provider"), true)?;
    unused(context, &mut session, name).await?;
    let answer = provider_commands::client::add(
        &mut session.client,
        provider,
        name.to_owned(),
        address.to_owned(),
    )
    .await?;
    println!("{name} is {}", status(&answered(answer)?));
    Ok(0)
}

/// The host in `user@host`, `ssh://user@host:port` or a plain name.
fn host_name(address: &str) -> &str {
    let rest = address.strip_prefix("ssh://").unwrap_or(address);
    let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    host.split([':', '/']).next().unwrap_or(host)
}

/// Refuse a name that a machine or somebody else's saved host has.
async fn unused(context: &NativeCommandContext, session: &mut Session, name: &str) -> Result<()> {
    ensure!(
        session.find(name).await?.is_none(),
        "there is already a machine called {name}"
    );
    let alias = alias(name);
    let ours = Records(context).get(&alias).await?;
    if let Some(saved) = session.saved_host(&alias).await? {
        ensure!(
            ours.is_some_and(|paired| paired.host_key == saved),
            "{}",
            taken(&alias)
        );
    }
    Ok(())
}

fn taken(name: &str) -> String {
    format!(
        "another saved host is called {name}; rename it with `bmux remote rename {name} NEW-NAME` or forget it with `bmux remote forget {name}`"
    )
}

pub async fn open(context: &NativeCommandContext) -> Result<i32> {
    let name = name(&context.arguments)?;
    let mut session = Session::connect(context).await?;
    let found = session.require(name).await?;
    match found.machine.state {
        MachineState::Running => {}
        MachineState::Stopped => {
            bail!("{name} is stopped; start it with `bmux machine start {name}`")
        }
        _ => bail!("{name} is {}", status(&found.machine)),
    }
    let alias = alias(name);
    let records = Records(context);
    let paired = records.get(&alias).await?;
    let saved = session.saved_host(&alias).await?;
    let ours = paired.filter(|paired| saved.as_ref() == Some(&paired.host_key));
    ensure!(saved.is_none() || ours.is_some(), "{}", taken(&alias));
    if ours.as_ref().map(|paired| &paired.machine) != Some(&found.identity()) {
        if let Some(earlier) = &ours {
            // The saved host is an earlier machine that had this name.
            session.forget_host(earlier).await?;
        }
        eprintln!("{name}: preparing bmux and pairing this computer");
        let reach = session.reach(&found, false).await?;
        let existing = session.existing(&found.provider);
        let identity = found.identity();
        // Resetting the identity would end pairings that a computer already had.
        let copied = (!existing).then_some(&*identity);
        let host_key = setup::pair(&reach, copied, device(context, &alias)?)
            .await
            .map_err(|error| explain(name, existing, &error))?;
        let paired = Paired {
            machine: found.identity(),
            host_key,
        };
        records.set(&alias, Some(&paired)).await?;
    }
    drop(session);
    attach(context, &alias).await.with_context(|| {
        format!(
            "could not attach to {name}; if bmux is not running there, `bmux machine start {name}` starts it"
        )
    })
}

fn explain(name: &str, existing: bool, error: &SetupError) -> bmux_error::Error {
    match error {
        SetupError::NotInstalled if existing => err!(
            "bmux is not installed on {name}, or not on the PATH of a login shell there; install it and open {name} again"
        ),
        SetupError::NotInstalled => err!(
            "bmux is not installed on {name}; build it there as bmux's README.md describes (`bmux machine shell {name}` opens a shell), put it on the PATH, and open {name} again. Where machines can be copied, it is simplest to do this once and create others with `--copy-of {name}`"
        ),
        error => err!("could not pair with {name}: {error}"),
    }
}

/// This computer's side of the pairing: this very bmux, on the same saved hosts.
fn device(context: &NativeCommandContext, alias: &str) -> Result<Command> {
    let program = switchy_env::current_exe().context("find this bmux")?;
    let connection = &context.connection;
    let mut command = Command::new(program);
    command
        .args(["connect", "--pair", "--json", "--name", alias])
        .env("BMUX_CONFIG_DIR", &connection.config_dir)
        .env("BMUX_DATA_DIR", &connection.data_dir)
        .env("BMUX_STATE_DIR", &connection.state_dir);
    Ok(command)
}

/// Attach as `bmux connect NAME` does. It lasts as long as the attachment.
async fn attach(context: &NativeCommandContext, alias: &str) -> Result<i32> {
    let host = TypedServiceCaller::from_command_context(context);
    let arguments = vec!["--target".to_owned(), alias.to_owned()];
    let response = blocking(move || {
        let request = CoreCliCommandRequest::new(vec!["attach".to_owned()], arguments);
        Ok(host.core_cli_command_run_path(&request)?)
    })
    .await?;
    if let Some(error) = response.error {
        bail!("{error}");
    }
    Ok(response.exit_code)
}

pub async fn list(context: &NativeCommandContext) -> Result<i32> {
    let mut session = Session::connect(context).await?;
    let ready: Vec<_> = session
        .ready()
        .map(|provider| provider.id.clone())
        .collect();
    let mut machines = Vec::new();
    for provider in ready {
        for machine in session.machines(&provider).await? {
            machines.push((provider.clone(), machine));
        }
    }
    let problems = session.problems(machines.is_empty());
    if !problems.is_empty() {
        eprintln!("{}", problems.trim_start());
    }
    if context
        .arguments
        .iter()
        .any(|argument| argument == "--json")
    {
        let machines: Vec<_> = machines
            .iter()
            .map(
                |(provider, machine)| serde_json::json!({"provider": provider, "machine": machine}),
            )
            .collect();
        println!("{}", serde_json::to_string_pretty(&machines)?);
    } else if machines.is_empty() {
        println!(
            "No machines. Create one with `bmux machine create NAME`, or add a computer you have with `bmux machine add user@host`."
        );
    } else {
        for (provider, machine) in machines {
            println!("{:<20} {provider:<10} {}", machine.name, status(&machine));
        }
    }
    Ok(0)
}

pub async fn start(context: &NativeCommandContext) -> Result<i32> {
    let name = name(&context.arguments)?;
    let lifetime = lifetime(&context.arguments)?;
    let mut session = Session::connect(context).await?;
    let mut found = session.require(name).await?;
    if found.machine.state != MachineState::Running {
        let (provider, id) = (found.provider.clone(), found.machine.id.clone());
        found.machine = answered(
            machine_commands::client::start(&mut session.client, provider, id, lifetime).await?,
        )?;
        found = session.wait(found).await?;
    }
    // A machine that has been opened is reached through its bmux, which does
    // not start with it.
    let paired = Records(context).get(&alias(name)).await?;
    if paired.is_some_and(|paired| paired.machine == found.identity()) {
        let reach = session.reach(&found, false).await?;
        setup::start_server(&reach)
            .await
            .map_err(|error| err!("could not start bmux on {name}: {error}"))?;
    }
    println!("{name} is {}", status(&found.machine));
    Ok(0)
}

pub async fn stop(context: &NativeCommandContext) -> Result<i32> {
    let name = name(&context.arguments)?;
    let mut session = Session::connect(context).await?;
    let found = session.require(name).await?;
    let answer =
        machine_commands::client::stop(&mut session.client, found.provider, found.machine.id)
            .await?;
    println!("{name} is {}", status(&answered(answer)?));
    Ok(0)
}

pub async fn extend(context: &NativeCommandContext) -> Result<i32> {
    let name = name(&context.arguments)?;
    let lifetime = lifetime(&context.arguments)?;
    let mut session = Session::connect(context).await?;
    let found = session.require(name).await?;
    let (provider, id) = (found.provider, found.machine.id);
    let answer =
        machine_commands::client::extend(&mut session.client, provider, id, lifetime).await?;
    println!("{name} is {}", status(&answered(answer)?));
    Ok(0)
}

pub async fn shell(context: &NativeCommandContext) -> Result<i32> {
    let name = name(&context.arguments)?;
    let line = r#"[ -n "$SHELL" ] || SHELL=sh; exec "$SHELL" -l"#;
    execute(context, name, true, line).await
}

pub async fn run(context: &NativeCommandContext) -> Result<i32> {
    let (name, command) = context
        .arguments
        .split_first()
        .context("give the machine's name")?;
    let command = match command.split_first() {
        Some((dashes, rest)) if dashes == "--" => rest,
        _ => command,
    };
    ensure!(!command.is_empty(), "give a command to run on {name}");
    execute(context, name, false, &setup::login(&command_line(command))).await
}

/// One argument is a command line already; several are words, which keep their
/// boundaries.
fn command_line(command: &[String]) -> String {
    match command {
        [line] => line.clone(),
        words => words
            .iter()
            .map(|word| setup::quote(word))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Run `line` on the machine with this process's input and output.
async fn execute(
    context: &NativeCommandContext,
    name: &str,
    terminal: bool,
    line: &str,
) -> Result<i32> {
    let mut session = Session::connect(context).await?;
    let found = session.require(name).await?;
    ensure!(
        found.machine.state == MachineState::Running,
        "{name} is {}",
        status(&found.machine)
    );
    let reach = session.reach(&found, terminal).await?;
    drop(session);
    let status = setup::on_machine(&reach, line)
        .status()
        .await
        .with_context(|| format!("could not run {}", reach.program))?;
    Ok(status.code().unwrap_or(1))
}

pub async fn delete(context: &NativeCommandContext) -> Result<i32> {
    let name = name(&context.arguments)?;
    let mut session = Session::connect(context).await?;
    let records = Records(context);
    let alias = alias(name);
    let paired = records.get(&alias).await?;
    let mut existing = false;
    match session.find(name).await? {
        Some(Found { provider, machine }) => {
            existing = session.existing(&provider);
            let answer =
                machine_commands::client::delete(&mut session.client, provider, machine.id).await?;
            answered(answer)?;
        }
        // Deleted elsewhere: only its saved host is left.
        None if paired.as_ref().is_some_and(|paired| {
            session.ready().any(|provider| {
                paired.machine.split_once('/').map(|(owner, _)| owner) == Some(&*provider.id)
            })
        }) => {}
        None => bail!("no machine is called {name}{}", session.problems(false)),
    }
    if let Some(paired) = paired {
        session.forget_host(&paired).await?;
        records.set(&alias, None).await?;
    }
    if existing {
        println!("{name} is no longer one of your machines; nothing on it changed");
    } else {
        println!("{name} is deleted");
    }
    Ok(0)
}

fn status(machine: &Machine) -> String {
    let mut status = match machine.state {
        MachineState::Starting => "starting",
        MachineState::Running => "running",
        MachineState::Stopping => "stopping",
        MachineState::Stopped => "stopped",
        MachineState::Failed => "failed",
    }
    .to_owned();
    if let Some(detail) = &machine.detail {
        let _ = write!(status, " ({detail})");
    }
    if let (MachineState::Running, Some(stops_at)) = (machine.state, machine.stops_at) {
        let now = switchy_time::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        let minutes = stops_at.saturating_sub(now) / 60;
        let _ = write!(status, ", stops in {}h{:02}m", minutes / 60, minutes % 60);
    }
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|&word| word.to_owned()).collect()
    }

    #[test]
    fn arguments_come_in_any_order() {
        for arguments in [
            &["work", "--hours", "8"][..],
            &["--hours", "8", "work"],
            &["--hours=8", "work"],
        ] {
            let arguments = strings(arguments);
            assert_eq!(name(&arguments).unwrap(), "work");
            assert_eq!(lifetime(&arguments).unwrap(), 8 * 3600);
        }
        assert!(name(&strings(&["--hours", "8"])).is_err());
    }

    #[test]
    fn lifetimes_are_bounded() {
        assert_eq!(lifetime(&[]).unwrap(), 7200);
        for hours in ["0", "-1", "NaN", "inf", "1e9", "soon"] {
            assert!(lifetime(&strings(&["--hours", hours])).is_err(), "{hours}");
        }
    }

    #[test]
    fn names_are_saved_host_names() {
        for name in ["work", "bmux-2", "a_b"] {
            check_name(name).unwrap();
        }
        for name in ["", "-work", "a b", "a.b", "a/b", "\u{fc}", &"a".repeat(65)] {
            assert!(check_name(name).is_err(), "{name}");
        }
    }

    #[test]
    fn an_added_computer_is_named_after_its_host() {
        for (address, host) in [
            ("studio", "studio"),
            ("me@studio.local", "studio.local"),
            ("ssh://me@studio:2222", "studio"),
        ] {
            assert_eq!(host_name(address), host);
        }
    }

    #[test]
    fn a_host_is_saved_under_a_name_it_can_have() {
        assert_eq!(alias("work_2"), "work_2");
        for name in ["v1.2", "a b", "\u{fc}x", &"a.".repeat(65)] {
            check_name(&alias(name)).unwrap();
        }
    }

    #[test]
    fn remote_commands_keep_their_word_boundaries() {
        assert_eq!(
            command_line(&strings(&["cargo", "test", "--", "a b", "it's"])),
            r"'cargo' 'test' '--' 'a b' 'it'\''s'"
        );
        assert_eq!(command_line(&strings(&["ls | wc"])), "ls | wc");
    }

    #[test]
    fn a_status_says_what_there_is_to_know() {
        let mut machine = Machine {
            id: "1".into(),
            name: "work".into(),
            state: MachineState::Failed,
            detail: Some("no capacity".into()),
            stops_at: Some(0),
            size: None,
        };
        assert_eq!(status(&machine), "failed (no capacity)");
        machine.state = MachineState::Running;
        machine.detail = None;
        assert_eq!(status(&machine), "running, stops in 0h00m");
    }
}
