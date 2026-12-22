//! `QuickJS` (through rquickjs) on the same test262 bundle `bmux_js` is gated
//! on (`packages/js/tests/test262.bundle.gz`), so the Track C switch gate can
//! compare pass rates on identical tests with the same harness rules
//! (`includes`, `flags`, `negative`, strict and sloppy runs).
//!
//! ```sh
//! cargo test --release -p bmux_web_api --features quickjs --test test262_quickjs -- --all
//! cargo test --release -p bmux_web_api --features quickjs --test test262_quickjs -- --filter built-ins/JSON --verbose
//! ```
//!
//! Without `--all` or `--filter` it does nothing, so plain `cargo test`
//! stays fast.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use rquickjs::context::EvalOptions;
use rquickjs::function::Rest;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::prelude::Coerced;
use rquickjs::promise::PromiseState;
use rquickjs::{ArrayBuffer, Context, Ctx, Function, Module, Object, Runtime, Value};

const BUNDLE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../js/tests/test262.bundle.gz");

#[derive(Debug, Default)]
struct Meta {
    includes: Vec<String>,
    flags: BTreeSet<String>,
    negative_phase: Option<String>,
    negative_type: Option<String>,
}

fn parse_list(value: &str) -> Vec<String> {
    let v = value.trim();
    let v = v
        .strip_prefix('[')
        .and_then(|v| v.strip_suffix(']'))
        .unwrap_or(v);
    v.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// The YAML front matter fields the runner needs (the same subset the
/// `bmux_js` runner reads).
fn parse_meta(src: &str) -> Meta {
    let mut meta = Meta::default();
    let Some(start) = src.find("/*---") else {
        return meta;
    };
    let Some(end) = src[start..].find("---*/") else {
        return meta;
    };
    let yaml = &src[start + 5..start + end];
    let mut current_list: Option<&str> = None;
    let mut in_negative = false;
    for line in yaml.lines() {
        let trimmed = line.trim();
        if let Some(item) = trimmed.strip_prefix("- ") {
            match current_list {
                Some("includes") => meta.includes.push(item.trim().to_string()),
                Some("flags") => {
                    meta.flags.insert(item.trim().to_string());
                }
                _ => {}
            }
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if in_negative && indented {
            match key {
                "phase" => meta.negative_phase = Some(value.to_string()),
                "type" => meta.negative_type = Some(value.to_string()),
                _ => {}
            }
            continue;
        }
        if indented {
            continue;
        }
        in_negative = key == "negative";
        current_list = None;
        match key {
            "includes" | "flags" | "features" => {
                if value.is_empty() {
                    current_list = Some(match key {
                        "includes" => "includes",
                        "flags" => "flags",
                        _ => "features",
                    });
                } else {
                    let items = parse_list(value);
                    match key {
                        "includes" => meta.includes = items,
                        "flags" => meta.flags = items.into_iter().collect(),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    meta
}

fn load_bundle() -> Vec<(String, String)> {
    let gz = std::fs::read(BUNDLE).unwrap_or_else(|e| panic!("{BUNDLE}: {e}"));
    let raw =
        switchy_deflate::decompress(switchy_deflate::Format::Gzip, &gz, 1 << 30).expect("bundle");
    let mut out = Vec::new();
    let mut i = 0;
    let take = |i: &mut usize| -> Vec<u8> {
        let n = u32::from_le_bytes(raw[*i..*i + 4].try_into().expect("length")) as usize;
        let v = raw[*i + 4..*i + 4 + n].to_vec();
        *i += 4 + n;
        v
    };
    while i < raw.len() {
        let name = String::from_utf8(take(&mut i)).expect("path");
        let data = String::from_utf8(take(&mut i)).expect("utf-8 test source");
        out.push((name, data));
    }
    out
}

fn resolve(dir: &str, spec: &str) -> String {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for p in spec.split('/') {
        match p {
            "." | "" => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    parts.join("/")
}

fn group_of(rel: &str) -> String {
    rel.split('/').skip(1).take(2).collect::<Vec<_>>().join("/")
}

type Files = Rc<BTreeMap<String, String>>;

struct FileResolver;

impl Resolver for FileResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        let dir = base.rsplit_once('/').map_or("", |(d, _)| d);
        Ok(resolve(dir, name))
    }
}

struct FileLoader(Files);

impl Loader for FileLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let source = self
            .0
            .get(name)
            .cloned()
            .ok_or_else(|| rquickjs::Error::new_loading(name))?;
        Module::declare(ctx.clone(), name, source)
    }
}

/// The thrown value's constructor name (`TypeError`, `Test262Error`, ...).
fn error_name<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> String {
    let _ = ctx;
    value
        .as_object()
        .and_then(|o| o.get::<_, Object>("constructor").ok())
        .and_then(|c| c.get::<_, String>("name").ok())
        .unwrap_or_default()
}

/// Installs `print` and the `$262` host object.
fn install_host<'js>(ctx: &Ctx<'js>, printed: &Rc<RefCell<Vec<String>>>) -> rquickjs::Result<()> {
    let globals = ctx.globals();
    let sink = Rc::clone(printed);
    globals.set(
        "print",
        Function::new(ctx.clone(), move |args: Rest<Coerced<String>>| {
            let line: Vec<String> = args.0.into_iter().map(|a| a.0).collect();
            sink.borrow_mut().push(line.join(" "));
        })?,
    )?;
    let host = Object::new(ctx.clone())?;
    host.set(
        "evalScript",
        Function::new(ctx.clone(), |ctx: Ctx<'js>, source: String| {
            let mut options = EvalOptions::default();
            options.global = true;
            options.strict = false;
            ctx.eval_with_options::<Value, _>(source, options)
        })?,
    )?;
    host.set(
        "gc",
        Function::new(ctx.clone(), |ctx: Ctx<'js>| ctx.run_gc())?,
    )?;
    host.set(
        "detachArrayBuffer",
        Function::new(ctx.clone(), |mut buffer: ArrayBuffer<'js>| buffer.detach())?,
    )?;
    host.set("global", globals.clone())?;
    host.set("agent", Object::new(ctx.clone())?)?;
    globals.set("$262", host)?;
    Ok(())
}

/// Runs every pending job; the first job failure's error name, if any.
fn run_jobs(context: &Context) -> Option<String> {
    context.with(|ctx| match ctx.drain_jobs() {
        Ok(()) => None,
        Err(error) => {
            let value = error
                .into_value(&ctx)
                .unwrap_or_else(|_| Value::new_undefined(ctx.clone()));
            Some(error_name(&ctx, &value))
        }
    })
}

fn run_test(src: &str, meta: &Meta, strict: bool, files: &Files, path: &str) -> bool {
    let module = meta.flags.contains("module");
    let is_async = meta.flags.contains("async");
    let raw = meta.flags.contains("raw");
    let Ok(runtime) = Runtime::new() else {
        return false;
    };
    runtime.set_memory_limit(512 * 1024 * 1024);
    runtime.set_max_stack_size(4 * 1024 * 1024);
    let deadline = Instant::now() + Duration::from_secs(20);
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= deadline)));
    runtime.set_loader(FileResolver, FileLoader(Rc::clone(files)));
    let Ok(context) = Context::full(&runtime) else {
        return false;
    };
    let printed = Rc::new(RefCell::new(Vec::new()));
    let include = |name: &str| {
        files
            .get(&format!("harness/{name}"))
            .cloned()
            .unwrap_or_default()
    };
    // Ok(()) or Err(error name) for the test body.
    let outcome: Result<(), String> = context
        .with(|ctx| {
            install_host(&ctx, &printed).map_err(|_| "host".to_string())?;
            if !raw {
                let mut prelude = include("assert.js");
                prelude.push('\n');
                prelude.push_str(&include("sta.js"));
                if is_async {
                    prelude.push('\n');
                    prelude.push_str(&include("doneprintHandle.js"));
                }
                for inc in &meta.includes {
                    prelude.push('\n');
                    prelude.push_str(&include(inc));
                }
                if ctx.eval::<Value, _>(prelude).is_err() {
                    return Err("harness".to_string());
                }
            }
            let thrown = |ctx: &Ctx<'_>| {
                let value = ctx.catch();
                error_name(ctx, &value)
            };
            if module {
                let declared = Module::declare(ctx.clone(), path, src.to_string())
                    .map_err(|_| thrown(&ctx))?;
                let (_, promise) = declared.eval().map_err(|_| thrown(&ctx))?;
                Ok(Some(promise.into_value()))
            } else {
                let code = if strict {
                    format!("'use strict';\n{src}")
                } else {
                    src.to_string()
                };
                let mut options = EvalOptions::default();
                options.global = true;
                options.strict = false;
                ctx.eval_with_options::<Value, _>(code, options)
                    .map(|_| None)
                    .map_err(|_| thrown(&ctx))
            }
            .map(|promise: Option<Value<'_>>| {
                promise.map(|p| rquickjs::Persistent::save(&p.ctx().clone(), p))
            })
        })
        .and_then(|promise| {
            if let Some(name) = run_jobs(&context) {
                return Err(name);
            }
            if let Some(promise) = promise {
                return context.with(|ctx| {
                    let value = promise.restore(&ctx).map_err(|_| "restore".to_string())?;
                    let Some(promise) = value.as_promise() else {
                        return Ok(());
                    };
                    match promise.state() {
                        PromiseState::Rejected => {
                            let reason = promise
                                .result::<Value>()
                                .and_then(Result::err)
                                .map(|_| ctx.catch())
                                .unwrap_or_else(|| Value::new_undefined(ctx.clone()));
                            Err(error_name(&ctx, &reason))
                        }
                        _ => Ok(()),
                    }
                });
            }
            Ok(())
        });
    match (&meta.negative_phase, outcome) {
        (Some(_), Err(name)) => meta.negative_type.as_deref() == Some(name.as_str()),
        (Some(_), Ok(())) | (None, Err(_)) => false,
        (None, Ok(())) => {
            if is_async {
                let out = printed.borrow();
                out.iter().any(|l| l.contains("Test262:AsyncTestComplete"))
                    && !out.iter().any(|l| l.contains("Test262:AsyncTestFailure"))
            } else {
                true
            }
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let all = args.iter().any(|a| a == "--all");
    let verbose = args.iter().any(|a| a == "--verbose");
    let filter = args
        .iter()
        .position(|a| a == "--filter")
        .and_then(|at| args.get(at + 1))
        .cloned();
    // A test runner listing tests (`--list`, as nextest does) gets none: this harness runs
    // only on request. Any other output breaks the runner's listing.
    if args.iter().any(|a| a == "--list") {
        return;
    }
    if !all && filter.is_none() {
        println!("test262_quickjs: pass --all or --filter <path>");
        return;
    }
    if !Path::new(BUNDLE).exists() {
        println!("test262_quickjs: no bundle at {BUNDLE}");
        return;
    }
    let bundle = load_bundle();
    let order: Vec<String> = bundle
        .iter()
        .map(|(p, _)| p.clone())
        .filter(|p| p.starts_with("test/") && !p.contains("_FIXTURE"))
        .collect();
    let files: Files = Rc::new(bundle.into_iter().collect());
    let mut groups: BTreeMap<String, (u32, u32)> = BTreeMap::new();
    let started = Instant::now();
    for rel in &order {
        if filter.as_ref().is_some_and(|f| !rel.contains(f.as_str())) {
            continue;
        }
        let src = files.get(rel).cloned().unwrap_or_default();
        let meta = parse_meta(&src);
        let modes: &[bool] = if meta.flags.contains("module")
            || meta.flags.contains("raw")
            || meta.flags.contains("noStrict")
        {
            &[false]
        } else if meta.flags.contains("onlyStrict") {
            &[true]
        } else {
            &[false, true]
        };
        let pass = modes.iter().all(|&strict| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_test(&src, &meta, strict, &files, rel)
            }))
            .unwrap_or(false)
        });
        let group = groups.entry(group_of(rel)).or_default();
        if pass {
            group.0 += 1;
        } else {
            group.1 += 1;
            if verbose {
                println!("FAIL {rel}");
            }
        }
    }
    let (mut passed, mut failed) = (0, 0);
    for (group, (p, f)) in &groups {
        passed += p;
        failed += f;
        let total = p + f;
        println!(
            "{group:<45} {p:>6} / {total:<6} {:>6.1}%",
            f64::from(*p) * 100.0 / f64::from(total.max(1))
        );
    }
    let total = passed + failed;
    println!(
        "{:<45} {passed:>6} / {total:<6} {:>6.1}%",
        "TOTAL",
        f64::from(passed) * 100.0 / f64::from(total.max(1))
    );
    println!("elapsed: {:.1}s", started.elapsed().as_secs_f64());
}
