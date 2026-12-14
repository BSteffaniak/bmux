# The share relay, built from this repository (context: the repository root):
#   fly deploy --config infra/share-relay/fly.toml
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates curl build-essential pkg-config cmake clang git \
    && rm -rf /var/lib/apt/lists/*
# Base images are pinned by digest (bookworm-slim); bump them deliberately.
# The toolchain the repository's flake pins.
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.99.1
ENV PATH=/root/.cargo/bin:$PATH
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p bmux_share_relay --bin bmux-share-relay

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/bmux-share-relay /usr/local/bin/bmux-share-relay
ENTRYPOINT ["/usr/local/bin/bmux-share-relay"]
