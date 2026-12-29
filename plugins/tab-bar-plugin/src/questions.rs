//! Questions other plugins ask: a notice with choices, shown in one client
//! until it is answered.
//!
//! The server's instance holds them and keeps each client's own list with that
//! client alone, so nobody else sees or answers them.

use bmux_plugin_sdk::WireEventSink;
use bmux_plugin_sdk::author::{self, Call};
use bmux_tab_bar_plugin_api::question_answers::{self, QuestionAnswer};
use bmux_tab_bar_plugin_api::questions::{QuestionError, client::AskRequest};
use bmux_tab_bar_plugin_api::questions_list::{self, Choice, Question, QuestionSnapshot};
use switchy_thread::sync::{Arc, Mutex, MutexGuard, PoisonError};
use switchy_uuid::Uuid;

use super::external::{
    MAX_BODY_GRAPHEMES, MAX_ID_BYTES, MAX_TITLE_GRAPHEMES, caller_owner, limit_u32, sanitize,
};

/// Most choices one question offers.
pub const MAX_CHOICES: usize = 4;
/// A choice's label is truncated to this many graphemes.
pub const MAX_LABEL_GRAPHEMES: usize = 40;
/// Most questions waiting in one client.
pub const MAX_PER_CLIENT: usize = 8;

struct Asked {
    client: Uuid,
    question: Question,
}

/// Every open question, oldest first.
#[derive(Default)]
struct Store(Vec<Asked>);

impl Store {
    fn ask(&mut self, owner: &str, request: AskRequest, id: Uuid) -> Result<(), QuestionError> {
        let question = checked(
            owner,
            &request.title,
            request.body.as_deref(),
            request.choices,
        )
        .map_err(|reason| QuestionError::InvalidArgument {
            reason: reason.to_owned(),
        })?;
        let waiting = self
            .0
            .iter()
            .filter(|one| one.client == request.target_client);
        if waiting.count() >= MAX_PER_CLIENT {
            return Err(QuestionError::LimitExceeded {
                limit: limit_u32(MAX_PER_CLIENT),
            });
        }
        self.0.push(Asked {
            client: request.target_client,
            question: Question {
                id,
                severity: request.severity,
                ..question
            },
        });
        Ok(())
    }

    /// Takes out the question that `matches`.
    fn take(&mut self, matches: impl Fn(&Asked) -> bool) -> Option<Asked> {
        let at = self.0.iter().position(matches)?;
        Some(self.0.remove(at))
    }

    fn of(&self, client: Uuid) -> QuestionSnapshot {
        QuestionSnapshot {
            questions: self
                .0
                .iter()
                .filter(|one| one.client == client)
                .map(|one| one.question.clone())
                .collect(),
        }
    }
}

/// The question with cleaned texts, or what is wrong with it.
fn checked(
    owner: &str,
    title: &str,
    body: Option<&str>,
    choices: Vec<Choice>,
) -> Result<Question, &'static str> {
    let title = sanitize(title, MAX_TITLE_GRAPHEMES);
    if title.is_empty() {
        return Err("title must not be empty");
    }
    if choices.is_empty() || choices.len() > MAX_CHOICES {
        return Err("a question has one to four choices");
    }
    let mut cleaned: Vec<Choice> = Vec::with_capacity(choices.len());
    for choice in choices {
        let label = sanitize(&choice.label, MAX_LABEL_GRAPHEMES);
        if choice.id.is_empty() || choice.id.len() > MAX_ID_BYTES || label.is_empty() {
            return Err("a choice needs a short id and a label");
        }
        if cleaned.iter().any(|other| other.id == choice.id) {
            return Err("two choices have the same id");
        }
        cleaned.push(Choice {
            id: choice.id,
            label,
        });
    }
    Ok(Question {
        id: Uuid::nil(),
        owner: owner.to_owned(),
        title,
        body: body
            .map(|body| sanitize(body, MAX_BODY_GRAPHEMES))
            .filter(|body| !body.is_empty()),
        severity: bmux_tab_bar_plugin_api::status_items_list::Severity::Normal,
        choices: cleaned,
    })
}

/// How an activation reaches clients and the plugin that asked.
struct Ways {
    sink: Arc<dyn WireEventSink>,
    events: Arc<bmux_plugin::EventBus>,
}

/// One plugin instance's open questions.
#[derive(Default)]
pub struct Questions {
    store: Mutex<Store>,
    ways: Mutex<Option<Arc<Ways>>>,
}

impl Questions {
    pub fn activate(
        &self,
        sink: Option<Arc<dyn WireEventSink>>,
        events: Option<Arc<bmux_plugin::EventBus>>,
    ) {
        if let Some(events) = &events {
            events.register_channel::<QuestionAnswer>(question_answers::EVENT_KIND);
        }
        let ways = sink
            .zip(events)
            .map(|(sink, events)| Arc::new(Ways { sink, events }));
        *self.ways.lock().unwrap_or_else(PoisonError::into_inner) = ways;
    }

    pub fn deactivate(&self) {
        self.store().0.clear();
        *self.ways.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn ways(&self) -> Option<Arc<Ways>> {
        self.ways
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn ask(&self, cx: &Call, request: AskRequest) -> Result<Uuid, QuestionError> {
        let unreachable = |reason: String| QuestionError::Unreachable { reason };
        let ways = self
            .ways()
            .ok_or_else(|| unreachable("this bmux cannot reach one client alone".into()))?;
        let client = request.target_client;
        if ways.sink.is_connected(client) == Some(false) {
            return Err(unreachable("the client is not attached".into()));
        }
        let mut store = self.store();
        // Nothing says when a client leaves; its questions left with it.
        store
            .0
            .retain(|one| ways.sink.is_connected(one.client) != Some(false));
        let id = Uuid::new_v4();
        store.ask(caller_owner(cx), request, id)?;
        // Sent under the lock: what a client keeps must be the newest.
        if let Err(error) = tell(&ways, client, &store) {
            store.take(|one| one.question.id == id);
            return Err(unreachable(error));
        }
        drop(store);
        Ok(id)
    }

    pub fn withdraw(&self, cx: &Call, id: Uuid) -> bool {
        let owner = caller_owner(cx);
        self.close(|one| one.question.id == id && one.question.owner == owner)
            .is_some()
    }

    /// The answer of the calling client.
    pub fn answer(&self, cx: &Call, id: Uuid, choice: Option<String>) -> author::Result<bool> {
        let client = cx
            .caller_client_id()
            .ok_or_else(|| author::Error::failed("only the client that is asked answers"))?;
        let known = |one: &Asked| {
            choice
                .as_ref()
                .is_none_or(|choice| one.question.choices.iter().any(|known| known.id == *choice))
        };
        let Some(asked) =
            self.close(|one| one.question.id == id && one.client == client && known(one))
        else {
            return Ok(false);
        };
        if let Some(ways) = self.ways() {
            let answer = QuestionAnswer {
                question: id,
                owner: asked.question.owner,
                client,
                choice,
            };
            if let Err(error) = ways.events.emit(&question_answers::EVENT_KIND, answer) {
                switchy_log::warn!(%error, "an answer did not reach the plugin that asked");
            }
        }
        Ok(true)
    }

    fn close(&self, matches: impl Fn(&Asked) -> bool) -> Option<Asked> {
        let mut store = self.store();
        let asked = store.take(matches)?;
        if let Some(ways) = self.ways()
            && let Err(error) = tell(&ways, asked.client, &store)
        {
            switchy_log::debug!(%error, "a client was not told that a question is closed");
        }
        drop(store);
        Some(asked)
    }
}

/// Gives `client` its open questions.
fn tell(ways: &Ways, client: Uuid, store: &Store) -> Result<(), String> {
    let payload = serde_json::to_vec(&store.of(client)).map_err(|error| error.to_string())?;
    ways.sink
        .publish_retained_to(
            client,
            questions_list::STATE_KIND.as_str().to_owned(),
            payload,
        )
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmux_tab_bar_plugin_api::status_items_list::Severity;

    fn ask(client: u128, title: &str, choices: &[(&str, &str)]) -> AskRequest {
        AskRequest {
            target_client: Uuid::from_u128(client),
            title: title.into(),
            body: Some("why\nit asks".into()),
            severity: Severity::Warning,
            choices: choices
                .iter()
                .map(|(id, label)| Choice {
                    id: (*id).into(),
                    label: (*label).into(),
                })
                .collect(),
        }
    }

    #[test]
    fn each_client_has_its_own_questions_oldest_first() {
        let mut store = Store::default();
        let yes = [("yes", "Yes")];
        for (client, id) in [(1, 10), (2, 20), (1, 11)] {
            store
                .ask("a", ask(client, "Sure?", &yes), Uuid::from_u128(id))
                .unwrap();
        }
        let ids = |store: &Store, client| {
            store
                .of(Uuid::from_u128(client))
                .questions
                .iter()
                .map(|question| question.id.as_u128())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&store, 1), [10, 11]);
        assert_eq!(ids(&store, 2), [20]);
        let question = &store.of(Uuid::from_u128(2)).questions[0];
        assert_eq!(question.body.as_deref(), Some("why it asks"));
        assert_eq!(question.severity, Severity::Warning);
        assert!(store.take(|one| one.question.id.as_u128() == 10).is_some());
        assert_eq!(ids(&store, 1), [11]);
    }

    #[test]
    fn nonsense_and_floods_are_refused() {
        let mut store = Store::default();
        let refused = |store: &mut Store, request| {
            matches!(
                store.ask("a", request, Uuid::nil()),
                Err(QuestionError::InvalidArgument { .. })
            )
        };
        let yes = ("yes", "Yes");
        assert!(refused(&mut store, ask(1, " ", &[yes])));
        assert!(refused(&mut store, ask(1, "Sure?", &[])));
        assert!(refused(&mut store, ask(1, "Sure?", &[yes, yes])));
        assert!(refused(&mut store, ask(1, "Sure?", &[("yes", " ")])));
        let five = [("1", "1"), ("2", "2"), ("3", "3"), ("4", "4"), ("5", "5")];
        assert!(refused(&mut store, ask(1, "Sure?", &five)));
        for _ in 0..MAX_PER_CLIENT {
            store
                .ask("a", ask(1, "Sure?", &[yes]), Uuid::nil())
                .unwrap();
        }
        assert!(matches!(
            store.ask("a", ask(1, "Sure?", &[yes]), Uuid::nil()),
            Err(QuestionError::LimitExceeded { .. })
        ));
        store
            .ask("a", ask(2, "Sure?", &[yes]), Uuid::nil())
            .unwrap();
    }
}
