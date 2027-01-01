//! What `crypto` promises beyond Node's output, which `corpus` compares: where random bytes come
//! from, that secrets are not shown, and what unfinished work takes.

mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use bmux_js_host::Limits;
use support::{ROOT, WITHOUT_RANDOM, run_code, run_with};

/// Nothing goes on with bytes from elsewhere.
#[test]
fn without_random_bytes_there_is_an_error() {
    let argv = vec!["bmux".to_string(), WITHOUT_RANDOM.to_string()];
    let code = r#"
        const c = require("crypto");
        const all = {
            bytes: () => c.randomBytes(8),
            later: () => c.randomBytes(8, () => console.log("called")),
            fill: () => c.randomFillSync(Buffer.alloc(8)),
            fillLater: () => c.randomFill(Buffer.alloc(8), () => console.log("called")),
            int: () => c.randomInt(10),
            uuid: () => c.randomUUID(),
            uuidAlone: () => c.randomUUID({ disableEntropyCache: true }),
            uuid7: () => c.randomUUIDv7(),
            web: () => crypto.getRandomValues(new Uint8Array(8)),
            webId: () => crypto.randomUUID(),
        };
        for (let round = 0; round < 2; round++) for (const [name, act] of Object.entries(all)) {
            let made;
            try { made = act(); } catch (error) {
                if (error.message === "The system has no random bytes: none today") continue;
                made = error;
            }
            console.log(name, made);
        }
        console.log("done");
    "#;
    let run = run_with(Limits::default(), argv, |host| host.run_code(code));
    assert_eq!((run.out.as_str(), run.err.as_str()), ("done\n", ""));
}

#[test]
fn secrets_are_not_shown() {
    let run = run_code(
        r#"
        const c = require("crypto"), { inspect } = require("util");
        const number = 86753094, text = "hunter2hunter2", none = () => {};
        const shown = [];
        const look = (value) => {
            shown.push(inspect(value, { showHidden: true, depth: 9, getters: true }), String(value), JSON.stringify(value) ?? "");
            if (value instanceof Error) shown.push(value.message, value.stack);
        };
        let errors = 0;
        const refused = (act) => { try { look(act()); console.log("not refused", act); } catch (error) { errors++; look(error); } };
        for (const secret of [number, BigInt(number), Symbol(number)]) {
            refused(() => c.pbkdf2Sync(secret, "salt", 1, 8, "sha256"));
            refused(() => c.pbkdf2(secret, "salt", 1, 8, "sha256", none));
            refused(() => c.scryptSync(secret, "salt", 8));
            refused(() => c.scrypt(secret, "salt", 8, none));
            refused(() => c.hkdfSync("sha256", secret, "", "", 8));
            refused(() => c.createHmac("sha256", secret));
            refused(() => c.createSecretKey(secret));
        }
        refused(() => c.pbkdf2Sync(text, "salt", 1, 8, "nope"));
        refused(() => c.pbkdf2Sync(text, "salt", 0, 8, "sha256"));
        refused(() => c.scryptSync(text, "salt", 8, { N: 3 }));
        refused(() => c.hkdfSync("nope", text, "", "", 8));
        refused(() => c.createHmac("nope", text));
        refused(() => c.createHmac("sha256", text + "1", { encoding: "hex" }));
        refused(() => c.createSecretKey(text + "1", "hex"));
        const key = c.createSecretKey(text);
        refused(() => key.export({ format: text.length }));
        look(key);
        look({ key });
        look(Object.getOwnPropertyDescriptors(key));
        look(c.createHmac("sha256", text));
        look(c.createHmac("sha256", key).update("data"));
        look(c.createHash("sha256").update(text));
        const all = shown.join("\n");
        const forms = [String(number), text, Buffer.from(text).toString("hex"), Buffer.from(text).toString("base64"), [...Buffer.from(text)].join(", "), "68 75 6e 74"];
        console.log(errors, shown.length > 60, forms.filter((form) => all.includes(form)));
        "#,
        Path::new(ROOT),
    );
    assert_eq!((run.out.as_str(), run.err.as_str()), ("29 true []\n", ""));
}

/// Neither are private keys, in none of their forms.
#[test]
fn private_keys_are_not_shown() {
    let run = run_code(
        r#"
        const c = require("crypto"), { inspect } = require("util");
        const d = "nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A", x = "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo";
        const jwk = { kty: "OKP", crv: "Ed25519", x, d }, key = c.createPrivateKey({ key: jwk, format: "jwk" });
        const pem = key.export({ type: "pkcs8", format: "pem" }), der = key.export({ type: "pkcs8", format: "der" }), base64 = der.toString("base64");
        const password = "hunter2hunter2", none = () => {}, shown = [];
        const look = (value) => {
            shown.push(inspect(value, { showHidden: true, depth: 9, getters: true }), String(value), JSON.stringify(value) ?? "");
            if (value instanceof Error) shown.push(value.message, value.stack, JSON.stringify(Object.entries(value)));
        };
        look(key);
        look([key, Object.getOwnPropertyDescriptors(key), { key }]);
        const sign = c.createSign("sha256");
        let errors = 0;
        const refused = (act) => { try { look(act()); console.log("not refused", act); } catch (error) { errors++; look(error); } };
        refused(() => sign.sign(key));
        look(sign);
        for (const wrong of [pem.slice(30), base64, d, pem.replace("BEGIN", "BEGINN"), pem.replace("MC4C", "MC5C"), der.subarray(1), { key: d, format: "jwk" }, { key: base64, format: "x" }, { key: base64, format: "pem", type: base64.length }, { key: { ...jwk, x: 1 }, format: "jwk" }, { key: { ...jwk, crv: "P-256", kty: "EC" }, format: "jwk" }, { key: { ...jwk, d: `${d}AA` }, format: "jwk" }]) {
            refused(() => c.createPrivateKey(wrong));
            refused(() => c.sign(null, "data", wrong));
        }
        refused(() => c.createPrivateKey({ key: pem, passphrase: 86753094 }));
        refused(() => key.export({ type: "pkcs8", format: "pem", cipher: "aes-256-cbc", passphrase: 86753094 }));
        const locked = key.export({ type: "pkcs8", format: "pem", cipher: "aes-256-cbc", passphrase: "other" });
        refused(() => c.createPrivateKey({ key: locked, passphrase: password }));
        refused(() => key.export({ type: "pkcs8", format: "pem", cipher: "nope", passphrase: password }));
        refused(() => c.createHmac("sha256", key));
        look(structuredClone(key));
        const all = shown.join("\n"), bytes = Buffer.from(d, "base64url");
        const forms = ["86753094", password, d.slice(0, 8), base64.slice(4, 16), base64.slice(-12), bytes.toString("hex", 0, 4), "9d 61 b1 9d", [...bytes.subarray(0, 4)].join(", "), bytes.toString("base64").slice(8, 16)];
        console.log(errors, forms.filter((form) => all.includes(form)));
        "#,
        Path::new(ROOT),
    );
    assert_eq!((run.out.as_str(), run.err.as_str()), ("30 []\n", ""));
}

/// The most memory this process had so far, where the system tells.
fn peak() -> Option<usize> {
    #[allow(clippy::disallowed_methods)] // The memory of the test.
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))?;
    let kib: usize = line.trim().strip_suffix(" kB")?.parse().ok()?;
    Some(kib / 1024)
}

/// Each takes 64 MB, so there is room for two of them at a time, though there are four threads.
/// Work on files does not wait for that.
#[test]
fn keys_under_way_hold_bounded_memory() {
    let before = peak();
    let run = run_code(
        r#"
        const { scrypt } = require("crypto"), order = [];
        const options = { N: 2 ** 16, maxmem: 2 ** 27 };
        for (let i = 0; i < 6; i++) scrypt("password", "salt", 32, options, (error, key) => {
            order.push(error ?? key.toString("hex", 0, 4));
        });
        require("fs").stat(".", (error) => order.push(error ?? "file"));
        process.on("exit", () => console.log(order[0], order.length, new Set(order).size));
        "#,
        Path::new(ROOT),
    );
    assert_eq!((run.out.as_str(), run.err.as_str()), ("file 7 2\n", ""));
    if let (Some(before), Some(after)) = (before, peak()) {
        assert!(after - before < 190, "{} MB more", after - before);
    }
}

/// Half an hour of work or more.
#[test]
fn endless_work_ends_with_the_program() {
    for (code, code_of_exit) in [
        (
            r#"require("crypto").pbkdf2Sync("p", "s", 2 ** 31 - 1, 64, "sha512"); console.log("made")"#,
            None,
        ),
        (
            r#"require("crypto").pbkdf2("p", "s", 2 ** 31 - 1, 64, "sha512", console.log)"#,
            None,
        ),
        (
            r#"require("crypto").pbkdf2("p", "s", 2 ** 31 - 1, 64, "sha512", console.log); process.exit(3)"#,
            Some(3),
        ),
    ] {
        let start = Instant::now();
        let limits = Limits {
            run_time: Some(Duration::from_millis(300)),
            ..Limits::default()
        };
        let run = run_with(limits, vec!["bmux".to_string()], |host| host.run_code(code));
        assert_eq!(run.out, "", "{code}");
        assert_eq!(
            run.err.contains("ran longer than its limit"),
            code_of_exit.is_none(),
            "{code}: {}",
            run.err
        );
        assert!(
            code_of_exit.is_none_or(|wanted| run.code == wanted),
            "{code}"
        );
        assert!(start.elapsed() < Duration::from_secs(10), "{code}");
    }
}
