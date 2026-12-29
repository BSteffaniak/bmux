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

    /// Runs `code`, which has the module by which a file tells of its tests as `wire`, and
    /// `read(...chunks)`: what a reader of these told and printed, and whether that was all.
    fn read_by_wire(code: &str) {
        const TOOLS: &str = r#"
            const assert = require("assert");
            const { Buffer } = require("buffer");
            const { Reader, toMessage } = wire;
            const passed = (name) => toMessage("test:pass", { name, nesting: 0, details: { type: "test" } });
            const last = (sent) => toMessage("last", { sent });
            function read(...chunks) {
                const told = [];
                let printed = "";
                const reader = new Reader((type, data) => { told.push(data.name ?? type); }, (text) => { printed += text; });
                for (const chunk of chunks) reader.take(Buffer.from(chunk));
                reader.end();
                return [told.join(), printed, reader.isWhole];
            }
        "#;
        let code = format!("{TOOLS}{code}");
        crate::on_script_thread(move || {
            let system = std::rc::Rc::new(crate::NativeSystem::new());
            let options = crate::HostOptions {
                directory: std::env::temp_dir(),
                ..crate::HostOptions::default()
            };
            let mut host = Host::new(system, &options);
            let given = host.guarded(|rt, state| {
                let module = state.builtin(rt, "internal/test/wire")?;
                let module = rt.root_table().root(module);
                let set = rt.eval_script("(wire) => { globalThis.wire = wire; }", "[test]")?;
                rt.call_function(&set, &Value::Undefined, &[module.value()])?;
                Ok(())
            });
            assert_eq!(given, Ok(()));
            assert_eq!(host.run_code(&code), Ok(()));
        });
    }

    #[test]
    fn messages_come_whole_however_they_are_cut() {
        read_by_wire(
            r#"
            const all = Buffer.from(`a\u00e9${passed("\u00fc \x1b[1m")}b\x1b[31mc${last(1)}\x1b_d`);
            const expected = ["\u00fc \x1b[1m", "a\u00e9b\x1b[31mc\x1b_d", true];
            assert.deepStrictEqual(read(all), expected);
            assert.deepStrictEqual(read(...Array.from(all, (byte) => [byte])), expected);
            for (let at = 0; at <= all.length; at++) {
                assert.deepStrictEqual(read(all.subarray(0, at), all.subarray(at)), expected, `${at}`);
            }
            "#,
        );
    }

    #[test]
    fn what_is_no_message_is_output() {
        read_by_wire(
            r#"
            const START = "\x1b_bmux-test:", END = "\x1b\\";
            const measured = (text) => `${START}${Buffer.byteLength(text)}:${text}${END}`;
            const good = passed("good");
            for (const rubbish of [
                `${START}${END}`,
                `${START}rubbish${END}`,
                `${START}2:{}`,
                `${START}\x1b[31mred`,
                measured("{"),
                measured("null"),
                measured("[]"),
                measured('["test:pass"]'),
                measured('["test:pass",null]'),
                measured('["test:pass",[]]'),
                measured('["test:pass",{}]'),
                measured('["test:pass",{"name":"x","nesting":0}]'),
                measured('["test:fail",{"name":"x","nesting":0,"details":{"error":["s","AAAA"]}}]'),
                measured('["test:fail",{"name":"x","nesting":0,"details":{"error":5}}]'),
                measured('["test:other",{"name":"x","nesting":0}]'),
                measured('["toString",{}]'),
                measured('["test:summary",{"counts":{}}]'),
                good.replace("good", "go printed od"),
                good.replace("good", "go\nod"),
            ]) {
                const all = `${rubbish}${good}after${last(1)}`;
                assert.deepStrictEqual(read(all), ["good", `${rubbish}after`, true], JSON.stringify(rubbish));
                assert.deepStrictEqual(read(...Buffer.from(all).toString("latin1").split("")), ["good", `${rubbish}after`, true]);
            }
            "#,
        );
    }

    #[test]
    fn a_lost_message_is_noticed() {
        read_by_wire(
            r#"
            const [one, two] = [passed("one"), passed("two")];
            const summary = (tests) => toMessage("test:summary", { counts: { tests, suites: 0 } });
            const cut = one.slice(0, 40);
            assert.deepStrictEqual(read(cut, two, last(2)), ["two", cut, false]);
            assert.deepStrictEqual(read(one, two, last(2)), ["one,two", "", true]);
            // The start of the next one goes on in the next bytes.
            assert.deepStrictEqual(read(`${cut}\x1b`, two.slice(1), last(2)), ["two", cut, false]);
            assert.deepStrictEqual(read(one, cut), ["one", cut, false]);
            assert.deepStrictEqual(read(cut), ["", cut, false]);
            // Without the last message, the summary counts.
            assert.deepStrictEqual(read(one, summary(1)), ["one,test:summary", "", true]);
            assert.deepStrictEqual(read(one, summary(2)), ["one,test:summary", "", false]);
            // A file without tests.
            assert.deepStrictEqual(read("text"), ["", "text", true]);
            "#,
        );
    }
}
