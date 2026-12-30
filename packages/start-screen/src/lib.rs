//! What the start screen offers and how it answers, without drawing anything.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

mod motion;
mod screen;

pub use motion::Spring;
pub use screen::{
    Always, Card, Color, Input, Outcome, Pane, Picture, Session, SessionState, StartScreen, Text,
    Told,
};
