//! CSP string compilation (`'unsafe-eval'`, HostEnsureCanCompileStrings), violation event
//! targets and source positions, and Trusted Types, on both script engines.

#![cfg(all(
    any(feature = "bmux_js", feature = "quickjs"),
    any(feature = "simulator", feature = "native")
))]

use std::time::Duration;

use bmux_html::models::{NetworkPolicy, PagePolicy, ScriptPolicy, Viewport};
use bmux_html::{DocumentResponse, HtmlEngine};

fn engines() -> Vec<HtmlEngine> {
    vec![
        #[cfg(feature = "simulator")]
        HtmlEngine::simulator(),
        #[cfg(feature = "native")]
        HtmlEngine::native(),
    ]
}

fn run(engine: &HtmlEngine, source: &str, csp: &[(&str, &str)]) -> bmux_html::Document {
    let headers = csp
        .iter()
        .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
        .collect();
    let document = engine
        .load_response(
            source,
            Some("https://page.test/doc"),
            PagePolicy {
                script: ScriptPolicy::On,
                network: NetworkPolicy::Allow {
                    hosts: std::collections::BTreeSet::new(),
                },
                ..PagePolicy::default()
            },
            &DocumentResponse::new(200, headers),
        )
        .unwrap();
    let _ = document.layout(Viewport::new(40, 10));
    for frame in 1..=5 {
        document.tick(Duration::from_millis(frame * 16)).unwrap();
    }
    document
}

/// Violations as `directive|blocked|sample|target|disposition` lines.
const LISTENER: &str = r#"<script nonce="n">
window.events = [];
window.positions = [];
document.addEventListener("securitypolicyviolation", (e) => {
  events.push([e.effectiveDirective, e.blockedURI, e.sample, e.target.nodeName, e.disposition].join("|"));
  positions.push(e.sourceFile + ":" + e.lineNumber);
});
</script>"#;

fn evaluate(document: &bmux_html::Document, script: &str) -> String {
    document
        .evaluate(script)
        .unwrap_or_else(|e| format!("error: {}", e.message))
}

#[test]
fn eval_is_refused_by_an_enforced_policy_and_direct_eval_keeps_its_scope() {
    for engine in engines() {
        let document = run(
            &engine,
            &format!("<body>{LISTENER}</body>"),
            &[("Content-Security-Policy", "script-src 'nonce-n'")],
        );
        assert_eq!(
            evaluate(
                &document,
                "(() => { try { eval('1'); return 'ran'; } catch (e) { return e.name; } })()"
            ),
            "EvalError"
        );
        assert_eq!(
            evaluate(
                &document,
                "(() => { try { new Function('return 1'); return 'ran'; } catch (e) { return e.name; } })()"
            ),
            "EvalError"
        );
        let allowed = run(
            &engine,
            "<body></body>",
            &[(
                "Content-Security-Policy",
                "script-src 'unsafe-eval' 'unsafe-inline'",
            )],
        );
        assert_eq!(
            evaluate(
                &allowed,
                "(function () { var x = 41; return eval('x + 1'); })()"
            ),
            "42"
        );
        assert_eq!(evaluate(&allowed, "eval({ a: 1 }).a"), "1");
    }
}

/// Report-only `'unsafe-eval'` violations are reported through the engine's compile hook,
/// with the calling script's position (QuickJS has no hook: its eval is only guarded
/// once a policy blocks it).
#[cfg(feature = "bmux_js")]
#[test]
fn report_only_eval_is_reported_with_its_position() {
    for engine in engines() {
        let document = run(
            &engine,
            &format!(
                "<body>{LISTENER}<script nonce=\"n\">\nwindow.value =\n  eval('6 * 7');\n</script></body>"
            ),
            &[(
                "Content-Security-Policy-Report-Only",
                "script-src 'nonce-n'",
            )],
        );
        assert_eq!(evaluate(&document, "String(window.value)"), "42");
        let events = evaluate(&document, "events.join('\\n')");
        assert!(
            events.contains("script-src|eval||#document|report"),
            "{events}"
        );
        let positions = evaluate(&document, "positions.join('\\n')");
        assert!(
            positions
                .lines()
                .any(|p| p.starts_with("https://page.test/doc") && !p.ends_with(":0")),
            "{positions}"
        );
    }
}

#[test]
fn violations_of_inline_content_fire_at_the_element() {
    for engine in engines() {
        let document = run(
            &engine,
            &format!(
                "<body>{LISTENER}<div id=d onclick=\"x()\"></div><style>p {{}}</style>\
                 <script>window.blocked = 1;</script></body>"
            ),
            &[(
                "Content-Security-Policy",
                "script-src 'nonce-n'; style-src 'none'",
            )],
        );
        // The handler attribute is checked when it compiles.
        let _ = evaluate(&document, "document.getElementById('d').onclick; 1");
        document.tick(Duration::from_millis(200)).unwrap();
        let events = evaluate(&document, "events.join('\\n')");
        for expected in [
            "script-src-elem|inline||SCRIPT|enforce",
            "script-src-attr|inline||DIV|enforce",
        ] {
            assert!(events.contains(expected), "{engine:?}: {events}");
        }
        #[cfg(feature = "native")]
        if format!("{engine:?}").contains("Native") {
            assert!(
                events.contains("style-src-elem|inline||STYLE|enforce"),
                "{events} {:?}",
                document.take_console()
            );
        }
    }
}

const TT: &str = "require-trusted-types-for 'script'; trusted-types app default";

#[test]
fn trusted_types_guard_html_sinks_and_policies_make_values() {
    for engine in engines() {
        let document = run(
            &engine,
            &format!("<body>{LISTENER}<div id=t></div></body>"),
            &[("Content-Security-Policy", TT)],
        );
        let out = evaluate(
            &document,
            r#"(() => {
  const el = document.getElementById("t");
  const out = [];
  try { el.innerHTML = "<b>raw</b>"; out.push("assigned"); } catch (e) { out.push(e.name); }
  const app = trustedTypes.createPolicy("app", { createHTML: (s) => s.replace(/<script/g, "") });
  const html = app.createHTML("<i>ok</i>");
  el.innerHTML = html;
  out.push(el.innerHTML, html instanceof TrustedHTML, trustedTypes.isHTML(html), String(html));
  try { trustedTypes.createPolicy("other", {}); } catch (e) { out.push("other " + e.name); }
  try { new TrustedHTML(); } catch (e) { out.push("ctor " + e.name); }
  try { document.write("<p>"); } catch (e) { out.push("write " + e.name); }
  try { setTimeout("window.ran = 1", 0); } catch (e) { out.push("timer " + e.name); }
  try { el.insertAdjacentHTML("beforeend", "<u>"); } catch (e) { out.push("adjacent " + e.name); }
  const s = document.createElement("script");
  try { s.src = "https://cdn.test/x.js"; } catch (e) { out.push("src " + e.name); }
  try { s.text = "1"; } catch (e) { out.push("text " + e.name); }
  try { el.setAttribute("onclick", "1"); } catch (e) { out.push("attr " + e.name); }
  el.setAttribute("title", "plain strings elsewhere");
  return out.join(",");
})()"#,
        );
        assert_eq!(
            out,
            "TypeError,<i>ok</i>,true,true,<i>ok</i>,other TypeError,ctor TypeError,\
             write TypeError,timer TypeError,adjacent TypeError,src TypeError,text TypeError,\
             attr TypeError",
            "{engine:?}"
        );
        document.tick(Duration::from_millis(100)).unwrap();
        let events = evaluate(&document, "events.join('\\n')");
        assert!(
            events.contains(
                "require-trusted-types-for|trusted-types-sink|Element innerHTML|<b>raw</b>|#document|enforce"
            ),
            "{events}"
        );
        assert!(
            events.contains("trusted-types|trusted-types-policy|other|#document|enforce"),
            "{events}"
        );
    }
}

#[test]
fn the_default_policy_converts_strings_and_report_only_reports() {
    for engine in engines() {
        let document = run(
            &engine,
            &format!("<body>{LISTENER}<div id=t></div></body>"),
            &[("Content-Security-Policy", TT)],
        );
        let out = evaluate(
            &document,
            r#"(() => {
  trustedTypes.createPolicy("default", {
    createHTML: (s, type, sink) => s.toUpperCase() + "|" + type + "|" + sink,
  });
  const el = document.getElementById("t");
  el.innerHTML = "a";
  let script;
  try { script = eval("1 + 1"); } catch (e) { script = e.name; }
  return [el.textContent, script, trustedTypes.defaultPolicy.name].join(",");
})()"#,
        );
        // No createScript in the default policy: strings for eval are still refused (an
        // EvalError, as HostEnsureCanCompileStrings throws).
        assert_eq!(
            out, "A|TrustedHTML|Element innerHTML,EvalError,default",
            "{engine:?}"
        );

        let report_only = run(
            &engine,
            &format!("<body>{LISTENER}<div id=t></div></body>"),
            &[(
                "Content-Security-Policy-Report-Only",
                "require-trusted-types-for 'script'",
            )],
        );
        assert_eq!(
            evaluate(
                &report_only,
                "document.getElementById('t').innerHTML = '<b>x</b>'; document.getElementById('t').innerHTML"
            ),
            "<b>x</b>"
        );
        report_only.tick(Duration::from_millis(100)).unwrap();
        let events = evaluate(&report_only, "events.join('\\n')");
        assert!(
            events.contains("require-trusted-types-for|trusted-types-sink|Element innerHTML|<b>x</b>|#document|report"),
            "{events}"
        );
    }
}

/// (What it logs is what Chromium logs.)
#[test]
fn trusted_types_guard_what_is_written_to_the_parser() {
    let page = |policy: &str| {
        format!(
            r#"<body><script>
window.log = [];
{policy}
for (const f of ["write", "writeln"]) {{
  try {{ document[f]("<p>bad", "1</p>"); log.push(f + " ok"); }} catch (e) {{ log.push(f + " " + e.name); }}
}}
const mine = trustedTypes.createPolicy("app", {{ createHTML: (s) => s }});
document.write(mine.createHTML("<p>trusted"), mine.createHTML("</p>"));
try {{ document.write(mine.createHTML("<p>a"), "bad</p>"); log.push("mixed ok"); }} catch (e) {{ log.push("mixed " + e.name); }}
</script><p>end</p></body>"#
        )
    };
    let default = r#"trustedTypes.createPolicy("default", { createHTML: (s, type, sink) => {
        log.push([type, sink, s].join("|")); return s.replace(/bad/g, "good");
    } });"#;
    for engine in engines() {
        for (policy, log, shown) in [
            (
                "",
                "write TypeError,writeln TypeError,mixed TypeError",
                "trusted,end",
            ),
            (
                default,
                "TrustedHTML|Document write|<p>bad1</p>,write ok,\
                 TrustedHTML|Document writeln|<p>bad1</p>,writeln ok,\
                 TrustedHTML|Document write|<p>abad</p>,mixed ok",
                "good1,good1,trusted,agood,end",
            ),
        ] {
            let document = run(&engine, &page(policy), &[("Content-Security-Policy", TT)]);
            assert_eq!(evaluate(&document, "log.join()"), log, "{engine:?}");
            assert_eq!(
                evaluate(
                    &document,
                    "[...document.querySelectorAll('p')].map((p) => p.textContent).join()"
                ),
                shown,
                "{engine:?}"
            );
        }
    }
}

/// `eval` of a `TrustedScript` runs its code (HostGetCodeForEval), on the engine with a
/// compile hook.
#[cfg(feature = "bmux_js")]
#[test]
fn eval_runs_trusted_scripts() {
    for engine in engines() {
        let document = run(
            &engine,
            "<body></body>",
            &[(
                "Content-Security-Policy",
                "require-trusted-types-for 'script'; script-src 'unsafe-eval' 'unsafe-inline'",
            )],
        );
        assert_eq!(
            evaluate(
                &document,
                r#"(() => {
  const p = trustedTypes.createPolicy("p", { createScript: (s) => s });
  const out = [eval(p.createScript("6 * 7"))];
  try { eval("1"); } catch (e) { out.push(e.name); }
  out.push(new Function(p.createScript("return 5"))());
  return out.join(",");
})()"#
            ),
            "42,EvalError,5"
        );
    }
}
