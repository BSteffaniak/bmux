//! Playing a timeline on the user's terminal.

use super::{Screen, Timeline, format_time};
use bmux_attach_pipeline::scene_pipeline::UndecoratedGridPresenter;
use bmux_attach_pipeline::terminal::{TerminalIo, TerminalOptions};
use bmux_error::{Context, Result, bail};
use bmux_plugin_sdk::rt;
use bmux_terminal::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use switchy_process::IsTerminal;
use std::time::{Duration, Instant};

pub(crate) const SPEED_MIN: f64 = 0.125;
pub(crate) const SPEED_MAX: f64 = 32.0;

/// How far an arrow key seeks.
const SEEK: Duration = Duration::from_secs(5);
/// How often the position line follows the time while nothing else changes.
const TICK: Duration = Duration::from_millis(200);
/// Screens are drawn at most this often; what changes between is drawn at once.
const FRAME: Duration = Duration::from_millis(16);

/// The longest a pause of the recording is waited for, in recorded time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdleLimit(Option<u64>);

impl IdleLimit {
    pub(crate) const DEFAULT_SECONDS: f64 = 2.0;

    /// `none`, or seconds.
    pub(crate) fn parse(value: Option<&str>) -> Result<Self> {
        let seconds = match value {
            None => Self::DEFAULT_SECONDS,
            Some("none") => return Ok(Self(None)),
            Some(value) => value.parse().ok().with_context(|| {
                format!("invalid --idle-limit value '{value}'; use seconds or none")
            })?,
        };
        let limit = Duration::try_from_secs_f64(seconds)
            .with_context(|| format!("invalid --idle-limit value '{seconds}'"))?;
        // Shorter ones would play everything at once.
        if limit < FRAME {
            bail!(
                "invalid --idle-limit value '{seconds}'; use {} or more",
                FRAME.as_secs_f64()
            );
        }
        Ok(Self(Some(nanos(limit))))
    }
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// `--speed`, 1 when absent.
pub(crate) fn parse_speed(value: Option<f64>) -> Result<f64> {
    let speed = value.unwrap_or(1.0);
    if (SPEED_MIN..=SPEED_MAX).contains(&speed) {
        Ok(speed)
    } else {
        bail!("invalid --speed value '{speed}'; use {SPEED_MIN} to {SPEED_MAX}")
    }
}

/// Where a replay is, and how it goes on. Knows no clock and no terminal.
pub(crate) struct Player {
    timeline: Timeline,
    screen: Screen,
    /// Steps on the screen.
    shown: usize,
    position_ns: u64,
    /// Recorded time still to wait before the next step, or the end.
    wait_ns: u64,
    paused: bool,
    speed: f64,
    idle_limit: IdleLimit,
    show_line: bool,
}

impl Player {
    pub(crate) fn new(timeline: Timeline, speed: f64, idle_limit: IdleLimit) -> Result<Self> {
        let mut player = Self {
            screen: Screen::new(timeline.size)?,
            timeline,
            shown: 0,
            position_ns: 0,
            wait_ns: 0,
            paused: false,
            speed,
            idle_limit,
            show_line: true,
        };
        player.seek(0)?;
        Ok(player)
    }

    pub(crate) fn screen(&self) -> &Screen {
        &self.screen
    }

    fn ended(&self) -> bool {
        self.shown == self.timeline.steps.len() && self.position_ns >= self.timeline.duration_ns
    }

    /// Let `elapsed` pass on the user's clock.
    pub(crate) fn advance(&mut self, elapsed: Duration) -> Result<()> {
        if self.paused {
            return Ok(());
        }
        let mut budget = nanos(elapsed.mul_f64(self.speed));
        while !self.ended() {
            if budget < self.wait_ns {
                self.wait_ns -= budget;
                self.position_ns += budget;
                break;
            }
            budget -= self.wait_ns;
            self.position_ns = self.timeline.time_of(self.shown);
            if self.shown < self.timeline.steps.len() {
                self.show_next()?;
            }
            self.wait_ns = self.gap();
        }
        Ok(())
    }

    /// How long until something changes, on the user's clock.
    fn until_change(&self) -> Option<Duration> {
        (!self.paused && !self.ended())
            .then(|| Duration::from_nanos(self.wait_ns).div_f64(self.speed))
    }

    /// Recorded time to the next step, as long as it is waited for.
    fn gap(&self) -> u64 {
        let gap = self
            .timeline
            .time_of(self.shown)
            .saturating_sub(self.position_ns);
        self.idle_limit.0.map_or(gap, |limit| gap.min(limit))
    }

    fn show_next(&mut self) -> Result<()> {
        for change in &self.timeline.steps[self.shown].changes {
            self.screen.apply(change)?;
        }
        self.shown += 1;
        Ok(())
    }

    /// Show the first `steps` steps. Going back replays the recording from its
    /// start: a screen is what everything before it left.
    fn show(&mut self, steps: usize) -> Result<()> {
        if steps < self.shown {
            self.screen = Screen::new(self.timeline.size)?;
            self.shown = 0;
        }
        while self.shown < steps {
            self.show_next()?;
        }
        Ok(())
    }

    fn seek(&mut self, position_ns: u64) -> Result<()> {
        self.position_ns = position_ns.min(self.timeline.duration_ns);
        let position_ns = self.position_ns;
        self.show(
            self.timeline
                .steps
                .partition_point(|step| step.ns <= position_ns),
        )?;
        self.wait_ns = self.gap();
        Ok(())
    }

    fn step_forward(&mut self) -> Result<()> {
        self.paused = true;
        if self.shown < self.timeline.steps.len() {
            self.show_next()?;
            self.position_ns = self.timeline.time_of(self.shown - 1);
        } else {
            self.position_ns = self.timeline.duration_ns;
        }
        self.wait_ns = self.gap();
        Ok(())
    }

    fn step_back(&mut self) -> Result<()> {
        self.paused = true;
        // The first step stays: before it there is no screen.
        self.show(self.shown.saturating_sub(1).max(1).min(self.shown))?;
        self.position_ns = match self.shown {
            0 => 0,
            shown => self.timeline.time_of(shown - 1),
        };
        self.wait_ns = self.gap();
        Ok(())
    }

    /// Do what `key` asks for; `false` ends the replay.
    pub(crate) fn key(&mut self, key: KeyEvent) -> Result<bool> {
        if key.kind == KeyEventKind::Release {
            return Ok(true);
        }
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), KeyModifiers::CONTROL)
            | (KeyCode::Char('q') | KeyCode::Esc, _) => return Ok(false),
            (KeyCode::Char(' '), _) => self.paused = !self.paused,
            (KeyCode::Char('n' | '.'), _) => self.step_forward()?,
            (KeyCode::Char('p' | ','), _) => self.step_back()?,
            (KeyCode::Right, _) => self.seek(self.position_ns.saturating_add(nanos(SEEK)))?,
            (KeyCode::Left, _) => self.seek(self.position_ns.saturating_sub(nanos(SEEK)))?,
            (KeyCode::Char('g') | KeyCode::Home, _) => self.seek(0)?,
            (KeyCode::Char('G') | KeyCode::End, _) => self.seek(u64::MAX)?,
            (KeyCode::Char('+' | '='), _) => self.speed = (self.speed * 2.0).min(SPEED_MAX),
            (KeyCode::Char('-'), _) => self.speed = (self.speed / 2.0).max(SPEED_MIN),
            (KeyCode::Char('h'), _) => self.show_line = !self.show_line,
            _ => {}
        }
        Ok(true)
    }

    /// The position line for a terminal of this size, unless it is hidden.
    pub(crate) fn line(&self, (cols, rows): (u16, u16)) -> Option<String> {
        if !self.show_line {
            return None;
        }
        let state = if self.ended() {
            "end"
        } else if self.paused {
            "paused"
        } else {
            "playing"
        };
        let mut parts = vec![
            state.to_string(),
            format!(
                "{} / {}",
                format_time(self.position_ns),
                format_time(self.timeline.duration_ns)
            ),
            format!("step {}/{}", self.shown, self.timeline.steps.len()),
            format!("{}x", self.speed),
        ];
        if let Some(limit) = self.idle_limit.0
            && let since = match self.shown {
                0 => 0,
                shown => self.timeline.time_of(shown - 1),
            }
            && let gap = self.timeline.time_of(self.shown).saturating_sub(since)
            && gap > limit
        {
            parts.push(format!(
                "pause of {} shortened to {}",
                format_time(gap),
                format_time(limit)
            ));
        }
        parts.extend(self.timeline.source.clone());
        let recorded = self.screen.size();
        if recorded.0 > cols || recorded.1 > rows {
            parts.push(format!("{}x{} clipped", recorded.0, recorded.1));
        }
        parts.push("q quit  space n p left right + - h".to_string());
        Some(format!(" {}", parts.join("  ")))
    }
}

/// Play on this process's terminal until the user quits or, unless `stay`, the
/// recording ends.
///
/// # Errors
///
/// * Standard input or output is not a terminal
/// * The terminal failed, or a signal asked the replay to stop. The terminal is
///   restored first, in every case
pub(crate) async fn play(mut player: Player, stay: bool) -> Result<()> {
    if !switchy_process::stdin().is_terminal() || !switchy_process::stdout().is_terminal() {
        bail!(
            "recording replay needs a terminal; `recording export --format asciicast` writes a file"
        );
    }
    let mut stop = crate::platform::StopEvents::new()?;
    let mut terminal = TerminalIo::new(switchy_process::stdout());
    let entered = terminal.enter(TerminalOptions {
        keyboard_enhanced: false,
        mouse_capture: false,
        // Pasted text is no keys.
        bracketed_paste: true,
        focus_reporting: false,
        alternate_screen: true,
        disable_wrap: true,
    });
    let outcome = match entered {
        Ok(()) => switchy_async::select! {
            result = play_loop(&mut player, &mut terminal, stay) => result,
            _ = stop.recv() => Err(bmux_error::err!("recording replay stopped by a signal")),
        },
        Err(error) => Err(error).context("failed taking the terminal for the replay"),
    };
    let restored = terminal
        .restore()
        .context("failed restoring the terminal after the replay");
    outcome.and(restored)
}

async fn play_loop(
    player: &mut Player,
    terminal: &mut TerminalIo<switchy_process::Stdout>,
    stay: bool,
) -> Result<()> {
    let mut size = terminal.geometry()?;
    let mut presenter = UndecoratedGridPresenter::new(size.0, size.1);
    let mut last = Instant::now();
    loop {
        let line = player.line(size);
        presenter.present(terminal, &player.screen().picture(size, line.as_deref())?)?;
        if player.ended() && !stay {
            return Ok(());
        }
        let wait = player
            .until_change()
            .map(|wait| wait.clamp(FRAME, TICK.max(FRAME)));
        let event = switchy_async::select! {
            event = terminal.next_event() => Some(event?.context("the terminal is gone")?),
            () = sleep(wait) => None,
        };
        let now = Instant::now();
        player.advance(now - last)?;
        last = now;
        match event {
            Some(Event::Key(key)) if !player.key(key)? => return Ok(()),
            Some(Event::Resize(..)) => size = terminal.geometry()?,
            _ => {}
        }
    }
}

async fn sleep(wait: Option<Duration>) {
    match wait {
        Some(wait) => rt::time::sleep(wait).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::timeline::{Change, Step};

    const SECOND: u64 = 1_000_000_000;

    fn player(idle_limit: Option<&str>) -> Player {
        let step = |seconds, text: &str| Step {
            ns: seconds * SECOND,
            changes: vec![Change::Output(format!("\x1b[2J\x1b[H{text}").into_bytes())],
        };
        let timeline = Timeline {
            size: (20, 3),
            steps: vec![step(0, "zero"), step(1, "one"), step(31, "two")],
            duration_ns: 32 * SECOND,
            source: None,
        };
        Player::new(timeline, 1.0, IdleLimit::parse(idle_limit).unwrap()).unwrap()
    }

    fn text(player: &Player) -> String {
        let picture = player.screen().picture((20, 3), None).unwrap();
        picture.rows[0]
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect()
    }

    fn press(player: &mut Player, code: KeyCode) {
        assert!(player.key(KeyEvent::new(code, KeyModifiers::NONE)).unwrap());
    }

    #[test]
    fn pauses_longer_than_the_limit_are_shortened_and_named() {
        let mut player = player(None);
        assert_eq!(text(&player), "zero");
        player.advance(Duration::from_millis(1500)).unwrap();
        assert_eq!(text(&player), "one");
        let line = player.line((200, 3)).unwrap();
        assert!(
            line.contains("pause of 0:30.000 shortened to 0:02.000"),
            "{line}"
        );
        player.advance(Duration::from_millis(1400)).unwrap();
        assert_eq!(text(&player), "one");
        player.advance(Duration::from_millis(200)).unwrap();
        assert_eq!(text(&player), "two");
        assert!(player.line((200, 3)).unwrap().contains("0:31."));
    }

    #[test]
    fn without_a_limit_pauses_last_as_recorded() {
        let mut player = player(Some("none"));
        player.advance(Duration::from_secs(30)).unwrap();
        assert_eq!(text(&player), "one");
        player.advance(Duration::from_secs(1)).unwrap();
        assert_eq!(text(&player), "two");
        assert!(!player.ended());
        player.advance(Duration::from_secs(1)).unwrap();
        assert!(player.ended());
    }

    #[test]
    fn seeking_and_stepping_show_the_screen_of_their_time() {
        let mut player = player(None);
        press(&mut player, KeyCode::End);
        assert_eq!(text(&player), "two");
        assert!(player.ended());
        press(&mut player, KeyCode::Left);
        assert_eq!(text(&player), "one");
        assert_eq!(player.position_ns, 27 * SECOND);
        press(&mut player, KeyCode::Right);
        assert_eq!(text(&player), "two");
        press(&mut player, KeyCode::Char('p'));
        assert_eq!(
            (text(&player).as_str(), player.position_ns),
            ("one", SECOND)
        );
        press(&mut player, KeyCode::Char('p'));
        press(&mut player, KeyCode::Char('p'));
        assert_eq!((text(&player).as_str(), player.position_ns), ("zero", 0));
        press(&mut player, KeyCode::Char('n'));
        assert_eq!(text(&player), "one");
        player.advance(Duration::from_secs(60)).unwrap();
        assert_eq!(text(&player), "one", "stepping pauses");
    }

    #[test]
    fn speed_scales_the_wait_and_is_checked() {
        let mut player = player(None);
        press(&mut player, KeyCode::Char('+'));
        player.advance(Duration::from_millis(500)).unwrap();
        assert_eq!(text(&player), "one");
        for wrong in [0.0, -1.0, f64::NAN, 33.0] {
            assert!(parse_speed(Some(wrong)).is_err());
        }
        for wrong in ["", "0", "0.015", "-1", "NaN", "inf", "soon"] {
            assert!(IdleLimit::parse(Some(wrong)).is_err(), "{wrong}");
        }
    }
}
