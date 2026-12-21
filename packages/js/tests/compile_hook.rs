//! The host's compile hook (HostEnsureCanCompileStrings / HostGetCodeForEval): it sees every
//! `eval` and function constructor, can refuse them, and can supply the code an object
//! stands for (Trusted Types' `TrustedScript`), without wrapping `eval`, so direct eval
//! keeps its scope.

use std::rc::Rc;

use bmux_js::{CompileKind, CompileRequest, Runtime, RuntimeOptions, Value};

/// A runtime whose hook asks the page's `host(code, kind, args)`: it returns the code to
/// run (or undefined to leave `eval`'s argument alone) and throws to refuse.
fn runtime() -> Runtime {
    let mut rt = Runtime::new(RuntimeOptions::default());
    rt.set_compile_hook(Some(Rc::new(
        |rt: &mut Runtime, request: &CompileRequest<'_>| {
            let global = rt.global_object();
            let key = rt.key("host");
            let host = rt.get_v(&Value::Object(global), key)?;
            let kind = match request.kind {
                CompileKind::DirectEval => "direct",
                CompileKind::IndirectEval => "indirect",
                CompileKind::Function(_) => "function",
            };
            let args = Value::Object(rt.new_array(request.args.to_vec()));
            let kind = rt.string_value(kind);
            let code = match request.kind {
                CompileKind::Function(_) => rt.string_value(request.source),
                _ => request.code.clone(),
            };
            let result = rt.call(&host, &Value::Undefined, &[code, kind, args])?;
            Ok(match result {
                Value::String(code) => Some(code),
                _ => None,
            })
        },
    )));
    rt
}

fn eval(src: &str) -> String {
    let mut rt = runtime();
    match rt.eval_script(src, "test.js") {
        Ok(v) => rt.display_value(&v),
        Err(e) => format!("error: {e}"),
    }
}

const HOST: &str = r#"
var seen = [];
function host(code, kind, args) {
  seen.push(kind);
  if (typeof code === "object" && code !== null && "trusted" in code) return code.trusted;
  if (typeof code !== "string") return undefined;
  if (code.includes("refuse")) throw new EvalError("refused: " + kind);
  return code;
}
"#;

#[test]
fn direct_eval_keeps_its_scope_and_the_hook_sees_it() {
    assert_eq!(
        eval(&format!(
            "{HOST} (function () {{ var x = 41; return eval('x + 1'); }})() + ' ' + seen"
        )),
        "42 direct"
    );
    assert_eq!(
        eval(&format!("{HOST} var e = eval; e('1 + 1') + ' ' + seen")),
        "2 indirect"
    );
}

#[test]
fn the_hook_refuses_and_supplies_code() {
    assert_eq!(
        eval(&format!(
            "{HOST} try {{ eval('refuse()') }} catch (e) {{ e.name + ': ' + e.message }}"
        )),
        "EvalError: refused: direct"
    );
    assert_eq!(
        eval(&format!(
            "{HOST} try {{ Function('a', 'return refuse') }} catch (e) {{ e.message }}"
        )),
        "refused: function"
    );
    // An object the host recognizes is code; any other non-string is returned as is.
    assert_eq!(eval(&format!("{HOST} eval({{ trusted: '6 * 7' }})")), "42");
    assert_eq!(eval(&format!("{HOST} var o = {{}}; eval(o) === o")), "true");
    assert_eq!(
        eval(&format!(
            "{HOST} new Function('a', 'b', 'return a + b')(2, 3) + ' ' + seen"
        )),
        "5 function"
    );
}
