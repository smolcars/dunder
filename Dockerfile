# --- Stage 1: Build the Rust binary ---
FROM rust:1.99.0-slim-trixie@sha256:2752b332db73fdbb7dc576f06c82ed1f312005784ef913d7e04a28f5f55dc581 AS rust-builder

# openssl-sys dynamically links system OpenSSL 3 (libssl.so.3 / libcrypto.so.3);
# rusqlite compiles bundled SQLite with gcc (already in rust-slim);
# lnd_grpc_rust bundles protoc via protoc-bin-vendored.
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*

# Fail if rust-toolchain.toml and this base image disagree. The file is compared with the
# compiler the image ships (RUST_VERSION is set by the image) and is kept out of /src: with
# the file in the build directory, rustup would download whatever toolchain it names and
# the build would use that one, not the pinned image's.
COPY rust-toolchain.toml /tmp/toolchain-check/rust-toolchain.toml
RUN expected="$(sed -n 's/^channel = "\(.*\)"$/\1/p' /tmp/toolchain-check/rust-toolchain.toml)" \
    && actual="$(cd / && rustc --version | awk '{print $2}')" \
    && test -n "$expected" \
    && test "$expected" = "$RUST_VERSION" \
    && test "$actual" = "$expected" \
    && rm -rf /tmp/toolchain-check

WORKDIR /src

# Dependency layer: build third-party crates before copying application source
# so source-only edits reuse this layer.
COPY Cargo.toml Cargo.lock ./
COPY crates/dunder/Cargo.toml crates/dunder/Cargo.toml
COPY crates/lightning-box/Cargo.toml crates/lightning-box/Cargo.toml
COPY crates/e2e/Cargo.toml crates/e2e/Cargo.toml
RUN mkdir -p crates/dunder/src crates/lightning-box/src crates/e2e/src \
    && printf 'fn main() {}\n' > crates/dunder/src/main.rs \
    && : > crates/dunder/src/lib.rs \
    && : > crates/lightning-box/src/lib.rs \
    && : > crates/e2e/src/lib.rs \
    && cargo build --release --locked --bin dunder \
    && rm -rf crates/dunder/src crates/lightning-box/src \
        target/release/.fingerprint/dunder-* \
        target/release/.fingerprint/lightning-box-* \
        target/release/deps/libdunder* \
        target/release/deps/liblightning_box* \
        target/release/deps/dunder* \
        target/release/dunder*

# Application layer: build the real dunder binary and prepare runtime directories.
COPY crates/lightning-box/migrations crates/lightning-box/migrations
COPY crates/lightning-box/src crates/lightning-box/src
COPY crates/dunder/migrations crates/dunder/migrations
COPY crates/dunder/src crates/dunder/src
RUN cargo build --release --locked --bin dunder \
    && install -D -m 0755 target/release/dunder /out/usr/local/bin/dunder \
    && install -d -m 0700 /out/var/lib/dunder

# --- Stage 2: Build the admin dashboard ---
FROM oven/bun:1.4.5-slim@sha256:b780593f3e10918cbdaec3d5a08d52224b9198069a65eb47812085c2ec007643 AS dashboard-builder

WORKDIR /src/dashboard

COPY dashboard/.bun-version dashboard/package.json dashboard/bun.lock ./
RUN test -f bun.lock \
    && test "$(bun --version)" = "$(cat .bun-version)" \
    && bun install --frozen-lockfile --ignore-scripts

COPY dashboard/ ./
RUN bun run build \
    && find dist -type d -exec chmod 0755 {} + \
    && find dist -type f -exec chmod 0644 {} +

# --- Stage 3: Minimal runtime image ---
# Matches the builder's Debian 13 (Trixie) glibc, libgcc_s, and OpenSSL 3
# (libssl3t64) with no shell, no compiler, and no package manager.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:29ee70762214fe8190cea04ef1c0a84a8365879e047ce8f911ae5a5ab2355fa2

COPY --from=rust-builder --chown=0:0 /out/usr/local/bin/dunder /usr/local/bin/dunder
COPY --from=dashboard-builder --chown=0:0 /src/dashboard/dist /usr/share/dunder/dashboard
COPY --from=rust-builder --chown=65532:65532 --chmod=0700 /out/var/lib/dunder /var/lib/dunder

USER 65532:65532
EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/dunder"]
CMD ["--config", "/etc/dunder/config.json"]
