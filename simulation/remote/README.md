# remote

bmux's remote access on the simulated network. For now its lowest layer:
`rt::quic` (`packages/plugin-runtime`), the QUIC API that remote transport and
plugins use, on `switchy_p2p`'s simulated endpoints and relays instead of
iroh's.

```bash
cargo test --manifest-path simulation/Cargo.toml -p remote
cargo sim remote --check    # is everything it links deterministic?
```

`tests/conformance.rs` runs `switchy_p2p`'s conformance suite between two
machines, the same one `rt::quic` passes natively over iroh, and checks that
machines that cannot reach each other meet at a relay, and that fallback relays
join.
