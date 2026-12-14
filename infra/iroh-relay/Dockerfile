# bmux's iroh relay: upstream `iroh-relay`, at the version bmux's lockfile
# uses (context: this directory):
#   fly deploy --remote-only
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates curl build-essential pkg-config \
    && rm -rf /var/lib/apt/lists/*
# Base images are pinned by digest (bookworm-slim); bump them deliberately.
# The toolchain the repository's flake pins.
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.99.1
ENV PATH=/root/.cargo/bin:$PATH
RUN cargo install iroh-relay@1.5.0 --locked --features server --root /out

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/bin/iroh-relay /usr/local/bin/iroh-relay
COPY relay.toml /etc/iroh-relay.toml
# Stateless and listening on 8080: nothing needs root.
USER 65534:65534
ENTRYPOINT ["/usr/local/bin/iroh-relay", "--config-path", "/etc/iroh-relay.toml"]
