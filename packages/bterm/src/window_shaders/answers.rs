//! What the user said about looks whose frames came late, for each screen size and GPU.

use std::collections::BTreeMap;
use std::path::PathBuf;

use bmux_shader_control::{Answer, Look};
use serde::{Deserialize, Serialize};

const FILE_NAME: &str = "shader-answers.json";

/// Where a look is slow or not.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub adapter: String,
    /// Pixels of the monitor.
    pub screen: [u32; 2],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Kept {
    #[serde(flatten)]
    place: Place,
    #[serde(flatten)]
    look: Look,
    answer: Answer,
}

/// The file with the answers; none keeps nothing.
#[derive(Debug, Default)]
pub struct Answers(Option<PathBuf>);

impl Answers {
    /// Next to `last`, the file with what windows were asked for last.
    pub fn beside(last: &std::path::Path) -> Self {
        Self(Some(last.with_file_name(FILE_NAME)))
    }

    /// One that cannot be read says nothing.
    fn read(&self) -> Vec<Kept> {
        self.0
            .as_ref()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default()
    }

    pub fn at(&self, place: &Place) -> BTreeMap<Look, Answer> {
        let kept = self.read().into_iter().filter(|one| one.place == *place);
        kept.map(|one| (one.look, one.answer)).collect()
    }

    /// Keeps what changed from `before` to `now` at `place`. What other windows kept stays.
    pub fn keep(
        &self,
        place: &Place,
        before: &BTreeMap<Look, Answer>,
        now: &BTreeMap<Look, Answer>,
    ) -> std::io::Result<()> {
        let Some(file) = &self.0 else { return Ok(()) };
        let mut all = self.read();
        all.retain(|one| one.place != *place || before.get(&one.look) == now.get(&one.look));
        let changed = now
            .iter()
            .filter(|(look, answer)| before.get(look) != Some(answer));
        all.extend(changed.map(|(look, answer)| Kept {
            place: place.clone(),
            look: look.clone(),
            answer: *answer,
        }));
        super::last::write(file, &all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_kept_for_their_screen_and_adapter() {
        let directory = bmux_test_tmp::FixtureDir::create("bterm-shader-answers").unwrap();
        let answers = Answers::beside(&directory.path().join("last.json"));
        let place = |adapter: &str, screen| Place {
            adapter: adapter.into(),
            screen,
        };
        let look = |preset: &str| Look {
            shader: "crt".into(),
            preset: Some(preset.into()),
        };
        let (large, small) = (place("a", [3840, 2160]), place("a", [1920, 1080]));
        let none = BTreeMap::new();
        let first: BTreeMap<_, _> = [(look("amber"), Answer::Lighter)].into();
        answers.keep(&large, &none, &first).unwrap();
        // Another window, which read them before that.
        let other: BTreeMap<_, _> = [(look("green"), Answer::Off { chosen_at: 7 })].into();
        answers.keep(&large, &none, &other).unwrap();
        assert_eq!(answers.at(&large).len(), 2);
        assert_eq!(answers.at(&small), none);
        assert_eq!(answers.at(&place("b", [3840, 2160])), none);
        answers.keep(&large, &first, &none).unwrap();
        assert_eq!(answers.at(&large), other);
    }
}
