# syntax=docker/dockerfile:1
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY assets ./assets
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/umfula /umfula && mkdir /data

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
# Adopted cameras are saved here; a volume mounted on it starts out writable.
COPY --from=build --chown=65532:65532 /data /data
VOLUME /data
EXPOSE 8554 8555
USER 65532
HEALTHCHECK --interval=60s --timeout=5s --start-period=5s --retries=3 \
    CMD ["/usr/local/bin/umfula", "--config", "/config/umfula.toml", "--healthcheck"]
ENTRYPOINT ["/usr/local/bin/umfula"]
CMD ["--config", "/config/umfula.toml"]
