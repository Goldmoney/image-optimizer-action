# syntax=docker/dockerfile:1

# ---- build -------------------------------------------------------------------
FROM rust:1.100-trixie AS build
# nasm: libaom's SIMD code (several times faster AVIF than the generic C build)
# cmake/ninja: libaom and libavif are built from the crates' vendored sources.
RUN apt-get update \
 && apt-get install -y --no-install-recommends cmake nasm ninja-build \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# Build dependencies first so source edits don't rebuild the C codecs.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
 && cargo build --release --locked \
 && rm -rf src target/release/imgopt target/release/deps/imgopt-*
COPY src src
RUN cargo build --release --locked \
 && strip target/release/imgopt \
 && ./target/release/imgopt --version

# ---- runtime -----------------------------------------------------------------
FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/imgopt /usr/local/bin/imgopt
LABEL org.opencontainers.image.description="Perceptual image optimizer (SSIMULACRA2 target) for GitHub Actions"
ENTRYPOINT ["imgopt", "action"]
