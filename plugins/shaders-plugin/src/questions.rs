//! Asks the person at a window what to do with a shader that is slow or broke there. Nothing
//! changes until they choose.

use std::collections::BTreeMap;

use bmux_plugin_sdk::author::{self, Activation, Subscription};
use bmux_plugin_sdk::definition::PluginHostServices;
use bmux_shaders_plugin_api::shaders_late_types::{Question, SlowAnswer};
use bmux_shaders_plugin_api::shaders_types::ShaderCommand;
use bmux_tab_bar_plugin_api::question_answers::{self, QuestionAnswer};
use bmux_tab_bar_plugin_api::questions;
use bmux_tab_bar_plugin_api::questions_list::Choice;
use bmux_tab_bar_plugin_api::status_items_list::Severity;
use switchy_async::sync::mpsc;
use switchy_uuid::Uuid;

const OWNER: &str = "bmux.shaders";

/// A window's question, or that it has none any more.
type News = (Uuid, Option<Question>);

/// What was asked, by its id.
type Open = BTreeMap<Uuid, (Uuid, Question)>;

/// Shows questions, or nothing where there is no tab bar.
#[derive(Default)]
pub struct Questions(Option<mpsc::UnboundedSender<News>>);

/// The name people know a look by.
fn name(question: &Question) -> String {
    question.preset.as_ref().map_or_else(
        || question.shader.clone(),
        |preset| format!("{} {preset}", question.shader),
    )
}

#[derive(Debug, PartialEq, Eq)]
pub struct Notice {
    title: String,
    body: String,
    choices: Vec<Choice>,
}

/// The words of a question.
fn notice(question: &Question) -> Notice {
    let choice = |id: &str, label: &str| Choice {
        id: id.into(),
        label: label.into(),
    };
    let look = name(question);
    if question.crashed {
        return Notice {
            title: format!("The graphics driver failed over {look}"),
            body: "It is not drawn for now.".into(),
            choices: vec![
                choice("again", "Try again"),
                choice("leave", "Leave it off"),
            ],
        };
    }
    let mut choices = vec![
        choice("keep", "Keep it as it is"),
        choice("off", "Turn it off"),
    ];
    if question.can_lighten {
        choices.insert(0, choice("lighter", "Make it lighter"));
    }
    Notice {
        title: format!("{look} runs slowly on this screen"),
        body: format!(
            "It gets {:.0} of {:.0} frames a second.",
            question.shown_fps, question.wanted_fps
        ),
        choices,
    }
}

/// What a window is told once somebody chose.
#[derive(Debug, PartialEq)]
pub enum Reply {
    Command(ShaderCommand),
    /// For the entry with this key.
    Answer(String, SlowAnswer),
}

/// What a choice has the window do; none leaves everything as it is.
fn reply(question: &Question, choice: &str) -> Option<Reply> {
    let answer = |answer| Some(Reply::Answer(question.key.clone(), answer));
    match choice {
        "again" => Some(Reply::Command(ShaderCommand::Enable {
            shader: question.key.clone(),
            target: None,
        })),
        "lighter" => answer(SlowAnswer::Lighter),
        "keep" => answer(SlowAnswer::Keep),
        "off" => answer(SlowAnswer::Off),
        _ => None,
    }
}

async fn show(host: &PluginHostServices, open: &mut Open, (window, question): News) {
    let bar = questions::v1::Client::remote(host.clone());
    // The one before was answered, or does not matter any more.
    let old: Vec<Uuid> = open
        .iter()
        .filter(|(_, (client, _))| *client == window)
        .map(|(id, _)| *id)
        .collect();
    for id in old {
        open.remove(&id);
        let _ = bar.withdraw(id).await;
    }
    let Some(question) = question else { return };
    let Notice {
        title,
        body,
        choices,
    } = notice(&question);
    match bar
        .ask(window, title, Some(body), Severity::Warning, choices)
        .await
    {
        Ok(Ok(id)) => {
            open.insert(id, (window, question));
        }
        refused => switchy_log::debug!(?refused, "a question about a shader is not shown"),
    }
}

/// The next answer; never, while nobody can be asked.
async fn next(answers: &mut Option<Subscription<QuestionAnswer>>) -> Option<QuestionAnswer> {
    let Some(heard) = answers else {
        return std::future::pending().await;
    };
    let answer = heard.next().await;
    if answer.is_none() {
        // The tab bar is gone. The next question looks for it again.
        *answers = None;
    }
    answer?.ok()
}

impl Questions {
    /// `obey` has a window carry a command out.
    pub fn spawn(
        cx: &Activation,
        obey: impl Fn(Uuid, Reply) + Send + Sync + 'static,
    ) -> author::Result<Self> {
        let (Ok(host), Ok(events)) = (cx.host(), cx.events::<question_answers::v1::Client>())
        else {
            return Ok(Self::default());
        };
        let (sender, mut news) = mpsc::unbounded_channel::<News>();
        cx.spawn("shaders questions", async move {
            let mut open = Open::default();
            let mut answers = None;
            loop {
                switchy_async::select! {
                    one = news.recv() => {
                        let Some(one) = one else { return };
                        // Only now: the tab bar may start after this plugin.
                        if answers.is_none() {
                            answers = events
                                .subscribe_question_answer()
                                .await
                                .inspect_err(|error| {
                                    switchy_log::debug!(%error, "nobody can be asked about a shader");
                                })
                                .ok();
                        }
                        // Without answers there is no use in asking.
                        if answers.is_some() {
                            show(&host, &mut open, one).await;
                        }
                    }
                    answer = next(&mut answers) => {
                        let Some(answer) = answer.filter(|answer| answer.owner == OWNER) else {
                            continue;
                        };
                        if let (Some((window, question)), Some(choice)) =
                            (open.remove(&answer.question), answer.choice)
                            && let Some(told) = reply(&question, &choice)
                        {
                            obey(window, told);
                        }
                    }
                }
            }
        })?;
        Ok(Self(Some(sender)))
    }

    /// Shows `question` at `window` in place of the one before, or takes that back.
    pub fn show(&self, window: Uuid, question: Option<Question>) {
        if let Some(sender) = &self.0 {
            let _ = sender.send((window, question));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_look_is_asked_about_in_plain_words() {
        let mut question = Question {
            key: "crt@window".into(),
            shader: "crt".into(),
            preset: Some("amber".into()),
            can_lighten: true,
            shown_fps: 23.8,
            wanted_fps: 60.0,
            ..Question::default()
        };
        let shown = notice(&question);
        assert_eq!(shown.title, "crt amber runs slowly on this screen");
        assert_eq!(shown.body, "It gets 24 of 60 frames a second.");
        let labels: Vec<_> = shown.choices.iter().map(|one| one.label.as_str()).collect();
        assert_eq!(
            labels,
            ["Make it lighter", "Keep it as it is", "Turn it off"]
        );
        for choice in &shown.choices {
            assert!(matches!(
                reply(&question, &choice.id),
                Some(Reply::Answer(key, _)) if key == "crt@window"
            ));
        }
        question.can_lighten = false;
        assert_eq!(notice(&question).choices.len(), 2);
        question.crashed = true;
        assert!(matches!(
            reply(&question, &notice(&question).choices[0].id),
            Some(Reply::Command(ShaderCommand::Enable { .. }))
        ));
        assert_eq!(reply(&question, &notice(&question).choices[1].id), None);
    }
}
