//! Says on the screen when a shader breaks: whoever edits one looks at the window, not at
//! `bmux shaders status`.

use bmux_plugin_sdk::author::{self, Activation};
use bmux_tab_bar_plugin_api::notifications;
use bmux_tab_bar_plugin_api::status_items_list::Severity;
use switchy_async::sync::mpsc;

/// How long one stays.
const SHOWN_MS: u64 = 15_000;

/// What is wrong with a shader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub shader: String,
    pub text: String,
}

/// Shows problems, or nothing where there is no tab bar.
#[derive(Default)]
pub struct Notices(Option<mpsc::UnboundedSender<Problem>>);

impl Notices {
    pub fn spawn(cx: &Activation) -> author::Result<Self> {
        let Ok(host) = cx.host() else {
            return Ok(Self::default());
        };
        let (sender, mut problems) = mpsc::unbounded_channel::<Problem>();
        cx.spawn("shaders notices", async move {
            while let Some(problem) = problems.recv().await {
                let shown = notifications::v1::Client::remote(host.clone())
                    .notify(
                        format!("Shader {}", problem.shader),
                        Some(problem.text),
                        Severity::Warning,
                        Some(SHOWN_MS),
                    )
                    .await;
                if !matches!(shown, Ok(Ok(_))) {
                    switchy_log::debug!(?shown, "a shader's problem is not shown");
                }
            }
        })?;
        Ok(Self(Some(sender)))
    }

    pub fn show(&self, problems: Vec<Problem>) {
        if let Some(sender) = &self.0 {
            for problem in problems {
                let _ = sender.send(problem);
            }
        }
    }
}
