//! The windows that draw shaders, and the commands they have not carried out yet.

use std::collections::{BTreeMap, VecDeque};

use bmux_shaders_plugin_api::shaders_types::{Numbered, Orders, Report, ShaderCommand, Window};
use bmux_shaders_plugin_api::shaders_watch_v1::Look;
use switchy_uuid::Uuid;

use crate::notices::Problem;

/// A window with so many commands waiting does not answer.
const MOST_WAITING: usize = 256;

#[derive(Debug, Default)]
struct Registered {
    report: Report,
    /// The last command it carried out.
    done: u64,
    waiting: VecDeque<Numbered>,
    /// Failures nobody asked about yet.
    failed: VecDeque<(u64, String)>,
    /// How often it was asked for its looks, and said them.
    asked: u64,
    offered: u64,
    looks: Vec<Look>,
}

/// A command given to one window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    pub client: Uuid,
    pub sequence: u64,
}

#[derive(Debug)]
pub struct Registry {
    epoch: u64,
    /// Of the last command.
    sequence: u64,
    windows: BTreeMap<Uuid, Registered>,
}

impl Registry {
    /// `epoch` differs from that of any registry before.
    #[must_use]
    pub const fn new(epoch: u64) -> Self {
        Self {
            epoch,
            sequence: 0,
            windows: BTreeMap::new(),
        }
    }

    /// Takes what a window says, which knew the commands of `epoch`.
    pub fn report(&mut self, client: Uuid, epoch: u64, mut report: Report) -> Orders {
        let window = self.windows.entry(client).or_default();
        // Numbers of another epoch mean nothing here.
        if epoch == self.epoch {
            window.done = window.done.max(report.done);
            window.waiting.retain(|one| one.sequence > window.done);
            for failure in std::mem::take(&mut report.failed) {
                window.failed.push_back((failure.sequence, failure.error));
            }
            while window.failed.len() > MOST_WAITING {
                window.failed.pop_front();
            }
        }
        window.report = report;
        Self::orders(self.epoch, window)
    }

    /// What `report` says is wrong that this window did not say last time.
    #[must_use]
    pub fn new_problems(&self, client: Uuid, report: &Report) -> Vec<Problem> {
        let before = self.windows.get(&client).map(|window| &window.report);
        let known = |key: &str, text: &String| {
            let entries = before.into_iter().flat_map(|before| &before.entries);
            entries
                .filter(|entry| entry.key == key)
                .any(|entry| entry.problems.contains(text))
        };
        let told = before.and_then(|before| before.settings_problem.as_ref());
        let settings = report.settings_problem.as_ref();
        let settings = settings
            .filter(|problem| told != Some(problem))
            .map(|text| Problem {
                shader: "settings".into(),
                text: text.clone(),
            });
        let entries = report.entries.iter().filter(|entry| entry.enabled);
        entries
            .flat_map(|entry| entry.problems.iter().map(move |text| (entry, text)))
            .filter(|(entry, text)| !known(&entry.key, text))
            .map(|(entry, text)| Problem {
                shader: entry.shader.clone(),
                text: text.clone(),
            })
            .chain(settings)
            .collect()
    }

    fn orders(epoch: u64, window: &Registered) -> Orders {
        Orders {
            epoch,
            commands: window.waiting.iter().cloned().collect(),
        }
    }

    /// Forgets the windows that `is_gone`, and says which.
    pub fn retire(&mut self, is_gone: impl Fn(Uuid) -> bool) -> Vec<Uuid> {
        let gone: Vec<Uuid> = self
            .windows
            .keys()
            .copied()
            .filter(|client| is_gone(*client))
            .collect();
        for client in &gone {
            self.windows.remove(client);
        }
        gone
    }

    #[must_use]
    pub fn windows(&self) -> Vec<Window> {
        self.windows
            .iter()
            .map(|(client, window)| Window {
                client: *client,
                report: window.report.clone(),
            })
            .collect()
    }

    #[must_use]
    pub fn report_of(&self, client: Uuid) -> Option<&Report> {
        self.windows.get(&client).map(|window| &window.report)
    }

    /// Asks a window for its looks. Returns how often that was done, or nothing for a client
    /// that draws no shaders.
    pub fn ask_for_looks(&mut self, client: Uuid) -> Option<u64> {
        let window = self.windows.get_mut(&client)?;
        window.asked += 1;
        Some(window.asked)
    }

    /// Takes the looks a window can draw: the answer to everything it was asked so far.
    pub fn offer(&mut self, client: Uuid, looks: Vec<Look>) {
        if let Some(window) = self.windows.get_mut(&client) {
            window.offered = window.asked;
            window.looks = looks;
        }
    }

    /// The looks of a window, once it answered the question `asked`.
    #[must_use]
    pub fn looks(&self, client: Uuid, asked: u64) -> Option<Vec<Look>> {
        self.windows.get(&client).map_or_else(
            || Some(Vec::new()),
            |window| (window.offered >= asked).then(|| window.looks.clone()),
        )
    }

    /// Has the window of `client`, or every window, carry out `command`. Returns what each
    /// has to be sent.
    ///
    /// # Errors
    ///
    /// There is no such window, or it does not answer.
    pub fn order(
        &mut self,
        client: Option<Uuid>,
        command: &ShaderCommand,
    ) -> Result<Vec<(Ticket, Orders)>, String> {
        let clients: Vec<Uuid> = match client {
            Some(client) if self.windows.contains_key(&client) => vec![client],
            Some(client) => return Err(format!("{client} is no window that draws shaders")),
            None if self.windows.is_empty() => {
                return Err("no window that draws shaders is attached; bterm is one".to_owned());
            }
            None => self.windows.keys().copied().collect(),
        };
        let mut sent = Vec::new();
        let mut stuck = 0;
        for client in &clients {
            let Some(window) = self.windows.get_mut(client) else {
                continue;
            };
            let command = join(&mut window.waiting, command);
            if window.waiting.len() >= MOST_WAITING {
                stuck += 1;
                continue;
            }
            self.sequence += 1;
            window.waiting.push_back(Numbered {
                sequence: self.sequence,
                command,
            });
            let ticket = Ticket {
                client: *client,
                sequence: self.sequence,
            };
            sent.push((ticket, Self::orders(self.epoch, window)));
        }
        if sent.is_empty() && stuck > 0 {
            return Err("the window does not answer".to_owned());
        }
        Ok(sent)
    }

    /// What became of a command: `None` while it waits, else what went wrong. A window that
    /// is gone carries nothing out.
    pub fn outcome(&mut self, ticket: Ticket) -> Option<Result<(), String>> {
        let Some(window) = self.windows.get_mut(&ticket.client) else {
            return Some(Err("the window was closed".to_owned()));
        };
        if window.done < ticket.sequence {
            return None;
        }
        let failure = window
            .failed
            .iter()
            .position(|(sequence, _)| *sequence == ticket.sequence)
            .and_then(|at| window.failed.remove(at));
        Some(failure.map_or(Ok(()), |(_, error)| Err(error)))
    }
}

/// Joins `command` with the last one waiting if both set values of the same shader, taking
/// that one's place: a slider being dragged leaves one command, not hundreds.
fn join(waiting: &mut VecDeque<Numbered>, command: &ShaderCommand) -> ShaderCommand {
    let ShaderCommand::Set {
        shader,
        target,
        values,
    } = command
    else {
        return command.clone();
    };
    let Some(Numbered {
        command:
            ShaderCommand::Set {
                shader: last_shader,
                target: last_target,
                values: last_values,
            },
        ..
    }) = waiting.back()
    else {
        return command.clone();
    };
    if last_shader != shader || last_target != target {
        return command.clone();
    }
    let mut joined: Vec<_> = last_values
        .iter()
        .filter(|old| !values.iter().any(|new| new.name == old.name))
        .cloned()
        .collect();
    joined.extend(values.iter().cloned());
    waiting.pop_back();
    ShaderCommand::Set {
        shader: shader.clone(),
        target: target.clone(),
        values: joined,
    }
}

#[cfg(test)]
mod tests {
    use bmux_shaders_plugin_api::shaders_types::{Entry, Failure, ParameterValue};

    use super::*;

    const A: Uuid = Uuid::from_u128(1);
    const B: Uuid = Uuid::from_u128(2);

    fn set(name: &str, value: &str) -> ShaderCommand {
        ShaderCommand::Set {
            shader: "crt".into(),
            target: None,
            values: vec![ParameterValue {
                name: name.into(),
                value: Some(value.into()),
            }],
        }
    }

    fn done(done: u64) -> Report {
        Report {
            done,
            ..Report::default()
        }
    }

    #[test]
    fn a_problem_is_new_once() {
        let mut registry = Registry::new(7);
        let broken = |problems: &[&str]| Report {
            entries: vec![Entry {
                key: "crt".into(),
                shader: "crt".into(),
                enabled: true,
                problems: problems.iter().map(ToString::to_string).collect(),
                ..Entry::default()
            }],
            ..Report::default()
        };
        assert_eq!(registry.new_problems(A, &broken(&["one"])).len(), 1);
        registry.report(A, 7, broken(&["one"]));
        assert_eq!(registry.new_problems(A, &broken(&["one"])), []);
        let new = registry.new_problems(A, &broken(&["one", "two"]));
        assert_eq!(new[0].text, "two");
        registry.report(A, 7, broken(&[]));
        assert_eq!(
            registry.new_problems(A, &broken(&["one"])).len(),
            1,
            "again"
        );
        let settings = Report {
            settings_problem: Some("line 3".into()),
            ..Report::default()
        };
        assert_eq!(registry.new_problems(A, &settings)[0].text, "line 3");
        registry.report(A, 7, settings.clone());
        assert_eq!(registry.new_problems(A, &settings), []);
    }

    #[test]
    fn a_command_waits_until_its_window_carried_it_out() {
        let mut registry = Registry::new(7);
        assert!(registry.order(None, &ShaderCommand::NextPreset).is_err());
        assert_eq!(registry.report(A, 0, done(99)).commands, []);
        registry.report(B, 0, done(0));
        let sent = registry.order(None, &ShaderCommand::NextPreset).unwrap();
        assert_eq!(sent.len(), 2);
        let ticket = sent[0].0;
        assert_eq!(registry.outcome(ticket), None);
        // It has not heard of this epoch: the command is given again.
        assert_eq!(registry.report(A, 0, done(99)).commands.len(), 1);
        assert_eq!(registry.outcome(ticket), None);
        let mut report = done(ticket.sequence);
        report.failed.push(Failure {
            sequence: ticket.sequence,
            error: "no".into(),
        });
        assert_eq!(registry.report(A, 7, report).commands, []);
        assert_eq!(registry.outcome(ticket), Some(Err("no".into())));
        assert_eq!(registry.outcome(ticket), Some(Ok(())), "told once");
        assert_eq!(registry.outcome(sent[1].0), None);
        assert_eq!(registry.retire(|client| client == B), [B]);
        assert!(registry.outcome(sent[1].0).unwrap().is_err());
        assert_eq!(registry.windows().len(), 1);
        assert!(registry.order(Some(B), &ShaderCommand::Reset).is_err());
    }

    #[test]
    fn a_dragged_slider_leaves_one_command() {
        let mut registry = Registry::new(1);
        registry.report(A, 1, done(0));
        let mut last = None;
        for step in 0..1_000 {
            last = registry
                .order(None, &set("curvature", &step.to_string()))
                .unwrap()
                .pop();
        }
        registry.order(None, &set("bloom", "1")).unwrap();
        let orders = registry.report(A, 1, done(0));
        assert_eq!(orders.commands.len(), 1);
        let ShaderCommand::Set { values, .. } = &orders.commands[0].command else {
            panic!("{orders:?}");
        };
        let values: Vec<_> = values
            .iter()
            .map(|one| (one.name.as_str(), one.value.as_deref().unwrap()))
            .collect();
        assert_eq!(values, [("curvature", "999"), ("bloom", "1")]);
        // Carrying out the joined command carries out all of them.
        registry.report(A, 1, done(orders.commands[0].sequence));
        assert_eq!(registry.outcome(last.unwrap().0), Some(Ok(())));
        // Others keep their order.
        for command in [set("a", "1"), ShaderCommand::Reset, set("a", "2")] {
            registry.order(None, &command).unwrap();
        }
        assert_eq!(registry.report(A, 1, done(0)).commands.len(), 3);
    }

    #[test]
    fn a_window_that_does_not_answer_is_given_no_more() {
        let mut registry = Registry::new(1);
        registry.report(A, 1, done(0));
        for _ in 0..MOST_WAITING {
            registry.order(None, &ShaderCommand::NextPreset).unwrap();
        }
        assert!(registry.order(None, &ShaderCommand::NextPreset).is_err());
    }

    #[test]
    fn looks_are_those_said_after_they_were_asked_for() {
        let mut registry = Registry::new(1);
        assert_eq!(registry.ask_for_looks(A), None);
        registry.report(A, 1, Report::default());
        let asked = registry.ask_for_looks(A).unwrap();
        assert_eq!(registry.looks(A, asked), None);
        let looks = vec![Look {
            shader: "crt".into(),
            preset: Some("amber".into()),
            about: String::new(),
            targets: vec!["window".into()],
            moving: true,
            tint: "#ffb000".into(),
        }];
        registry.offer(A, looks.clone());
        assert_eq!(registry.looks(A, asked), Some(looks));
        let again = registry.ask_for_looks(A).unwrap();
        assert_eq!(registry.looks(A, again), None);
        // One that is gone never answers.
        registry.retire(|_| true);
        assert_eq!(registry.looks(A, again), Some(Vec::new()));
    }
}
