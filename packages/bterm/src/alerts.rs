//! The bell and desktop notifications for a native window, which has no terminal to write
//! `BEL` or `OSC 9` to.
//!
//! The attachment's alert gate decides what to show (plugins decide whose alerts reach this
//! client, and the agents plugin whether the tab on screen stays quiet while the window has
//! focus); this module shows it. The attach thread queues admitted alerts in an
//! [`AlertInbox`] and wakes the window; the window takes them on its own thread and rings:
//! it asks for attention while another window has focus, flashes, runs the configured bell
//! command, and hands notifications to a worker thread that posts them to the desktop
//! (`org.freedesktop.Notifications` on Linux, Notification Center on macOS, through
//! `osascript`: they carry Script Editor's name and permission, not bterm's, which only
//! `UNUserNotificationCenter` in a signed bundle would give them). Nothing here blocks the
//! window: posting and bell commands run on that worker.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, mpsc};

use serde::{Deserialize, Serialize};

/// The most alerts kept for the window between wakes; older ones are dropped first.
const MAX_PENDING: usize = 32;

/// How long the visual bell shows.
pub const VISUAL_BELL: std::time::Duration = std::time::Duration::from_millis(120);

/// When to show something.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum When {
    /// Every time.
    #[default]
    Always,
    /// Only while another window has focus.
    Unfocused,
    /// Never.
    Never,
}

impl When {
    /// Whether to show it now, with the window `focused` or not.
    #[must_use]
    pub const fn admits(self, focused: bool) -> bool {
        match self {
            Self::Always => true,
            Self::Unfocused => !focused,
            Self::Never => false,
        }
    }
}

/// `[bterm.alerts]`: how the window shows the bell and notifications.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AlertConfiguration {
    /// Flash the window on the bell.
    pub visual_bell: When,
    /// Ask for attention (an urgency hint, a flashing task bar entry, a bouncing dock icon)
    /// on the bell or a notification. Only while another window has focus: asking for the
    /// attention of a window that has it means nothing.
    pub attention: bool,
    /// Run this program (with its arguments) on the bell, for an audible bell, such as
    /// `["canberra-gtk-play", "--id", "bell"]` or `["paplay", "/path/to/bell.oga"]`. Empty
    /// rings silently.
    pub bell_command: Vec<String>,
    /// Post notifications to the desktop.
    pub notifications: When,
}

impl Default for AlertConfiguration {
    fn default() -> Self {
        Self {
            visual_bell: When::Always,
            attention: true,
            bell_command: Vec::new(),
            notifications: When::Always,
        }
    }
}

/// One admitted alert: the bell, notifications, or both.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Alert {
    pub bell: bool,
    /// Title and body of each notification.
    pub notifications: Vec<(String, String)>,
}

/// Alerts the attach thread admitted, waiting for the window.
#[derive(Clone, Default)]
pub struct AlertInbox(Arc<Mutex<VecDeque<Alert>>>);

impl AlertInbox {
    /// Queue `alerts`, dropping the oldest when too many wait.
    pub fn post(&self, alerts: &bmux_attach_pipeline::alerts::AdmittedAlerts) {
        if alerts.is_empty() {
            return;
        }
        let alert = Alert {
            bell: alerts.bell,
            notifications: alerts
                .notifications
                .iter()
                .map(|notification| (notification.title.clone(), notification.body.clone()))
                .collect(),
        };
        let mut pending = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.len() >= MAX_PENDING {
            pending.pop_front();
        }
        pending.push_back(alert);
    }

    /// Everything waiting, oldest first.
    pub fn take(&self) -> Vec<Alert> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain(..)
            .collect()
    }
}

/// What the window does for the alerts it took, decided by [`AlertConfiguration::plan`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AlertPlan {
    pub flash: bool,
    pub attention: bool,
    pub bell_command: bool,
    pub notifications: Vec<(String, String)>,
}

impl AlertConfiguration {
    /// What to do for `alerts` with the window `focused` or not.
    #[must_use]
    pub fn plan(&self, alerts: Vec<Alert>, focused: bool) -> AlertPlan {
        let mut plan = AlertPlan::default();
        for alert in alerts {
            if alert.bell {
                plan.flash |= self.visual_bell.admits(focused);
                plan.bell_command |= !self.bell_command.is_empty();
                plan.attention |= self.attention && !focused;
            }
            if self.notifications.admits(focused) && !alert.notifications.is_empty() {
                plan.attention |= self.attention && !focused;
                plan.notifications.extend(alert.notifications);
            }
        }
        plan
    }
}

/// Work for the notification thread.
enum Job {
    Notify { title: String, body: String },
    Run(Vec<String>),
}

/// Posts notifications and runs bell commands off the window thread. Dropping it ends the
/// thread once the work queued before has run.
pub struct Notifier {
    jobs: mpsc::SyncSender<Job>,
}

impl Notifier {
    /// Start the worker thread.
    ///
    /// # Errors
    /// The thread cannot start.
    pub fn start() -> std::io::Result<Self> {
        // A full queue drops alerts rather than blocking the window: the gate already
        // limits them to a few at a time.
        let (jobs, queue) = mpsc::sync_channel::<Job>(16);
        std::thread::Builder::new()
            .name("bterm-alerts".into())
            .spawn(move || {
                let mut desktop = DesktopNotifications::default();
                for job in queue {
                    match job {
                        Job::Notify { title, body } => desktop.post(&title, &body),
                        Job::Run(command) => run(&command),
                    }
                }
            })?;
        Ok(Self { jobs })
    }

    /// Post a desktop notification.
    pub fn notify(&self, title: String, body: String) {
        let _ = self.jobs.try_send(Job::Notify { title, body });
    }

    /// Run `command` (the bell command), waiting for it on the worker.
    pub fn run(&self, command: &[String]) {
        if !command.is_empty() {
            let _ = self.jobs.try_send(Job::Run(command.to_vec()));
        }
    }
}

/// Run a bell command to completion, so it never lingers as a zombie.
fn run(command: &[String]) {
    let Some((program, arguments)) = command.split_first() else {
        return;
    };
    let mut command = std::process::Command::new(program);
    bterm_native_renderer::drivers::own_environment(&mut command);
    let result = command
        .args(arguments)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if let Err(error) = result {
        eprintln!("bterm: bell command {program}: {error}");
    }
}

/// Text a desktop notification shows: control characters removed, bounded, as the terminal
/// path does (`bmux_terminal_protocol::notification_output`).
#[must_use]
pub fn notification_text(text: &str) -> String {
    const MAX_CHARS: usize = 200;
    text.chars()
        .filter(|character| !character.is_control())
        .take(MAX_CHARS)
        .collect()
}

/// The desktop's notification service.
#[derive(Default)]
struct DesktopNotifications {
    #[cfg(target_os = "linux")]
    connection: Option<zbus::blocking::Connection>,
}

impl DesktopNotifications {
    #[cfg(target_os = "linux")]
    fn post(&mut self, title: &str, body: &str) {
        if self.connection.is_none() {
            match zbus::blocking::Connection::session() {
                Ok(connection) => self.connection = Some(connection),
                Err(error) => {
                    eprintln!("bterm: desktop notifications unavailable: {error}");
                    return;
                }
            }
        }
        let Some(connection) = &self.connection else {
            return;
        };
        let hints = std::collections::HashMap::<&str, zbus::zvariant::Value<'_>>::from([(
            "desktop-entry",
            zbus::zvariant::Value::from("bterm"),
        )]);
        let result = connection.call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "Bterm",
                0_u32,
                "utilities-terminal",
                notification_text(title),
                // The body may be shown as markup.
                escape_markup(&notification_text(body)),
                Vec::<&str>::new(),
                hints,
                -1_i32,
            ),
        );
        if let Err(error) = result {
            eprintln!("bterm: desktop notification failed: {error}");
            // Reconnect next time: the session bus may have restarted.
            self.connection = None;
        }
    }

    #[cfg(target_os = "macos")]
    fn post(&mut self, title: &str, body: &str) {
        let quoted = |text: &str| {
            notification_text(text)
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
        };
        run(&[
            "osascript".into(),
            "-e".into(),
            format!(
                "display notification \"{}\" with title \"{}\"",
                quoted(body),
                quoted(title)
            ),
        ]);
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn post(&mut self, _title: &str, _body: &str) {}
}

/// `text` with the characters notification markup gives meaning escaped.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn escape_markup(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bell() -> Alert {
        Alert {
            bell: true,
            notifications: Vec::new(),
        }
    }

    fn notification(body: &str) -> Alert {
        Alert {
            bell: false,
            notifications: vec![("bmux".into(), body.into())],
        }
    }

    #[test]
    fn the_bell_flashes_and_asks_for_attention_only_while_unfocused() {
        let configuration = AlertConfiguration::default();
        let focused = configuration.plan(vec![bell()], true);
        assert!(focused.flash);
        assert!(!focused.attention);
        assert!(!focused.bell_command);
        let unfocused = configuration.plan(vec![bell()], false);
        assert!(unfocused.flash && unfocused.attention);
        let audible = AlertConfiguration {
            bell_command: vec!["true".into()],
            visual_bell: When::Never,
            ..AlertConfiguration::default()
        };
        let plan = audible.plan(vec![bell()], true);
        assert!(plan.bell_command && !plan.flash);
    }

    #[test]
    fn notifications_follow_their_policy() {
        let mut configuration = AlertConfiguration::default();
        let plan = configuration.plan(vec![notification("done"), bell()], true);
        assert_eq!(plan.notifications, [("bmux".into(), "done".into())]);
        configuration.notifications = When::Unfocused;
        assert!(
            configuration
                .plan(vec![notification("done")], true)
                .notifications
                .is_empty()
        );
        let plan = configuration.plan(vec![notification("done")], false);
        assert_eq!(plan.notifications.len(), 1);
        assert!(plan.attention);
        configuration.notifications = When::Never;
        assert!(
            configuration
                .plan(vec![notification("done")], false)
                .notifications
                .is_empty()
        );
    }

    #[test]
    fn the_inbox_keeps_the_latest_alerts_in_order() {
        let inbox = AlertInbox::default();
        let admitted = |bell| bmux_attach_pipeline::alerts::AdmittedAlerts {
            bell,
            notifications: Vec::new(),
        };
        inbox.post(&admitted(false));
        assert!(inbox.take().is_empty(), "nothing admitted, nothing queued");
        for _ in 0..(MAX_PENDING + 5) {
            inbox.post(&admitted(true));
        }
        assert_eq!(inbox.take().len(), MAX_PENDING);
        assert!(inbox.take().is_empty());
    }

    #[test]
    fn notification_text_is_plain_and_bounded() {
        assert_eq!(notification_text("a\x1b]0;x\x07b"), "a]0;xb");
        assert_eq!(notification_text(&"x".repeat(500)).len(), 200);
        assert_eq!(escape_markup("<b>&"), "&lt;b&gt;&amp;");
    }

    #[test]
    fn configuration_is_strict_with_kebab_case_policies() {
        let configuration: AlertConfiguration = bmux_toml::from_str(
            "visual_bell = 'unfocused'\nnotifications = 'never'\nbell_command = ['paplay', 'bell.oga']\n",
        )
        .unwrap();
        assert_eq!(configuration.visual_bell, When::Unfocused);
        assert_eq!(configuration.notifications, When::Never);
        assert_eq!(configuration.bell_command.len(), 2);
        assert!(bmux_toml::from_str::<AlertConfiguration>("sound = true").is_err());
    }
}
