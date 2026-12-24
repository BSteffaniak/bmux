//! The JSON lines a pairing prints for a program instead of a person.
//!
//! A program that controls both machines runs `bmux remote pair --json` on the
//! host and `bmux connect --pair --json` on the device. It gives the link the
//! host printed to the device on standard input, compares the two phrases, and
//! writes `yes` (or `no`) to the host's standard input.
use serde::{Deserialize, Serialize};

/// One line of `bmux remote pair --json`.
///
/// No `Debug`: the link is a secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum HostLine {
    /// The one-time pairing link.
    Link { link: String },
    /// A device waits for the answer on standard input.
    Request { device_name: String, phrase: String },
    /// The device was approved.
    Paired { device_name: String },
}

/// One line of `bmux connect --pair --json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum DeviceLine {
    /// The host must show the same phrase.
    Phrase { phrase: String },
    /// The host approved this device and was saved.
    Paired { alias: String, host_key: String },
}
