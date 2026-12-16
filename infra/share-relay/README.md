# Share relay (bmux.io)

The public relay for `bmux ports share` links: `https://<slug>.bmux.io/`.
See `packages/share-relay` for what it does.

Deploys run in CI (`.github/workflows/relay-deploy.yml`): a master push that
changes what the relay runs (`bmux_share_relay` or a crate it uses, its
Dockerfile, or this directory) deploys it after approval, and the workflow
can be run by hand from the Actions tab. A deploy restarts the relay, which
drops open shares for a moment; machines republish on their own.

One-time setup (from the repository root, with `FLY_API_TOKEN` and a
Cloudflare token for the `bmux.io` zone in the environment):

1. `fly apps create bmux-share-relay --org personal`
2. `fly volumes create share_relay_data --app bmux-share-relay --region iad --size 1 --yes`
3. `fly ips allocate-v4 --app bmux-share-relay --yes` (dedicated: UDP needs it)
   and `fly ips allocate-v6 --app bmux-share-relay`
4. `fly deploy . --config infra/share-relay/fly.toml --remote-only`
5. `fly certs add bmux.io` and `fly certs add '*.bmux.io'`, then the DNS
   records in Cloudflare (DNS only, not proxied): `bmux.io`, `*.bmux.io`
   and `relay.bmux.io` A/AAAA to the app's addresses, and the
   `_acme-challenge` CNAME `fly certs show` names.
6. The relay prints its address
   (`<key>@relay.bmux.io:4433?relay=https://use1.relay.bmux.io`) at startup
   (`fly logs`); it is bmux's default share relay.

The relay homes on bmux's own iroh relay (`--iroh-relays bmux`, see
`infra/iroh-relay`), and its address names it, so machines send through it:
iroh's public relays throttle each connection to roughly 125 KB/s, and
Fly's UDP front drops large datagrams, so a direct path rarely holds.

To block a machine's shares, add its endpoint key to `/data/blocked.txt`
(`fly ssh console`); the relay re-reads it every 30 seconds.
