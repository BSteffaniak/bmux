//! Servers and clients of `tls` and `https`, with certificates made for the run.
//!
//! `secure_cases.txt` holds programs and what Node 24 prints for them with certificates of the same names.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)] // The files and processes of tests.

mod support;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use bmux_js_host::{Access, Limits, Permissions, Ports};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, date_time_ymd};
use support::{ROOT, Run, check, run_in, run_with};

fn limits() -> Limits {
    Limits {
        run_time: Some(Duration::from_secs(60)),
        ..Limits::default()
    }
}

fn argv() -> Vec<String> {
    vec!["bmux".to_string()]
}

struct Signed {
    params: CertificateParams,
    key: KeyPair,
    pem: String,
}

fn signed(name: &str, names: &[&str], by: Option<&Signed>, is_old: bool) -> Signed {
    let names: Vec<_> = names.iter().map(ToString::to_string).collect();
    let mut params = CertificateParams::new(names).unwrap();
    params.distinguished_name.push(DnType::CommonName, name);
    if is_old {
        params.not_before = date_time_ymd(2019, 1, 1);
        params.not_after = date_time_ymd(2020, 1, 1);
    }
    if by.is_none() {
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    }
    let key = KeyPair::generate().unwrap();
    let cert = by.map_or_else(
        || params.self_signed(&key),
        |by| params.signed_by(&key, &Issuer::from_params(&by.params, &by.key)),
    );
    let pem = cert.unwrap().pem();
    Signed { params, key, pem }
}

/// What programs begin with, and the certificate that vouches for the others.
fn tools() -> (String, String) {
    let root = signed("root", &["root.test"], None, false);
    let by = Some(&root);
    let own = signed("own", &["localhost"], None, false);
    let leaf = signed("leaf", &["localhost", "*.any.test", "127.0.0.1"], by, false);
    let other = signed("other", &["other.test"], by, false);
    let client = signed("client", &["client.test"], by, false);
    // The other one that others may be signed by.
    let guest = signed("guest", &["guest.test"], Some(&own), false);
    let old = signed("old", &["localhost"], by, true);
    let all = [
        ("root", &root),
        ("leaf", &leaf),
        ("other", &other),
        ("client", &client),
        ("old", &old),
        ("own", &own),
        ("guest", &guest),
    ];
    let certs: Vec<_> = all
        .iter()
        .map(|(name, one)| {
            let key = one.key.serialize_pem();
            format!("{name}: {{ cert: `{}`, key: `{key}` }}", one.pem)
        })
        .collect();
    let tools = format!(
        "const https = require('https'), tls = require('tls'), certs = {{ {} }};
         const http = require('http'), net = require('net'), events = require('events'), log = console.log;\n",
        certs.join(", ")
    );
    (tools, root.pem)
}

#[test]
fn programs_print_what_node_prints() {
    let (tools, _) = tools();
    check(include_str!("secure_cases.txt"), |program| -> Run {
        let program = format!("{tools}{program}");
        run_with(limits(), argv(), |host| host.run_code(&program))
    });
}

/// Node leaves it to the script, which may not think of it.
#[test]
fn who_says_nothing_is_cut_off() {
    let (tools, _) = tools();
    let program = format!(
        "{tools}
        const server = tls.createServer({{ ...certs.leaf, handshakeTimeout: 30 }}).listen(0, '127.0.0.1', () => {{
            net.connect(server.address().port, '127.0.0.1').on('error', () => {{}}).on('close', () => {{ log('closed'); server.close(); }}).resume();
        }});"
    );
    let run = run_with(limits(), argv(), |host| host.run_code(&program));
    assert_eq!((run.out.as_str(), run.err.as_str()), ("closed\n", ""));
}

#[test]
fn options_that_do_nothing_here_are_refused() {
    let program = "
        const tls = require('tls'), https = require('https');
        for (const options of [{ pfx: 'x' }, { passphrase: 'x' }, { key: [{ pem: 'x', passphrase: 'x' }] }, { ciphers: 'x' }, { crl: 'x' }, { ecdhCurve: 'x' }, { maxVersion: 'TLSv1.1' }]) {
            for (const make of [tls.createSecureContext, tls.createServer, https.createServer, tls.connect]) {
                try { make(options); console.log('taken', options); } catch (error) { if (!/ with /.test(error.message)) console.log(error); }
            }
        }
        console.log('done');";
    let run = run_with(limits(), argv(), |host| host.run_code(program));
    assert_eq!((run.out.as_str(), run.err.as_str()), ("done\n", ""));
}

/// Nothing that is printed has the key of a server in it.
#[test]
fn keys_are_not_shown() {
    let (tools, _) = tools();
    let program = format!(
        "{tools}
        const {{ inspect }} = require('util');
        const all = {{ showHidden: true, depth: 20 }};
        const text = [];
        for (const server of [tls.createServer(certs.leaf), https.createServer(certs.leaf)]) text.push(inspect(server, all), JSON.stringify(Object.keys(server)));
        text.push(inspect(tls.createSecureContext(certs.leaf), all));
        for (const wrong of [{{ ...certs.leaf, cert: certs.other.cert }}, {{ ...certs.leaf, key: certs.leaf.key.replace(/M/g, '-') }}]) {{
            try {{ tls.createSecureContext(wrong); console.log('taken'); }} catch (error) {{ text.push(inspect(error, all)); }}
        }}
        const secret = certs.leaf.key.split('\\n')[1];
        const bytes = inspect(Buffer.from(certs.leaf.key)).slice(8, 60);
        console.log(text.some((one) => one.includes(secret) || one.includes(bytes)), text.length);"
    );
    let run = run_with(limits(), argv(), |host| host.run_code(&program));
    assert_eq!((run.out.as_str(), run.err.as_str()), ("false 7\n", ""));
}

#[test]
fn servers_and_clients_need_permission() {
    let (tools, _) = tools();
    let run = |listen: Ports| {
        let access = Access::Restricted(Permissions {
            listen,
            ..Permissions::default()
        });
        let program = format!(
            "{tools}
            for (const make of [tls.createServer, https.createServer]) {{
                const server = make(certs.leaf).on('error', (error) => log(error.code)).listen(0, '127.0.0.1', () => {{ log('listens'); server.close(); }});
            }}
            for (const make of [tls.connect, https.get]) make({{ host: '127.0.0.1', port: 1 }}).on('error', (error) => log('client', error.code));"
        );
        let run = run_in(Path::new(ROOT), limits(), access, argv(), |host| {
            host.run_code(&program)
        });
        let mut lines: Vec<_> = (run.out + &run.err).lines().map(str::to_string).collect();
        lines.sort();
        lines.join(", ")
    };
    let clients = "client ERR_ACCESS_DENIED, client ERR_ACCESS_DENIED";
    assert_eq!(
        run(Ports::default()),
        format!("ERR_ACCESS_DENIED, ERR_ACCESS_DENIED, {clients}")
    );
    assert_eq!(run(Ports::Every), format!("{clients}, listens, listens"));
}

/// The user, not the script, may name certificates to trust besides those of the system.
#[test]
fn extra_certificates_are_trusted() {
    const NAME: &str = "BMUX_TEST_EXTRA_CERTIFICATES";
    let run = |tools: &str| {
        let program = format!(
            "{tools}
            const server = https.createServer(certs.leaf, (q, r) => r.end('hi')).listen(0, '127.0.0.1', async () => {{
                const url = `https://127.0.0.1:${{server.address().port}}/`;
                const get = (options) => new Promise((done) => https.get(url, {{ agent: false, ...options }}, (response) => {{ response.resume(); done(response.statusCode); }}).on('error', (error) => done(error.code)));
                log(await get(), await get({{ ca: certs.other.cert }}), await get({{ servername: 'x.test' }}));
                log(await fetch(url).then((response) => response.text(), (error) => error.cause.code));
                const accept = (q, s) => {{
                    const key = require('crypto').createHash('sha1').update(q.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
                    s.on('error', () => {{}}).end(`HTTP/1.1 101 Switching Protocols\\r\\nUpgrade: websocket\\r\\nConnection: Upgrade\\r\\nSec-WebSocket-Accept: ${{key}}\\r\\n\\r\\n`);
                }};
                const connect = (port) => new Promise((done) => {{
                    const socket = new WebSocket(`wss://127.0.0.1:${{port}}/`);
                    socket.onopen = () => done('open');
                    socket.onerror = ({{ error }}) => done(error.code);
                }});
                log(await connect(server.on('upgrade', accept).address().port));
                const stranger = https.createServer(certs.own).on('upgrade', accept).listen(0, '127.0.0.1');
                await events.once(stranger, 'listening');
                log(await connect(stranger.address().port));
                stranger.close();
                server.close();
                server.closeAllConnections();
            }});"
        );
        run_with(limits(), argv(), |host| host.run_code(&program))
    };
    // (The variables of a process may only be set for another one.)
    if let Some(file) = std::env::var_os(NAME) {
        let tools = std::fs::read_to_string(Path::new(&file).with_extension("js")).unwrap();
        let run = run(&tools);
        let expected = "200 UNABLE_TO_VERIFY_LEAF_SIGNATURE ERR_TLS_CERT_ALTNAME_INVALID\nhi\nopen\nDEPTH_ZERO_SELF_SIGNED_CERT\n";
        assert_eq!((run.out.as_str(), run.err.as_str()), (expected, ""));
        return;
    }
    let (tools, root) = tools();
    let directory = bmux_test_tmp::root().join(format!("bmux-js-extra-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("extra.pem");
    std::fs::write(&file, root).unwrap();
    std::fs::write(file.with_extension("js"), tools).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "extra_certificates_are_trusted", "--nocapture"])
        .env(NAME, &file)
        .env("NODE_EXTRA_CA_CERTS", &file)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&directory).unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{output:?}"
    );
}

/// A file of theirs that is no use is told of, once.
#[test]
fn extra_certificates_that_are_no_use_are_told() {
    const NAME: &str = "BMUX_TEST_NO_CERTIFICATES";
    let test = "extra_certificates_that_are_no_use_are_told";
    if std::env::var_os(NAME).is_some() {
        let program = "
            const tls = require('tls');
            tls.createSecureContext();
            tls.createSecureContext();
            fetch('http://127.0.0.1:1').catch(() => console.log('done'));";
        let run = run_with(limits(), argv(), |host| host.run_code(program));
        assert_eq!(run.out, "done\n");
        let start = "Warning: Ignoring extra certs from `";
        assert_eq!(run.err.matches(start).count(), 1, "{}", run.err);
        assert!(run.err.contains("`, load failed: ") && run.err.lines().count() == 1);
        return;
    }
    let directory = bmux_test_tmp::root().join(format!("bmux-js-no-extra-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("none.pem"), "no certificate").unwrap();
    let outputs = ["none.pem", "missing.pem"].map(|file| {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(NAME, "1")
            .env("NODE_EXTRA_CA_CERTS", directory.join(file))
            .output()
            .unwrap()
    });
    std::fs::remove_dir_all(&directory).unwrap();
    for output in outputs {
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{output:?}"
        );
    }
}
