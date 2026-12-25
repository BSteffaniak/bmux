//! Running the inputs of an interactive prompt in one host.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bmux_js::InputValue;
use bmux_js::host::{Rooted, SettledState};

use crate::host::{Host, Stop};
use crate::inspect::InspectOptions;
use crate::system::Stream;

/// How long a wait goes on before it looks for an interrupt.
const INTERRUPT_INTERVAL: Duration = Duration::from_millis(20);

/// What a host remembers between inputs.
#[derive(Default)]
pub struct PromptState {
    /// Inputs run so far.
    count: u32,
    /// The value `_` was set to, until a script sets it.
    last: Option<Rooted>,
    /// A script uses `_` itself.
    underscore_taken: bool,
}

/// Functions for prompts: inputs share one global scope in which `let`, `const` and `class`
/// names may be declared again, `await` works outside functions, `_` is the last value, and
/// errors are reported without ending the program.
impl Host {
    /// Whether `source` is not a whole script yet, but text after it could make it one.
    pub fn is_unfinished(&mut self, source: &str) -> bool {
        let awaits = source.contains("await");
        let whole = variants(source).iter().any(|(text, with_await)| {
            *with_await == awaits && self.rt.check_input(text, awaits).is_ok()
        });
        // As an object literal whose parenthesis is still open, or as it is.
        let literal = is_literal(source).then(|| format!("({source}"));
        !whole
            && [literal.as_deref(), Some(source)]
                .into_iter()
                .flatten()
                .any(|text| {
                    let checked = self.rt.check_input(text, awaits);
                    checked.is_err_and(|error| error.is_unfinished(text))
                })
    }

    /// Runs one input to the end of what it awaits and prints its value, or reports the error
    /// that ended it. Timers it set stay for [`Self::run_due`]. The limit for a whole run
    /// bounds each input.
    ///
    /// # Errors
    ///
    /// * The program ended: `process.exit` was called, or nobody reads its output.
    pub fn run_input(&mut self, source: &str) -> Result<(), Stop> {
        self.interrupt_handle().store(false, Ordering::Relaxed);
        self.deadline = self.limits.run_time.map(|t| Instant::now() + t);
        let result = self.input_value(source);
        let result = result.and_then(|value| self.show(&value));
        let ended = self.survive(result);
        self.deadline = None;
        ended
    }

    /// Runs the timers that are due.
    ///
    /// # Errors
    ///
    /// * As for [`Self::run_input`].
    pub fn run_due(&mut self) -> Result<(), Stop> {
        let result = self.run_round();
        self.survive(result)
    }

    /// Until [`Self::run_due`] has something to do; `None` when no timer is set.
    #[must_use]
    pub fn next_due(&self) -> Option<Duration> {
        self.next_round()
    }

    /// Ends the line of the output so far, if it did not end it.
    ///
    /// # Errors
    ///
    /// * As for [`Self::run_input`].
    pub fn end_line(&mut self) -> Result<(), Stop> {
        if self.state.in_line.get() {
            self.guarded(|_, state| Ok(state.write(Stream::Out, b"\n")?))?;
        }
        Ok(())
    }

    /// Evaluates an input and waits for what it awaits.
    fn input_value(&mut self, source: &str) -> Result<Rooted, Stop> {
        self.prompt.count += 1;
        let name = format!("[input {}]", self.prompt.count);
        *self.state.compiling.borrow_mut() = (name.clone(), source.to_string());
        let now = self.state.system.elapsed();
        self.state.timers.borrow_mut().begin_round(now);
        let (text, awaits) = variants(source)
            .into_iter()
            .find(|(text, awaits)| self.rt.check_input(text, *awaits).is_ok())
            // Not a script: running it says why.
            .unwrap_or_else(|| (source.to_string(), source.contains("await")));
        let value = self.guarded(|rt, _| rt.eval_input(&text, &name, awaits))?;
        let promise = match value {
            InputValue::Done(value) => {
                let value = self.rt.root_table().root(value);
                self.settle()?;
                return Ok(value);
            }
            InputValue::Awaiting(promise) => self.rt.root_table().root(promise),
        };
        loop {
            self.settle()?;
            match self.rt.promise_state_of(&promise.value()) {
                Some(SettledState::Fulfilled(value)) => {
                    return Ok(self.rt.root_table().root(value));
                }
                Some(SettledState::Rejected(reason)) => {
                    return Err(self.uncaught(reason, "Uncaught"));
                }
                Some(SettledState::Pending) | None => {}
            }
            let Some(due) = self.next_round() else {
                return Err(Stop::Unsettled);
            };
            self.wait(due.min(INTERRUPT_INTERVAL))?;
            if self.interrupt_handle().swap(false, Ordering::Relaxed) {
                return Err(Stop::Interrupted);
            }
            if due <= INTERRUPT_INTERVAL {
                let result = self.run_round();
                self.go_on(result)?;
            }
        }
    }

    /// Runs what is queued, and reports the errors nothing handled.
    fn settle(&mut self) -> Result<(), Stop> {
        loop {
            let result = self.drain();
            let done = result.is_ok();
            self.go_on(result)?;
            if done {
                break;
            }
        }
        for error in self.unhandled() {
            self.go_on(Err(error))?;
        }
        Ok(())
    }

    /// Reports an exception; everything else that stopped the script stays an error.
    fn go_on(&mut self, result: Result<(), Stop>) -> Result<(), Stop> {
        match result {
            Err(Stop::Error(report)) => self.report(&report),
            result => result,
        }
    }

    /// Reports what stopped the script, unless the program is over.
    fn survive(&mut self, result: Result<(), Stop>) -> Result<(), Stop> {
        let report = match result {
            Ok(()) => return self.settle_or_stop(),
            Err(stop @ Stop::Exit(_)) => return Err(stop),
            Err(Stop::Error(report)) => report,
            Err(Stop::Time(report) | Stop::Memory(report)) => {
                self.forget_queued();
                report
            }
            Err(Stop::Interrupted) => {
                self.forget_queued();
                // The terminal showed the key.
                self.state.in_line.set(true);
                "Interrupted".to_string()
            }
            Err(Stop::Unsettled) => "Nothing is left that could end this await".to_string(),
        };
        self.report(&report)?;
        self.settle_or_stop()
    }

    /// [`Self::settle`], with what had to be stopped reported as well.
    fn settle_or_stop(&mut self) -> Result<(), Stop> {
        match self.settle() {
            result @ (Ok(()) | Err(Stop::Exit(_))) => result,
            stopped => self.survive(stopped),
        }
    }

    fn report(&mut self, text: &str) -> Result<(), Stop> {
        self.end_line()?;
        self.guarded(|_, state| Ok(state.write(Stream::Err, format!("{text}\n").as_bytes())?))
    }

    /// Prints the value of an input and sets `_` to it.
    fn show(&mut self, value: &Rooted) -> Result<(), Stop> {
        self.end_line()?;
        self.guarded(|rt, state| {
            let mut text = state.inspect(rt, &value.value(), &InspectOptions::default())?;
            text.push('\n');
            state.write(Stream::Out, text.as_bytes())?;
            Ok(())
        })?;
        self.remember(value)
    }

    fn remember(&mut self, value: &Rooted) -> Result<(), Stop> {
        if self.prompt.underscore_taken {
            return Ok(());
        }
        let last = self.prompt.last.clone();
        let taken = self.guarded(|rt, _| {
            let global = rt.global_object();
            let key = rt.key("_");
            let current = rt.get(global, key)?;
            let expected = last.as_ref().map(Rooted::value).unwrap_or_default();
            if !rt.same_value(&current, &expected) {
                return Ok(true);
            }
            rt.create_data_property(global, key, value.value())?;
            Ok(false)
        })?;
        self.prompt.underscore_taken = taken;
        self.prompt.last = (!taken).then(|| value.clone());
        Ok(())
    }
}

/// Whether an input is an object literal rather than a block, if it can be both.
fn is_literal(source: &str) -> bool {
    source.trim_start().starts_with('{') && !source.trim_end().ends_with(';')
}

/// The ways to read an input, best first: the text, and whether it may await.
fn variants(source: &str) -> Vec<(String, bool)> {
    let mut texts = Vec::new();
    if is_literal(source) {
        // (The line break ends a comment.)
        texts.push(format!("({source}\n)"));
    }
    texts.push(source.to_string());
    let awaits = source.contains("await");
    texts
        .iter()
        .filter(|_| awaits)
        .map(|text| (text.clone(), true))
        .chain(texts.iter().map(|text| (text.clone(), false)))
        .collect()
}
