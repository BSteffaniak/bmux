//! `dns` with servers of this computer: `dns_cases.txt` holds programs and what Node 24 prints for
//! them, as `sockets_cases.txt` does, after what all of them begin with.

mod support;

use std::path::Path;
use std::time::Duration;

use bmux_js_host::{Access, Limits, Permissions, Ports};
use support::{ROOT, Run, check, run_in};

fn run(access: Access, program: &str) -> Run {
    let cases = include_str!("dns_cases.txt").replace("\r\n", "\n");
    let (tools, _) = cases.split_once("### ").unwrap();
    let limits = Limits {
        run_time: Some(Duration::from_secs(60)),
        ..Limits::default()
    };
    let argv = vec!["bmux".to_string()];
    run_in(Path::new(ROOT), limits, access, argv, |host| {
        host.run_code(&format!("{tools}{program}"))
    })
}

#[test]
fn programs_print_what_node_prints() {
    let all = include_str!("dns_cases.txt").replace("\r\n", "\n");
    let (_, cases) = all.split_once("### ").unwrap();
    check(&format!("### {cases}"), |program| {
        run(Access::Open, program)
    });
}

#[test]
fn asking_needs_the_network() {
    let access = Access::Restricted(Permissions {
        listen: Ports::Every,
        ..Permissions::default()
    });
    let run = run(
        access,
        r#"
        const told = (name) => (error) => log(name, error.code, error.permission);
        dns.resolve4("a.example", told("resolve4"));
        dns.reverse("1.2.3.4", told("reverse"));
        dns.promises.resolveMx("a.example").catch(told("promise"));
        const one = new dns.Resolver();
        one.setServers(["127.0.0.1:9"]);
        one.resolveTxt("a.example", told("resolveTxt"));
        try { dns.getServers(); } catch (error) { told("servers")(error); }
        "#,
    );
    assert_eq!(run.err, "");
    let mut lines: Vec<_> = run.out.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        ["promise", "resolve4", "resolveTxt", "reverse", "servers"]
            .map(|name| format!("{name} ERR_ACCESS_DENIED Net"))
    );
}
