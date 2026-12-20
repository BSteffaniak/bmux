//! Performance smoke benchmarks. Run with:
//!
//! ```sh
//! cargo test -p bmux_js --release --test perf_smoke -- --ignored --nocapture
//! ```

use std::time::Instant;

use bmux_js::{Runtime, RuntimeOptions};

fn bench(name: &str, src: &str, expected: &str) {
    let mut rt = Runtime::new(RuntimeOptions::default());
    let t0 = Instant::now();
    let v = rt.eval_script(src, name).expect("benchmark script");
    let dt = t0.elapsed();
    let got = rt.display_value(&v);
    assert_eq!(got, expected, "{name}");
    println!("{name:<24} {:>8.1} ms", dt.as_secs_f64() * 1000.0);
}

#[test]
#[ignore = "benchmark"]
fn perf_smoke() {
    bench(
        "fib(27)",
        "function fib(n) { return n < 2 ? n : fib(n - 1) + fib(n - 2) } fib(27)",
        "196418",
    );
    bench(
        "object property loop",
        "var o = {x: 0, y: 1}; for (var i = 0; i < 1000000; i++) { o.x = o.x + o.y } o.x",
        "1000000",
    );
    bench(
        "string building",
        "var s = ''; for (var i = 0; i < 100000; i++) { s += 'ab' } s.length",
        "200000",
    );
    bench(
        "array push + reduce",
        "var a = []; for (var i = 0; i < 300000; i++) a.push(i); a.reduce((x, y) => x + y, 0)",
        "44999850000",
    );
    bench(
        "closures + calls",
        "function mk(k) { return x => x + k } var f = mk(2), t = 0; for (var i = 0; i < 500000; i++) t = f(t); t",
        "1000000",
    );
    bench(
        "regexp + json",
        "var n = 0; for (var i = 0; i < 2000; i++) { n += JSON.parse(JSON.stringify({a: [i, 'x' + i]})).a[1].replace(/x(\\d+)/, '$1').length } n",
        "6890",
    );
}
