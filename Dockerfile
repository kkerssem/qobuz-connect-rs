# Builds qobuz-connect as a static musl binary in a small image.
#   container build --platform linux/arm64 -t qobuz-connect:latest .
# A MikroTik App pulls it from ghcr.io (see README, "MikroTik App"); the
# CI workflow (.github/workflows/ci.yml) pushes it there on every push to main.
# On an Apple Silicon Mac this is a native build (no emulation).
FROM rust:1-alpine AS build
# aws-lc-sys (rustls' crypto) compiles C; protox needs nothing beyond Rust.
RUN apk add --no-cache musl-dev build-base cmake perl
WORKDIR /src

# 1. Dependencies and the protobuf crate. This layer depends on the manifests,
#    Cargo.lock and crates/qconnect-proto alone, so it is reused (locally, and
#    from the GitHub Actions cache) until one of those changes. No cache
#    mounts: the compiled dependencies in target/ must be part of the layer.
COPY Cargo.toml Cargo.lock ./
COPY crates/qconnect-proto crates/qconnect-proto
COPY crates/qobuz-connect/Cargo.toml crates/qobuz-connect/
#    The stub uses none of the dependencies, so cargo's unused_dependencies
#    lint is turned off for this step only; step 2 copies the real manifest.
RUN mkdir -p crates/qobuz-connect/src \
 && printf '\n[lints.cargo]\nunused_dependencies = "allow"\n' >> crates/qobuz-connect/Cargo.toml \
 && echo 'fn main() {}' > crates/qobuz-connect/src/main.rs \
 && cargo build --release --locked \
 && cargo clean --release -p qobuz-connect \
 && rm -rf crates/qobuz-connect/src

# 2. The speaker itself. A code change only rebuilds from here. The sources
#    are touched because COPY keeps their timestamps, which can be older than
#    the stub build, and cargo would then keep the stub.
COPY crates/qobuz-connect crates/qobuz-connect
RUN find crates/qobuz-connect -type f -exec touch {} + \
 && cargo build --release --locked \
 && mkdir /out && cp target/release/qobuz-connect /out/ \
 && /out/qobuz-connect --help | grep -q 'Qobuz Connect speaker' \
 || { echo 'the built binary is not the real qobuz-connect' >&2; exit 1; }

FROM scratch
# Qobuz's HTTPS certificates are checked against the system roots.
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /out/qobuz-connect /qobuz-connect
ENV QOBUZ_CONNECT_DATA_DIR=/data RUST_LOG=info
VOLUME /data
# 8689: web page and Qobuz Connect discovery; 7120: audio relay for the renderer.
EXPOSE 8689 7120
ENTRYPOINT ["/qobuz-connect"]
