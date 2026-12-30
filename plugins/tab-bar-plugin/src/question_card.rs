//! The question this attachment is asked, as a card above the toasts.
//!
//! It takes no keys away: choices are clicked, or the `answer` command gives
//! the card the keyboard until one is chosen.

use bmux_plugin::{AttachInputModifiers, BorderGlyphs, ExtensionRect, RenderOp, RenderStyle};
use bmux_plugin_ui::widgets::MenuKey;
use bmux_plugin_ui::{Effects, Element, Insets, Layer, Length};
use bmux_presentation_scene::StateStyle;
use bmux_presentation_scene::scene::{Anchor, Insets as Margin};
use bmux_tab_bar_plugin_api::question_actions::client::{AnswerEndpoint, AnswerRequest};
use bmux_tab_bar_plugin_api::questions_list::{Choice, Question, QuestionSnapshot};
use bmux_tab_bar_plugin_api::status_items_list::Severity;
use bmux_tui::text::{Line, wrap_line_word};
use switchy_uuid::Uuid;

use super::ui::Msg;
use super::{CompanionState, command_invocation, parse_hex_color};

/// Borders, title, one choice and a space: with less, nothing useful shows.
const MIN_ROWS: u16 = 5;
const MIN_COLS: u16 = 20;
/// The body is cut after this many lines.
const MAX_BODY_LINES: usize = 6;

/// The questions of this attachment, and where the keyboard is.
#[derive(Debug, Clone, Default)]
pub struct Card {
    questions: Vec<Question>,
    /// The choice the keyboard is on, while the card has the keyboard.
    focused: Option<usize>,
}

impl Card {
    /// Takes what the server says is asked.
    pub fn replace(&mut self, snapshot: &QuestionSnapshot) {
        let shown = self.shown().map(|question| question.id);
        self.questions.clone_from(&snapshot.questions);
        if self.shown().map(|question| question.id) != shown {
            // The keyboard was for the question that is gone.
            self.focused = None;
        }
    }

    fn shown(&self) -> Option<&Question> {
        self.questions.first()
    }

    pub const fn has_keyboard(&self) -> bool {
        self.focused.is_some()
    }
}

/// The question to show, if there is room for one.
fn shown(companion: &CompanionState) -> Option<&Question> {
    let local = &companion.local_presentation;
    let room = local.viewport_cols >= MIN_COLS && local.viewport_rows > MIN_ROWS;
    companion
        .question
        .shown()
        .filter(|_| room && companion.settings.notifications.enabled)
}

struct Styles {
    frame: RenderStyle,
    title: RenderStyle,
    text: RenderStyle,
    quiet: RenderStyle,
    focused: RenderStyle,
}

fn styles(companion: &CompanionState, severity: Severity) -> Styles {
    let local = &companion.local_presentation;
    let color = |value: &str, fallback| parse_hex_color(value).unwrap_or(fallback);
    let fg = color(&local.status_foreground, (220, 220, 220));
    let bg = color(&local.status_background, (30, 30, 30));
    let accent = color(&local.status_active, (110, 170, 240));
    let mark = match severity {
        Severity::Normal | Severity::Info => accent,
        Severity::Success => (110, 200, 120),
        Severity::Warning => (230, 180, 80),
        Severity::Critical => (230, 100, 100),
    };
    // Between the text and what it stands on.
    let dim = |over: u8, under: u8| {
        let mixed = (u16::from(over) * 2 + u16::from(under)) / 3;
        u8::try_from(mixed).unwrap_or(over)
    };
    let base = RenderStyle::new().rgb_background(bg.0, bg.1, bg.2);
    Styles {
        frame: base.rgb_foreground(mark.0, mark.1, mark.2),
        title: base.rgb_foreground(mark.0, mark.1, mark.2).bold(),
        text: base.rgb_foreground(fg.0, fg.1, fg.2),
        quiet: base.rgb_foreground(dim(fg.0, bg.0), dim(fg.1, bg.1), dim(fg.2, bg.2)),
        focused: RenderStyle::new()
            .rgb_foreground(bg.0, bg.1, bg.2)
            .rgb_background(accent.0, accent.1, accent.2),
    }
}

fn wrapped(text: &str, width: u16) -> Vec<String> {
    wrap_line_word(&Line::raw(text), usize::from(width))
        .iter()
        .map(|line| line.plain_text().trim_end().to_owned())
        .collect()
}

/// One line for each choice; `keyboard` is the one the keyboard is on.
fn choice_rows(question: &Question, keyboard: Option<usize>, styles: &Styles) -> Vec<Element<Msg>> {
    let row = |(index, choice): (usize, &Choice)| {
        let style = if keyboard == Some(index) {
            styles.focused
        } else {
            styles.text
        };
        let row = Element::text(format!(" \u{203a} {}", choice.label), style)
            .width(Length::Fill)
            .background(style)
            // Not a bare number: lines without a key are known by their position.
            .key(format!("choice.{index}"))
            .id(format!("choice.{index}"))
            .role("button")
            .on_activate(Msg::Answer(question.id, Some(choice.id.clone())))
            .hover(StateStyle::swap(styles.text, styles.focused))
            .cursor(bmux_plugin::surface::PluginSurfaceCursor::Pointer);
        // Something must hold the keyboard while the card has it. Otherwise a
        // press on a choice leaves the keyboard with the pane.
        if keyboard.is_some() {
            row.focusable()
        } else {
            row
        }
    };
    question.choices.iter().enumerate().map(row).collect()
}

/// The cross in the corner, which leaves the question unanswered.
fn dismiss_button(question: Uuid, width: u16, styles: &Styles) -> Element<Msg> {
    Element::place(vec![(
        ExtensionRect::new(width.saturating_sub(4), 1, 3, 1),
        Element::text(" \u{00d7} ", styles.quiet)
            .id("dismiss-question")
            .role("button")
            .tooltip("Not now")
            .on_activate(Msg::Answer(question, None))
            .hover(StateStyle::swap(styles.quiet, styles.focused))
            .cursor(bmux_plugin::surface::PluginSurfaceCursor::Pointer),
    )])
}

/// The question's card, top right of the area layout leaves, and its rows.
pub fn layer(companion: &CompanionState) -> Option<(Element<Msg>, u16)> {
    let question = shown(companion)?;
    let styles = styles(companion, question.severity);
    let local = &companion.local_presentation;
    let width = companion
        .settings
        .notifications
        .width
        .max(MIN_COLS)
        .min(local.viewport_cols.saturating_sub(2));
    let inner = width.saturating_sub(4);
    // The first line leaves room for the button that dismisses it.
    let title = wrapped(&question.title, inner.saturating_sub(2));
    let choices = u16::try_from(question.choices.len()).unwrap_or(u16::MAX);
    let titles = u16::try_from(title.len()).unwrap_or(u16::MAX);
    // Choices come first when the terminal is low: without them it is no question.
    let bar = u16::from(companion.visible());
    let free = local
        .viewport_rows
        .saturating_sub(bar)
        .saturating_sub(choices)
        .saturating_sub(titles)
        .saturating_sub(2);
    let mut body = question
        .body
        .as_deref()
        .map(|body| wrapped(body, inner))
        .unwrap_or_default();
    body.truncate(MAX_BODY_LINES.min(usize::from(free.saturating_sub(1))));
    let gap = u16::from(free > 0);
    let bodies = u16::try_from(body.len()).unwrap_or(u16::MAX);
    let height = titles
        .saturating_add(bodies)
        .saturating_add(gap)
        .saturating_add(choices)
        .saturating_add(2);

    let line = |text: String, style| Element::text(text, style).width(Length::Fill);
    let mut rows: Vec<Element<Msg>> = title
        .into_iter()
        .map(|text| line(text, styles.title))
        .collect();
    rows.extend(body.into_iter().map(|text| line(text, styles.text)));
    if gap > 0 {
        rows.push(line(String::new(), styles.text));
    }
    rows.extend(choice_rows(question, companion.question.focused, &styles));
    let frame = Element::canvas(vec![
        RenderOp::ClearRect {
            rect: ExtensionRect::new(0, 0, width, height),
            style: styles.text,
        },
        RenderOp::border(
            ExtensionRect::new(0, 0, width, height),
            BorderGlyphs::rounded(),
            styles.frame,
        ),
    ]);
    let card = Element::stack(vec![
        frame,
        Element::column(rows).padding(Insets {
            top: 1,
            right: 2,
            bottom: 1,
            left: 2,
        }),
        dismiss_button(question.id, width, &styles),
    ])
    .width(Length::Cells(width))
    .height(Length::Cells(height));
    Some((
        Element::layer(
            Layer::anchored("question", Anchor::TopRight)
                .margin(Margin {
                    right: 1,
                    ..Margin::default()
                })
                .layer(100)
                .z(3)
                // The host gives a modal surface the keyboard: a command cannot
                // take it, as a click on the card does.
                .modal(companion.question.focused.is_some()),
            card,
        ),
        height,
    ))
}

/// Gives the card the keyboard.
pub fn focus(companion: &mut CompanionState, fx: &mut Effects) {
    if shown(companion).is_none() {
        fx.status("nothing is asked here");
        fx.unchanged();
        return;
    }
    companion.question.focused = Some(0);
}

/// A key while the card has the keyboard.
pub fn key(
    companion: &mut CompanionState,
    key: &str,
    modifiers: AttachInputModifiers,
    fx: &mut Effects,
) {
    let (Some(focused), Some(question)) = (companion.question.focused, companion.question.shown())
    else {
        fx.unchanged();
        return;
    };
    let id = question.id;
    let choices = question.choices.len();
    let named = |index: usize| question.choices.get(index).map(|choice| choice.id.clone());
    let menu_key = if key == "tab" && modifiers.shift {
        Some(MenuKey::Up)
    } else {
        MenuKey::from_key(key)
    };
    match menu_key {
        // The keyboard goes back; the question stays.
        Some(MenuKey::Cancel) => {
            companion.question.focused = None;
            fx.release_capture();
        }
        Some(MenuKey::Activate) => {
            let choice = named(focused);
            answer(companion, id, choice, fx);
        }
        Some(step) => companion.question.focused = Some(step.step(focused, choices)),
        // The card holds the keyboard: other keys do nothing.
        None => fx.unchanged(),
    }
}

/// Hands in an answer, and stops showing the question at once.
pub fn answer(
    companion: &mut CompanionState,
    question: Uuid,
    choice: Option<String>,
    fx: &mut Effects,
) {
    if companion.question.focused.take().is_some() {
        fx.release_capture();
    } else {
        // The keyboard stays with the pane.
        fx.preserve_focus();
    }
    companion
        .question
        .questions
        .retain(|one| one.id != question);
    fx.invoke(command_invocation::<AnswerEndpoint>(&AnswerRequest {
        question,
        choice,
    }));
}

/// The keyboard went elsewhere. Returns whether the card had it.
pub const fn focus_lost(companion: &mut CompanionState) -> bool {
    companion.question.focused.take().is_some()
}
