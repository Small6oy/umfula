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

# Snapshot helper (connectors/snap): all Rust, pure-Rust H.264/H.265 decoders, no FFmpeg.
FROM rust:1-slim-bookworm AS snap
COPY connectors/snap /snap
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/snap/target,id=umfula-snap-target \
    cd /snap && find src -type f -exec touch {} + \
    && cargo build --release --locked && cp target/release/umfula-snap /umfula-snap

# Conversion helper (connectors/conv): video on the GPU through a small static FFmpeg (VA-API decode, scale,
# encode: the only C), audio all in Rust. Built on its own so umfula itself never needs FFmpeg.
FROM ubuntu:24.04 AS ffmpeg-conv
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates xz-utils make gcc libc6-dev \
        nasm pkg-config libva-dev \
    && rm -rf /var/lib/apt/lists/*
COPY connectors/conv/build-ffmpeg.sh /build-ffmpeg.sh
RUN /build-ffmpeg.sh /opt/ffmpeg

FROM ffmpeg-conv AS conv
RUN apt-get update && apt-get install -y --no-install-recommends clang libclang-dev \
    && rm -rf /var/lib/apt/lists/* \
    && curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
ENV PKG_CONFIG_PATH=/opt/ffmpeg/lib/pkgconfig
COPY connectors/conv /conv
RUN --mount=type=cache,target=/root/.cargo/registry \
    --mount=type=cache,target=/conv/target,id=umfula-conv-target \
    cd /conv && find src -type f -exec touch {} + \
    && /root/.cargo/bin/cargo build --release --locked && cp target/release/umfula-conv /umfula-conv

# Matter connector (connectors/matter-rs): Rust, rs-matter for Matter and str0m for WebRTC.
FROM rust:1-slim-bookworm AS matter
COPY connectors/matter-rs /matter
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/matter/target,id=umfula-matter-rs-target \
    cd /matter && find src -type f -exec touch {} + \
    && cargo build --release --locked && cp target/release/umfula-matter /umfula-matter

# Ubuntu 24.04 because the Matter connector (connectors/matter) is built against its libraries. They are only
# loaded when a Matter client is added: curl, OpenSSL, mbedTLS, GLib. No GStreamer (the connector is built against
# connectors/matter/gst-off) and no FFmpeg (push-AV clips are written by connectors/matter/cmaf, in Rust).
FROM ubuntu:24.04 AS rootfs
# libva and the full Intel driver (multiverse; the free one has no H.265 encoder) are for umfula-conv: the GPU
# is only opened while a conversion runs. These packages are only a source of files: tools/runtime-rootfs.sh takes
# what the programs load into /out, and the image is /out on scratch (no apt, perl or coreutils: ~80 MB less).
RUN apt-get update && apt-get install -y --no-install-recommends \
        libcurl4t64 libssl3t64 libmbedcrypto7t64 \
        libglib2.0-0t64 ca-certificates \
        libva2 libva-drm2 libdrm2 intel-media-va-driver-non-free \
        busybox-static file \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /umfula /out/usr/local/bin/umfula
# Connector programs (Matter: chip-camera-app), started only for clients that use them. See connectors/README.md.
COPY connectors/bin/ /out/usr/local/libexec/umfula/bin/
COPY --from=matter /umfula-matter /out/usr/local/libexec/umfula/bin/umfula-matter
COPY --from=snap /umfula-snap /out/usr/local/libexec/umfula/bin/umfula-snap
COPY --from=conv /umfula-conv /out/usr/local/libexec/umfula/bin/umfula-conv
COPY tools/runtime-rootfs.sh /runtime-rootfs.sh
RUN /runtime-rootfs.sh /out

FROM scratch
COPY --from=rootfs /out /
# Adopted cameras are saved here; a volume mounted on it starts out writable.
COPY --from=build --chown=65532:65532 /data /data
VOLUME /data
EXPOSE 8554 8555
USER 65532
HEALTHCHECK --interval=60s --timeout=5s --start-period=5s --retries=3 \
    CMD ["/usr/local/bin/umfula", "--config", "/config/umfula.toml", "--healthcheck"]
ENTRYPOINT ["/usr/local/bin/umfula"]
CMD ["--config", "/config/umfula.toml"]
