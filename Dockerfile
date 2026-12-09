# NusaDB server container image, built in two stages.
#
# Build from the repository root:
#   docker build -t nusadb:local .
# or for one platform with buildx (the builder stage cross-compiles, so either platform
# builds natively on any host):
#   docker buildx build --platform linux/arm64 -t nusadb:local --load .
# Pass --build-arg CARGO_BUILD_JOBS=N to limit the parallel compile jobs, and
# --build-arg NUSADB_VERSION=X.Y.Z-beta.N for the version the binaries report (the release
# workflow passes the tag's version; without it they report the workspace version).
#
# The release workflow (.github/workflows/release.yml) builds this file for linux/amd64
# and linux/arm64 when a version tag is pushed and publishes it as nusadb/nusadb.
#
# Defaults: wire port 5678, default database `nusadb`, bootstrap superuser `nusadb-root`.
# The stock drivers default to user `nusadb-root` / password `nusadb-root` / database
# `nusa`, so a bare connect works against an authenticated container set up below.
#
# Run with no password (trust on startup, for local development and testing only): any
# client is accepted, and the server logs a startup warning saying so.
#   docker run -d --name nusadb -p 5678:5678 -v nusadb-data:/var/lib/nusadb nusadb:local
#
# Run authenticated (any shared or public deployment): supply the credentials at run
# time through the environment, so no secret is baked into the image. Both variables
# are required together. Use the canonical superuser for an out-of-the-box driver
# default, or any user and secret:
#   docker run -d --name nusadb -p 5678:5678 -v nusadb-data:/var/lib/nusadb \
#     -e NUSADB_USER=nusadb-root -e NUSADB_PASSWORD=nusadb-root nusadb:local
#   # production: -e NUSADB_PASSWORD="$(openssl rand -base64 24)" (then pass it to clients)
# (Equivalently, pass `--auth-user USER:PASSWORD` after the image name.)
#
# First-run SQL: mount *.sql under /docker-entrypoint-initdb.d and they run once, in
# lexical order, against a fresh data dir before the server is foregrounded. NusaDB is
# multi-database and multi-schema, so a script may `CREATE DATABASE app;` and
# `CREATE SCHEMA tenant;`.
#   docker run -d -p 5678:5678 -v "$PWD/init:/docker-entrypoint-initdb.d:ro" nusadb:local
#
# See docs/deployment.md for the production recipe (auth, TLS and metrics) and the
# bare-metal / systemd VM guide.

# ---------------------------------------------------------------------------
# Stage 1: builder
# ---------------------------------------------------------------------------
# Tag MUST match rust-toolchain.toml (channel 1.95.0). The bookworm base is
# buildpack-deps, so gcc/cc is present to compile the `mimalloc` (C) crate.
# The builder always runs on the build host's own platform and cross-compiles for the
# target platform, so a multi-arch build (buildx --platform linux/amd64,linux/arm64) never
# runs rustc under emulation (rustc can crash under QEMU).
FROM --platform=$BUILDPLATFORM rust:1.95-bookworm AS builder

ARG TARGETARCH
# Unset by default, so cargo uses every core.
ARG CARGO_BUILD_JOBS
# The version the binaries report; unset by default, which reports the workspace version.
ARG NUSADB_VERSION

WORKDIR /build

# Cross toolchains for both targets: C compiler for `mimalloc`, glibc headers, and lld
# (the x86_64 target links with lld, see .cargo/config.toml).
RUN apt-get update \
    && apt-get install -y --no-install-recommends lld \
       gcc-x86-64-linux-gnu libc6-dev-amd64-cross \
       gcc-aarch64-linux-gnu libc6-dev-arm64-cross \
    && rm -rf /var/lib/apt/lists/* \
    # gcc -fuse-ld=lld looks for a target-prefixed ld.lld when cross-compiling.
    && ln -sf "$(command -v ld.lld)" /usr/bin/x86_64-linux-gnu-ld.lld

ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
    AR_x86_64_unknown_linux_gnu=x86_64-linux-gnu-ar \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar

# Build context is the repo root (see .dockerignore for what is excluded).
COPY . .

# Release build: the server (mimalloc allocator for engine hot paths) plus the CLI
# (used by the entrypoint to run first-run init scripts). `--locked` honours
# Cargo.lock (reproducible, no version drift).
RUN case "$TARGETARCH" in \
      amd64) TRIPLE=x86_64-unknown-linux-gnu; STRIP=x86_64-linux-gnu-strip ;; \
      arm64) TRIPLE=aarch64-unknown-linux-gnu; STRIP=aarch64-linux-gnu-strip ;; \
      *) echo "unsupported TARGETARCH: $TARGETARCH" >&2; exit 1 ;; \
    esac \
    && rustup target add "$TRIPLE" \
    && cargo build --release --locked --target "$TRIPLE" -p nusadb-server --features mimalloc \
    && cargo build --release --locked --target "$TRIPLE" -p nusadb-cli \
    && mkdir -p /out \
    && cp "target/$TRIPLE/release/nusadb-server" "target/$TRIPLE/release/nusadb-cli" /out/ \
    && "$STRIP" /out/nusadb-server /out/nusadb-cli

# ---------------------------------------------------------------------------
# Stage 2: runtime (slim, non-root)
# ---------------------------------------------------------------------------
# glibc runtime matching the bookworm builder. ca-certificates for TLS chains.
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    # Dedicated non-root user; fixed uid keeps host-volume ownership stable.
    && groupadd --gid 10001 nusadb \
    && useradd  --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin nusadb \
    && mkdir -p /var/lib/nusadb \
    && chown -R nusadb:nusadb /var/lib/nusadb

COPY --from=builder /out/nusadb-server /usr/local/bin/nusadb-server
COPY --from=builder /out/nusadb-cli      /usr/local/bin/nusadb-cli
COPY docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh

# First-run SQL init directory: any *.sql mounted here is run once against a fresh
# data dir before the server is foregrounded. Empty by default, so the entrypoint is a
# transparent passthrough to the server.
RUN chmod +x /usr/local/bin/docker-entrypoint.sh \
    && mkdir -p /docker-entrypoint-initdb.d \
    && chown -R nusadb:nusadb /docker-entrypoint-initdb.d

# Durable data directory (WAL + page files). Persist via named volume / bind mount.
VOLUME ["/var/lib/nusadb"]

# 5678 = wire protocol; 9100 = Prometheus metrics (--metrics-listen, opt-in at run time).
EXPOSE 5678 9100

USER nusadb

# Override at run time with -e RUST_LOG=debug.
ENV RUST_LOG=info

# ENTRYPOINT = init wrapper (runs /docker-entrypoint-initdb.d/*.sql once on a fresh
# data dir, then `exec`s the server); CMD = safe, overridable default flags. With no
# init scripts the wrapper `exec`s the server directly, so behaviour is unchanged.
# Auth and TLS are deliberately NOT baked in: supply them at run time so no secret
# enters the image.
ENTRYPOINT ["docker-entrypoint.sh"]
CMD ["--listen", "0.0.0.0:5678", "--data-dir", "/var/lib/nusadb"]
