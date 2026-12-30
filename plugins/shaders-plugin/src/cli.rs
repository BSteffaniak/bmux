//! `bmux shaders status|toggle|set|...`.

use std::fmt::Write as _;

use bmux_clients_plugin_api::clients_run_v1;
use bmux_plugin_sdk::author::{self, Call};
use bmux_plugin_sdk::{NativeCommandContext, PluginHostServices};
use bmux_shaders_plugin_api::shaders_late_types::{SlowAnswer, WindowLate};
use bmux_shaders_plugin_api::shaders_types::{
    Animation, AnimationMode, Entry, ParameterValue, ShaderCommand, Window,
};
use switchy_uuid::Uuid;

use crate::declaration::provides::{shaders_control_v1, shaders_late_state_v1, shaders_state_v1};

type Outcome = author::Result<i32>;

/// Options that take a value.
const WITH_VALUE: [&str; 4] = ["--client", "--fps", "--mode", "--over"];

pub struct Arguments<'a>(&'a [String]);

impl<'a> Arguments<'a> {
    fn option(&self, long: &str) -> Option<&'a str> {
        let mut arguments = self.0.iter();
        while let Some(argument) = arguments.next() {
            if argument == long {
                return arguments.next().map(String::as_str);
            }
            if let Some(value) = argument
                .strip_prefix(long)
                .and_then(|rest| rest.strip_prefix('='))
            {
                return Some(value);
            }
        }
        None
    }

    fn flag(&self, long: &str) -> bool {
        self.0.iter().any(|argument| argument == long)
    }

    fn positionals(&self) -> Vec<&'a str> {
        let mut found = Vec::new();
        let mut arguments = self.0.iter();
        while let Some(argument) = arguments.next() {
            if WITH_VALUE.contains(&argument.as_str()) {
                arguments.next();
            } else if !argument.starts_with("--") {
                found.push(argument.as_str());
            }
        }
        found
    }

    fn positional(&self, at: usize, what: &str) -> Result<&'a str, String> {
        self.positionals()
            .get(at)
            .copied()
            .ok_or_else(|| format!("{what} is missing"))
    }

    fn target(&self) -> Option<String> {
        self.option("--over").map(str::to_owned)
    }

    fn client(&self) -> Result<Option<Uuid>, String> {
        self.option("--client")
            .map(|client| {
                client
                    .parse()
                    .map_err(|_| format!("{client} is no client; see `bmux shaders status`"))
            })
            .transpose()
    }
}

/// Reads `SHADER.PARAMETER=VALUE`. A shader's name can have dots, as a path does; a
/// parameter's cannot. Without a value it goes back to what the configuration says.
fn assignment(text: &str) -> Result<(&str, ParameterValue), String> {
    let wrong = || format!("`{text}` is not SHADER.PARAMETER=VALUE");
    let (name, value) = text.split_once('=').ok_or_else(wrong)?;
    let (shader, parameter) = name.rsplit_once('.').ok_or_else(wrong)?;
    if shader.is_empty() || parameter.is_empty() {
        return Err(wrong());
    }
    let value = ParameterValue {
        name: parameter.to_owned(),
        value: (!value.is_empty()).then(|| value.to_owned()),
    };
    Ok((shader, value))
}

/// Open the Appearance panel at its effects, in the window this was typed or pressed in.
pub async fn panel(cx: &Call, context: &NativeCommandContext) -> Outcome {
    let client = Arguments(&context.arguments)
        .client()
        .map_err(author::Error::failed)?;
    let pane = context
        .invocation_source
        .is_cli()
        // simulation-safe: only a command line reads its own shell's environment
        .then(|| std::env::var("BMUX_PANE_ID").ok()?.parse().ok())
        .flatten();
    let mut host = cx
        .host()
        .cloned()
        .ok_or_else(|| author::Error::unavailable("no bmux server is reachable"))?;
    clients_run_v1::client::run(
        &mut host,
        client,
        pane,
        "bmux.theme".to_owned(),
        "pick-theme".to_owned(),
        vec!["effects".to_owned()],
    )
    .await
    .map_err(|error| author::Error::unavailable(unanswered(&error.to_string())))?
    .map_err(author::Error::failed)?;
    Ok(0)
}

/// What to say when no window could be asked. A server from before windows could be asked is said
/// to be older, as the panel itself says it.
fn unanswered(error: &str) -> String {
    // The host of a command line passes on what the server said in words.
    let older = ["no checked BPDL provider", "no provider for service"];
    if older.iter().any(|words| error.contains(words)) {
        "The bmux server is older than this window. Restart it to use this part. `bmux server \
         stop` ends it, and it starts again with bmux. Saved sessions come back."
            .to_owned()
    } else {
        error.to_owned()
    }
}

/// One command for each shader, in the order they are named.
fn assignments(texts: &[&str], target: Option<&str>) -> Result<Vec<ShaderCommand>, String> {
    let mut shaders: Vec<(&str, Vec<ParameterValue>)> = Vec::new();
    for text in texts {
        let (shader, value) = assignment(text)?;
        if let Some((_, values)) = shaders.iter_mut().find(|(name, _)| *name == shader) {
            values.push(value);
        } else {
            shaders.push((shader, vec![value]));
        }
    }
    if shaders.is_empty() {
        return Err("SHADER.PARAMETER=VALUE is missing".to_owned());
    }
    Ok(shaders
        .into_iter()
        .map(|(shader, values)| ShaderCommand::Set {
            shader: shader.to_owned(),
            target: target.map(str::to_owned),
            values,
        })
        .collect())
}

/// What a command line asks windows for.
pub fn commands(name: &str, arguments: &Arguments<'_>) -> Result<Vec<ShaderCommand>, String> {
    let shader = || arguments.positional(0, "SHADER").map(str::to_owned);
    let target = arguments.target();
    let command = match name {
        "enable" => ShaderCommand::Enable {
            shader: shader()?,
            target,
        },
        "disable" => ShaderCommand::Disable {
            shader: shader()?,
            target,
        },
        "on" => ShaderCommand::All { on: Some(true) },
        "off" => ShaderCommand::All { on: Some(false) },
        "toggle" if arguments.positionals().is_empty() => ShaderCommand::All { on: None },
        "toggle" => ShaderCommand::Toggle {
            shader: shader()?,
            target,
        },
        "set" => return assignments(&arguments.positionals(), target.as_deref()),
        "use-preset" => ShaderCommand::ShaderPreset {
            shader: shader()?,
            target,
            preset: Some(arguments.positional(1, "PRESET")?.to_owned()),
        },
        "animate" => {
            let mode = match arguments.option("--mode") {
                None => None,
                Some("static") => Some(AnimationMode::Static),
                Some("on-change") => Some(AnimationMode::OnChange),
                Some("animated") => Some(AnimationMode::Animated),
                Some(other) => return Err(format!("{other} is no way to move")),
            };
            let fps = match arguments.option("--fps") {
                None => None,
                Some(fps) => Some(fps.parse().map_err(|_| format!("{fps} is no number"))?),
            };
            if mode.is_none() && fps.is_none() {
                return Err("say --mode or --fps".to_owned());
            }
            ShaderCommand::Animate {
                shader: shader()?,
                target,
                animation: Animation {
                    mode,
                    fps,
                    ..Animation::default()
                },
            }
        }
        "preset-load" => ShaderCommand::Preset {
            name: arguments.positional(0, "NAME")?.to_owned(),
        },
        "preset-save" => ShaderCommand::SavePreset {
            name: arguments.positional(0, "NAME")?.to_owned(),
        },
        "preset-next" => ShaderCommand::NextPreset,
        "reset" => ShaderCommand::Reset,
        other => return Err(format!("there is no command {other}")),
    };
    Ok(vec![command])
}

fn failed(error: String) -> author::Error {
    author::Error::failed(error)
}

pub async fn change(cx: &Call, context: &NativeCommandContext, name: &str) -> Outcome {
    let host: PluginHostServices = cx.require_host("shaders")?.clone();
    let arguments = Arguments(&context.arguments);
    let client = arguments.client().map_err(failed)?;
    let control = shaders_control_v1::v1::Client::remote(host);
    for command in commands(name, &arguments).map_err(failed)? {
        control.run(client, command).await?.map_err(failed)?;
    }
    Ok(0)
}

async fn windows(cx: &Call, arguments: &Arguments<'_>) -> author::Result<Vec<Window>> {
    let host = cx.require_host("shaders")?.clone();
    let client = arguments.client().map_err(failed)?;
    let mut windows = shaders_state_v1::v1::Client::remote(host).windows().await?;
    windows.retain(|window| client.is_none_or(|client| window.client == client));
    Ok(windows)
}

pub async fn status(cx: &Call, context: &NativeCommandContext) -> Outcome {
    let arguments = Arguments(&context.arguments);
    let windows = windows(cx, &arguments).await?;
    if arguments.flag("--json") {
        let json =
            serde_json::to_string_pretty(&windows).map_err(|error| failed(error.to_string()))?;
        println!("{json}");
    } else {
        // A server from before there were questions has none.
        let late = shaders_late_state_v1::v1::Client::remote(cx.require_host("shaders")?.clone());
        let late = late.windows().await.unwrap_or_default();
        print!("{}", status_text(&windows, &late));
    }
    Ok(0)
}

pub async fn preset_list(cx: &Call, context: &NativeCommandContext) -> Outcome {
    let windows = windows(cx, &Arguments(&context.arguments)).await?;
    print!("{}", presets_text(&windows));
    Ok(0)
}

fn presets_text(windows: &[Window]) -> String {
    let mut text = String::new();
    for window in windows {
        if windows.len() > 1 {
            let _ = writeln!(text, "{}:", window.client);
        }
        for preset in &window.report.presets {
            let mark = if window.report.preset.as_ref() == Some(preset) {
                "* "
            } else {
                "  "
            };
            let _ = writeln!(text, "{mark}{preset}");
        }
    }
    text
}

fn milliseconds(entry: &Entry) -> Option<f64> {
    (!entry.passes.is_empty()).then(|| {
        let us: u32 = entry.passes.iter().map(|pass| pass.gpu_us).sum();
        f64::from(us) / 1_000.0
    })
}

fn status_text(windows: &[Window], late: &[WindowLate]) -> String {
    let mut text = String::new();
    if windows.is_empty() {
        text.push_str("No window that draws shaders is attached.\n");
    }
    for window in windows {
        let report = &window.report;
        let _ = writeln!(text, "{}  {}", window.client, report.adapter);
        if !report.on {
            text.push_str("  shaders are off\n");
        }
        if let Some(problem) = &report.settings_problem {
            let _ = writeln!(text, "  ! the settings in the file are not used: {problem}");
        }
        if let Some(preset) = &report.preset {
            let _ = writeln!(text, "  preset {preset}");
        }
        if report.entries.is_empty() {
            text.push_str("  no shaders\n");
        }
        for entry in &report.entries {
            let state = match (entry.active, entry.enabled) {
                (true, _) if entry.moving => "moving",
                (true, _) => "still",
                (false, true) => "not drawn",
                (false, false) => "off",
            };
            let _ = write!(text, "  {}  {state}", entry.key);
            if let Some(preset) = &entry.preset {
                let _ = write!(text, ", {preset}");
            }
            if let Some(ms) = milliseconds(entry) {
                let _ = write!(text, ", {ms:.2} ms");
            }
            let answers = late
                .iter()
                .filter(|one| one.client == window.client)
                .flat_map(|one| &one.late.answers);
            for given in answers.filter(|given| given.key == entry.key) {
                text.push_str(match given.answer {
                    SlowAnswer::Ask => "",
                    SlowAnswer::Lighter => ", made lighter",
                    SlowAnswer::Keep => ", kept though slow",
                    SlowAnswer::Off => ", for being slow",
                });
            }
            let _ = writeln!(text, " ({})", entry.origin);
            if entry.passes.len() > 1 {
                for pass in &entry.passes {
                    let ms = f64::from(pass.gpu_us) / 1_000.0;
                    let _ = writeln!(text, "    {ms:>6.2} ms  {}", pass.name);
                }
            }
            for problem in &entry.problems {
                let _ = writeln!(text, "    ! {problem}");
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use bmux_shaders_plugin_api::shaders_late_types::{Late, LookAnswer};
    use bmux_shaders_plugin_api::shaders_types::{PassCost, Report};

    use super::*;

    fn parse(name: &str, line: &str) -> Result<Vec<ShaderCommand>, String> {
        let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        commands(name, &Arguments(&words))
    }

    #[test]
    fn an_older_server_is_said_to_be_older() {
        let said = unanswered("denied: no checked BPDL provider registered for service route");
        assert!(said.starts_with("The bmux server is older than this window."));
        assert!(!said.contains("BPDL"));
        assert_eq!(unanswered("connection reset"), "connection reset");
    }

    #[test]
    fn command_lines_say_what_is_wanted() {
        assert_eq!(
            parse("toggle", "crt --over pane:logs"),
            Ok(vec![ShaderCommand::Toggle {
                shader: "crt".into(),
                target: Some("pane:logs".into()),
            }])
        );
        assert_eq!(
            parse("toggle", "--client x"),
            Ok(vec![ShaderCommand::All { on: None }])
        );
        assert_eq!(
            parse("set", "crt.bloom=-0.5 ~/my.glsl.speed=2 crt.tint="),
            Ok(vec![
                ShaderCommand::Set {
                    shader: "crt".into(),
                    target: None,
                    values: vec![
                        ParameterValue {
                            name: "bloom".into(),
                            value: Some("-0.5".into()),
                        },
                        ParameterValue {
                            name: "tint".into(),
                            value: None,
                        },
                    ],
                },
                ShaderCommand::Set {
                    shader: "~/my.glsl".into(),
                    target: None,
                    values: vec![ParameterValue {
                        name: "speed".into(),
                        value: Some("2".into()),
                    }],
                },
            ])
        );
        for (name, wrong) in [
            ("set", ""),
            ("set", "crt=1"),
            ("set", "crt.bloom"),
            ("enable", ""),
            ("use-preset", "crt"),
            ("onn", ""),
            ("animate", "crt"),
            ("animate", "crt --fps fast"),
        ] {
            assert!(parse(name, wrong).is_err(), "{name} {wrong}");
        }
    }

    #[test]
    fn status_says_what_is_drawn_and_why_not() {
        assert!(status_text(&[], &[]).contains("No window"));
        let entry = Entry {
            key: "crt@window".into(),
            enabled: true,
            active: true,
            moving: true,
            origin: "configuration".into(),
            preset: Some("amber".into()),
            passes: vec![
                PassCost {
                    name: "bloom".into(),
                    gpu_us: 250,
                },
                PassCost {
                    name: "tube".into(),
                    gpu_us: 1_000,
                },
            ],
            ..Entry::default()
        };
        let broken = Entry {
            key: "mine@window".into(),
            enabled: true,
            origin: "command".into(),
            problems: vec!["mine.glsl:3:7: unknown name".into()],
            ..Entry::default()
        };
        let window = Window {
            client: Uuid::nil(),
            report: Report {
                on: true,
                adapter: "llvmpipe".into(),
                entries: vec![entry, broken],
                ..Report::default()
            },
        };
        let late = [WindowLate {
            client: Uuid::nil(),
            late: Late {
                answers: vec![LookAnswer {
                    key: "crt@window".into(),
                    answer: SlowAnswer::Lighter,
                }],
                ..Late::default()
            },
        }];
        assert_eq!(
            status_text(&[window], &late),
            "00000000-0000-0000-0000-000000000000  llvmpipe\n  \
             crt@window  moving, amber, 1.25 ms, made lighter (configuration)\n    \
             \x20 0.25 ms  bloom\n    \
             \x20 1.00 ms  tube\n  \
             mine@window  not drawn (command)\n    \
             ! mine.glsl:3:7: unknown name\n"
        );
    }
}
