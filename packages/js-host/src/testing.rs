//! `node --test`: the options of the test runner, and running files of tests. The runner itself is
//! JavaScript, in `builtins/internal/test`.

use bmux_js::Value;

use crate::host::{Host, Stop};

/// The variable by which a run of tests gives the program for a file its options.
const VARIABLE: &str = "BMUX_JS_TEST";
/// What is between them there.
const SEPARATOR: char = '\u{1f}';

/// Takes the options out of `env` that a run of tests gave this program: names and values in turn.
pub fn inherited_test_options(env: &mut Vec<(String, String)>) -> Vec<String> {
    let Some(at) = env.iter().position(|(name, _)| name == VARIABLE) else {
        return Vec::new();
    };
    let (_, text) = env.remove(at);
    text.split(SEPARATOR).map(str::to_string).collect()
}

impl Host {
    /// Sets what `node:test` goes by: the names of Node's options and their values in turn.
    pub fn set_test_options(&mut self, options: Vec<String>) {
        self.state.test_options.replace(options);
    }

    /// Runs the files of tests that `patterns` stand for, or those that are named as Node wants,
    /// each in a program of its own.
    ///
    /// # Errors
    ///
    /// * The run ends early (see [`Stop`]).
    pub fn run_tests(&mut self, patterns: &[String]) -> Result<(), Stop> {
        let started = self.guarded(|rt, state| {
            let module = state.builtin(rt, "internal/test/files")?;
            let key = rt.key("command");
            let command = rt.get_v(&module, key)?;
            let command = rt.root_table().root(command);
            let patterns = patterns.iter().map(|one| rt.string_value(one)).collect();
            let patterns = Value::Object(rt.new_array(patterns));
            rt.call_function(&command.value(), &Value::Undefined, &[patterns])?;
            Ok(())
        });
        match started {
            Ok(()) | Err(Stop::Handled) => self.run_event_loop(),
            Err(stop) => Err(stop),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_options_of_a_run_are_taken_out_of_the_environment() {
        let pair = |name: &str, value: &str| (name.to_string(), value.to_string());
        let mut env = vec![
            pair("A", "1"),
            pair(VARIABLE, "--test-file\u{1f}\u{1f}--x\u{1f}y"),
        ];
        assert_eq!(
            inherited_test_options(&mut env),
            ["--test-file", "", "--x", "y"]
        );
        assert_eq!(env, [pair("A", "1")]);
        assert_eq!(inherited_test_options(&mut env), [""; 0]);
    }
}
