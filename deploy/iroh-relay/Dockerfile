# syntax=docker/dockerfile:1

FROM rust:1.100-bookworm AS builder
WORKDIR /src

COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY patches ./patches
COPY shell-integration ./shell-integration
COPY completions ./completions
COPY skills ./skills
COPY examples/plugins/leaf/init.lua ./examples/plugins/leaf/init.lua

RUN cargo build --release --locked -p thurm-iroh-relay

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --home-dir /var/lib/thurm-iroh-relay thurm-relay

COPY --from=builder /src/target/release/thurm-iroh-relay /usr/local/bin/thurm-iroh-relay

USER thurm-relay
WORKDIR /var/lib/thurm-iroh-relay

EXPOSE 80/tcp 443/tcp 3340/tcp 7842/udp

ENTRYPOINT ["/usr/local/bin/thurm-iroh-relay"]
