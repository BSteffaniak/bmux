//! From the command line to the open window.
use std::path::PathBuf;
use std::process::ExitCode;

use bmux_cli_args::Parser as _;
use bmux_error::{Context as _, Result};
use bterm_native_platform::WindowOptions;

use super::arguments::{Arguments, ConfigurationCommand, request_runtime};
use super::input_backlog::InputBacklog;
use super::startup::{self, AttachThread, StartupPhase};
use super::worker::BmuxWorker;
use super::{Application, AttachWorker};
use crate::startup_timing;
use crate::window_shaders::WindowShaders;

/// Resolve intent, then run the real native host on this process's main thread while
/// another connects through the verified startup boundary.
///
/// # Errors
/// Selection, compatibility, attach, and graphics failures remain visible.
pub fn run() -> Result<ExitCode> {
    startup_timing::begin();
    let arguments = Arguments::parse();
    if let Some(ConfigurationCommand::Shaders { command }) = &arguments.command {
        return crate::shaders_cli::run(command);
    }
    open(arguments).map(|()| ExitCode::SUCCESS)
}

fn open(arguments: Arguments) -> Result<()> {
    let (configuration, sandbox, slot) = arguments.capture_configuration()?;
    if arguments.command.is_none()
        && let Some(context) = &sandbox
    {
        let current: std::collections::BTreeMap<_, _> = std::env::vars_os().collect();
        if current != context.environment.0 {
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command.args(std::env::args_os().skip(1));
            command.env_clear().envs(context.environment.0.iter());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt as _;
                return Err(command.exec()).context("enter selected sandbox environment");
            }
            #[cfg(not(unix))]
            {
                let status = command
                    .status()
                    .context("enter selected sandbox environment")?;
                bmux_error::ensure!(status.success(), "sandbox application exited: {status}");
                return Ok(());
            }
        }
    }
    #[cfg(target_os = "linux")]
    if arguments.command.is_none() {
        crate::desktop::prepare(arguments.desktop_session.as_deref(), sandbox.is_some())?;
    }
    start(arguments, configuration, sandbox, slot)
}

/// Do what the arguments ask for: report the configuration, connect once, or open the window.
fn start(
    arguments: Arguments,
    configuration: crate::configuration::ResolvedConfiguration,
    sandbox: Option<bmux_cli::application_execution::ValidatedExecutionContext>,
    slot: Option<bmux_cli::application_execution::ValidatedSlotContext>,
) -> Result<()> {
    let request = request_runtime(&arguments, &configuration, sandbox.as_ref(), slot.as_ref())?;
    if matches!(arguments.command, Some(ConfigurationCommand::Config { .. })) {
        let selection = request.resolve(&configuration)?;
        let roots = selection.roots();
        let mut output = configuration.effective_json();
        output["execution"] = serde_json::json!({
            "mode": if sandbox.is_some() { "sandbox-attach" } else if arguments.slot.is_some() { "slot-attach" } else if arguments.runtime_root.is_some() { "external" } else if arguments.standard_runtime(&configuration).is_some() { "standard" } else { "managed" },
            "config_dir": roots.config_dir,
            "runtime_dir": roots.runtime_dir,
            "data_dir": roots.data_dir,
            "state_dir": roots.state_dir,
            "sandbox_id": sandbox.as_ref().map(|context| &context.sandbox_id),
            "managed_identity": selection.managed_identity(),
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(());
    }
    if matches!(
        arguments.command,
        Some(ConfigurationCommand::ManagedConnect)
    ) {
        bmux_error::ensure!(
            sandbox.is_none() && slot.is_none(),
            "managed-connect requires managed runtime selection"
        );
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let selection = request.resolve(&configuration)?;
        let report = runtime.block_on(crate::headless::run(&selection, &configuration))?;
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    let gpu = window_gpu(&configuration.bmux);
    // SAFETY: only reading the configuration came before, and none of it left a thread running.
    unsafe { bterm_native_renderer::drivers::leave_out(&gpu.excluded_vendors()) };
    let event_loop = bterm_native_platform::NativeEventLoop::prepare()
        .context("connect native desktop before companion startup")?;
    let native = configuration.native.clone();
    let size_file = native
        .window
        .remember_size
        .then(|| crate::window_size::path(&configuration.inputs.paths.state_dir));
    let options = window_options(
        &native,
        size_file.as_deref().and_then(crate::window_size::load),
    );
    let shared_zoom = crate::shared_zoom::path(&configuration.inputs.paths.state_dir);
    let last_shaders = crate::window_shaders::last_path(&configuration.inputs.paths.state_dir);
    let palette = crate::configuration::terminal_palette(&configuration.bmux, &native.cursor);
    let pipeline_cache = configuration.inputs.paths.cache_dir.join("pipelines");
    let shaders = configuration.inputs.shaders_dir();
    // A sandbox keeps the settings it was started with.
    let settings = (sandbox.is_none())
        .then(|| crate::window_shaders::Settings::of(&configuration))
        .flatten();
    let shader_catalog = configuration.shader_catalog(request.data_dir());
    let preference_target = request.preference_target(&configuration)?;
    let preferences = crate::zoom_preferences::PreferenceStore::for_configuration(
        &configuration,
        &preference_target,
    )?;
    let managed = request.is_managed();
    // The window opens while this goes on, and shows how far it is.
    let captured = configuration.clone();
    let memory = bmux_start_sessions::StartMemory::path(&configuration.inputs.paths.state_dir);
    let seen_before = memory.exists();
    let new_window = arguments.another_window();
    // Whoever says what to open is not asked.
    let named = arguments.session.is_some()
        || !matches!(
            request,
            crate::runtime_selection::RuntimeRequest::Managed { .. }
        );
    let (start_link, start) = (!named)
        .then(|| super::start::link(memory, arguments.start_screen))
        .unzip();
    let connecting = AttachThread::start(move |status| {
        if let Some(start) = start {
            return start.connect(&request, &captured, status);
        }
        let selection = request.resolve(&captured)?;
        startup_timing::mark("companion_verified");
        status.enter(StartupPhase::Connecting);
        // Keep the executor that owns the client's transport tasks.
        let runtime = switchy_async::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .context("create companion connection executor")?;
        let (client, preparation) = runtime.block_on(
            crate::runtime_launch::prepare_native_configured(&selection, &captured),
        )?;
        startup_timing::mark("companion_connected");
        Ok(startup::Connected {
            connection: startup::PreparedConnection { client, runtime },
            preparation,
            selection,
            target: None,
        })
    })?;
    run_window_prepared(
        event_loop,
        BmuxWorker {
            view_binding: arguments.view_binding,
            pane_zoom: Some(crate::pane_zoom::session::PaneZoomSession::new(
                native.zoom.clone(),
                Some(preferences.clone()),
            )?),
            connecting: Some(connecting),
            start: start_link,
            managed,
            config: Some(configuration.bmux.clone()),
            configuration: Some(configuration),
            native_reload: Default::default(),
            frozen_configuration: sandbox.is_some(),
            target: arguments.session.unwrap_or_default(),
            handle: None,
            positioned_sizing: Default::default(),
            committed_geometry: None,
            last_geometry: None,
            pointer: None,
            pointer_left: false,
            held: Vec::new(),
            scroll_remainder: [0.0; 2],
            modifiers: bmux_frontend_runtime::input::Modifiers::default(),
            delivered: None,
            backlog: InputBacklog::default(),
            alerts: crate::alerts::AlertInbox::default(),
            title: crate::window_title::TitleSlot::default(),
            glass: bmux_shader_control::Glass::default(),
            shaders: None,
            pictures: std::sync::Arc::new(std::sync::Mutex::new(
                bterm_native_renderer::PICTURE_CAPABILITIES,
            )),
        },
        options,
        native,
        preferences,
        Files {
            size: size_file,
            shared_zoom,
        },
        Drawing {
            seen_before,
            new_window,
            palette,
            gpu,
            pipeline_cache,
            shaders,
            shader_catalog,
            settings,
            last_shaders,
        },
    )
}

/// Start this program once more with `arguments`, for another window.
pub(super) fn open_window(arguments: Vec<std::ffi::OsString>) {
    let opened = std::env::current_exe().and_then(|program| {
        // Waited for, so that it never lingers as a zombie once it is closed.
        std::thread::Builder::new()
            .name("bterm-new-window".into())
            .spawn(move || {
                let mut command = std::process::Command::new(program);
                bterm_native_renderer::drivers::own_environment(&mut command);
                let status = command
                    .args(arguments)
                    .stdin(std::process::Stdio::null())
                    .status();
                if let Err(error) = status {
                    eprintln!("bterm: cannot open another window: {error}");
                }
            })
    });
    if let Err(error) = opened {
        eprintln!("bterm: cannot open another window: {error}");
    }
}

/// Which GPU `[rendering]`, `[rendering.bterm]` and the environment choose for the window.
pub fn window_gpu(config: &bmux_config::BmuxConfig) -> bmux_render_policy::AdapterRequest {
    use bmux_render_policy::{Consumer, gpu_request};
    let settings = config.rendering.settings(Consumer::Bterm);
    for invalid in &settings.invalid {
        eprintln!("bterm: {invalid}");
    }
    gpu_request(Consumer::Bterm, &settings).unwrap_or_default()
}

/// The native window's creation options from `[bterm.window]` and `[bterm.keyboard]`, opening
/// at the `remembered` size when there is one.
fn window_options(
    native: &crate::configuration::NativeConfiguration,
    remembered: Option<crate::window_size::RememberedSize>,
) -> WindowOptions {
    let window = &native.window;
    let (width, height) = remembered.map_or((window.width, window.height), |size| {
        (size.width, size.height)
    });
    WindowOptions {
        decorations: window.decorations,
        initial_size: bterm_native_platform::LogicalSize { width, height },
        app_id: window.app_id.clone(),
        maximized: window.maximized,
        fullscreen: window.fullscreen,
        option_as_alt: native.keyboard.option_as_alt.platform(),
        ..WindowOptions::default()
    }
}

/// What windows leave for each other in the state directory.
struct Files {
    /// Where the window's size is remembered, when it is.
    size: Option<PathBuf>,
    /// The text size asked for in every window.
    shared_zoom: PathBuf,
}

/// How the window is drawn, as its configuration has it.
struct Drawing {
    /// Whether somebody saw the start screen arrive before.
    seen_before: bool,
    /// What another window is started with.
    new_window: Option<Vec<std::ffi::OsString>>,
    palette: bterm_native_renderer::TerminalPalette,
    gpu: bmux_render_policy::AdapterRequest,
    pipeline_cache: PathBuf,
    /// The user's own shaders.
    shaders: PathBuf,
    /// All there are, those of plugins included.
    shader_catalog: bmux_render_shaders::Catalog,
    /// The shaders' settings, while the window is open.
    settings: Option<crate::window_shaders::Settings>,
    /// Where the shaders of the last window are kept.
    last_shaders: PathBuf,
}

fn run_window_prepared(
    event_loop: bterm_native_platform::NativeEventLoop,
    worker: impl AttachWorker,
    options: WindowOptions,
    native: crate::configuration::NativeConfiguration,
    preferences: crate::zoom_preferences::PreferenceStore,
    files: Files,
    drawing: Drawing,
) -> Result<()> {
    let shaders = native.shaders.clone();
    let mut application = Application::configured(worker, native, Some(preferences))?;
    application.size_file = files.size;
    application.shared_zoom = Some(crate::shared_zoom::SharedZoom::new(files.shared_zoom));
    application.start_seen_before = drawing.seen_before;
    application.new_window = drawing.new_window;
    application.palette = drawing.palette;
    application.gpu = drawing.gpu;
    application.pipeline_cache = Some(drawing.pipeline_cache);
    application.shaders =
        WindowShaders::new(shaders, Some(drawing.shaders), drawing.shader_catalog);
    application.shaders.remember(drawing.last_shaders);
    application.shaders.follow(drawing.settings);
    event_loop
        .run(options, application)
        .context("run native window")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The window opens at the remembered size when there is one, else the configured one,
    /// with the configured identity and states.
    #[test]
    fn window_options_follow_configuration_and_the_remembered_size() {
        let mut native = crate::configuration::NativeConfiguration::default();
        native.window.width = 1200.0;
        native.window.height = 700.0;
        native.window.app_id = "bterm-work".into();
        native.window.maximized = true;
        native.keyboard.option_as_alt = crate::configuration::OptionAsAlt::Left;
        let options = window_options(&native, None);
        assert_eq!(
            (options.initial_size.width, options.initial_size.height),
            (1200.0, 700.0)
        );
        assert_eq!(options.app_id, "bterm-work");
        assert!(options.maximized && !options.fullscreen);
        assert_eq!(
            options.option_as_alt,
            bterm_native_platform::input::OptionAsAlt::Left
        );
        let remembered = window_options(
            &native,
            Some(crate::window_size::RememberedSize {
                width: 800.5,
                height: 600.0,
            }),
        );
        assert_eq!(
            (
                remembered.initial_size.width,
                remembered.initial_size.height
            ),
            (800.5, 600.0)
        );
    }
}
