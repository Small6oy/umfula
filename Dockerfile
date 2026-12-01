# syntax=docker/dockerfile:1
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY assets ./assets
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    # The target cache is shared by every umfula checkout built on this host; cargo compares file
    # times, so a newer build of another checkout could pass for this one. Touching the sources
    # makes it rebuild umfula itself every time (dependencies stay cached).
    find src -type f -exec touch {} + \
    && cargo build --release --locked && cp target/release/umfula /umfula && mkdir /data

# Snapshot helper (connectors/snap): Rust, decoding with FFmpeg's libavcodec. Built on Ubuntu 24.04 to
# link against the same FFmpeg as the runtime image.
FROM ubuntu:24.04 AS snap
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates gcc libc6-dev pkg-config \
        clang libclang-dev libavcodec-dev libavformat-dev libavutil-dev \
    && rm -rf /var/lib/apt/lists/* \
    && curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
COPY connectors/snap /snap
RUN --mount=type=cache,target=/root/.cargo/registry \
    --mount=type=cache,target=/snap/target,id=umfula-snap-target \
    cd /snap && find src -type f -exec touch {} + \
    && /root/.cargo/bin/cargo build --release --locked && cp target/release/umfula-snap /umfula-snap

# Ubuntu 24.04 because the Matter connector (connectors/matter) is built against its libraries. They are only
# loaded when a Matter client is added: GStreamer (snapshots), FFmpeg, curl, OpenSSL, mbedTLS, GLib.
FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends \
        libgstreamer1.0-0 libgstreamer-plugins-base1.0-0 gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
        gstreamer1.0-libav libavcodec60 libavformat60 libavutil58 libcurl4t64 libssl3t64 libmbedcrypto7t64 \
        libglib2.0-0t64 ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --uid 65532 --no-create-home --shell /usr/sbin/nologin nonroot
COPY --from=build /umfula /usr/local/bin/umfula
# Connector programs (HomeKit: rhkd), started only for clients that use them. See connectors/README.md.
COPY connectors/bin/ /usr/local/libexec/umfula/bin/
COPY --from=snap /umfula-snap /usr/local/libexec/umfula/bin/umfula-snap
# Adopted cameras are saved here; a volume mounted on it starts out writable.
COPY --from=build --chown=65532:65532 /data /data
VOLUME /data
EXPOSE 8554 8555
USER 65532
HEALTHCHECK --interval=60s --timeout=5s --start-period=5s --retries=3 \
    CMD ["/usr/local/bin/umfula", "--config", "/config/umfula.toml", "--healthcheck"]
ENTRYPOINT ["/usr/local/bin/umfula"]
CMD ["--config", "/config/umfula.toml"]
