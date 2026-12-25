FROM rust:1.97 AS builder
# aws-lc-rs, the crypto library behind reqwest's rustls backend, builds with
# cmake, which the rust image does not ship.
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /putio/
COPY ./ ./
RUN cargo build --release --locked

# rclone does the downloading for `putio sync`. The official image's rclone is
# a static Go program, so it runs here as it is. Pinned by digest; to update,
# change both the version and the digest (docker buildx imagetools inspect).
FROM rclone/rclone:1.76.1@sha256:62dae32d3bf7a5d665b6bdb184ae8a154f94a4ef3481de0172d9f25768166134 AS rclone

# Unfortunately some of the CLI dependencies do not allow building a
# statically linked binary. Using Ubuntu as the runner instead of a
# lighter image like Alpine because of known incompatiblities between
# the minimal libc (musl) that ships with Alpine and the more typical
# libc the binary is built using.
FROM ubuntu:24.04 AS runner
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /putio/target/release/putio /usr/bin/putio
COPY --from=rclone /usr/local/bin/rclone /usr/bin/rclone
# Both run on this platform: fails the build, not a later sync, if not.
RUN putio --version && rclone version
# `putio sync` logs what it downloads and delivers at info level.
ENV RUST_LOG=info
ENTRYPOINT ["putio"]
