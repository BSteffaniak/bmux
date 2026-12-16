# iroh relay (use1.relay.bmux.io)

bmux's own relay for iroh connections between bmux machines: it carries a
connection until the two machines find a direct path (or for as long as
they can't). bmux uses it per the connections plugin's relay setting:
`auto` (the default) moves to it when iroh's public relays fail, and
`bmux` uses it alone. It runs upstream `iroh-relay` at the version in
bmux's `Cargo.lock`; settings are in `relay.toml`.

Deploys run in CI (`.github/workflows/relay-deploy.yml`): a master push that
changes this directory deploys it after approval, and the workflow can be
run by hand from the Actions tab.

One-time setup (from the repository root, with `FLY_API_TOKEN` and a
Cloudflare token for the `bmux.io` zone in the environment):

1. `fly apps create bmux-iroh-relay --org personal`
2. `fly ips allocate-v4 --shared --app bmux-iroh-relay` and
   `fly ips allocate-v6 --app bmux-iroh-relay`
3. `fly deploy --remote-only`, from this directory
4. `fly certs add use1.relay.bmux.io --app bmux-iroh-relay`, then A and
   AAAA records for `use1.relay.bmux.io` in Cloudflare (DNS only, not
   proxied) to the app's addresses.

Check it with `curl https://use1.relay.bmux.io/ping` (200),
`curl http://use1.relay.bmux.io/generate_204` (204), and a real connection
through it: `cargo run -p bmux_share_relay --example relays -- bmux` (two
endpoints connect on the relay, then move to a direct path).

When bumping iroh in `Cargo.lock`, bump the version in the `Dockerfile` to
match; the push deploys it.
