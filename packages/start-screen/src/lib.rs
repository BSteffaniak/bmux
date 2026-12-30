//! What the start screen offers and how it answers, without drawing anything.
#![cfg_attr(feature = "fail-on-warnings", deny(warnings))]

mod motion;
mod screen;
mod session;

pub use motion::Spring;
pub use screen::{Always, Card, Input, Outcome, StartScreen, Told};
pub use session::{Color, Pane, Picture, Session, SessionState, Tab, Text};
