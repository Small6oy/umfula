# syntax=docker/dockerfile:1
# Each stage has its own registry cache: the stages build in parallel, and two cargos unpacking the same crate into
# one shared cache can fail with "File exists".
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY assets ./assets
RUN --mount=type=cache,id=umfula-cargo-registry-build,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    # The target cache is shared by every umfula checkout built on this host; cargo compares file
    # times, so a newer build of another checkout could pass for this one. Touching the sources
    # makes it rebuild umfula itself every time (dependencies stay cached).
    find src -type f -exec touch {} + \
    && cargo build --release --locked && cp target/release/umfula /umfula && mkdir /data

# Snapshot helper (connectors/snap): all Rust, pure-Rust H.264/H.265 decoders, no FFmpeg.
FROM rust:1-slim-bookworm AS snap
COPY connectors/snap /snap
RUN --mount=type=cache,id=umfula-cargo-registry-snap,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/snap/target,id=umfula-snap-target \
    cd /snap && find src -type f -exec touch {} + \
    && cargo build --release --locked && cp target/release/umfula-snap /umfula-snap

# Conversion helper (connectors/conv): all Rust. Video on the GPU through VA-API (decode with cros-codecs, scale
# with video processing, encode with cros-codecs for H.264 and our own H.265 encoder); libva, the system's driver
# interface, is the only C it loads. Audio all in Rust. Built on Ubuntu 24.04 to link the same libva as the image.
FROM ubuntu:24.04 AS conv
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates gcc libc6-dev pkg-config libva-dev \
    && rm -rf /var/lib/apt/lists/* \
    && curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable
COPY connectors/conv /conv
RUN --mount=type=cache,id=umfula-cargo-registry-conv,target=/root/.cargo/registry \
    --mount=type=cache,target=/conv/target,id=umfula-conv-target \
    cd /conv && find src -type f -exec touch {} + \
    && /root/.cargo/bin/cargo build --release --locked && cp target/release/umfula-conv /umfula-conv

# Matter connector (connectors/matter-rs): Rust, rs-matter for Matter and str0m for WebRTC.
FROM rust:1-slim-bookworm AS matter
COPY connectors/matter-rs /matter
RUN --mount=type=cache,id=umfula-cargo-registry-matter,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/matter/target,id=umfula-matter-rs-target \
    cd /matter && find src -type f -exec touch {} + \
    && cargo build --release --locked && cp target/release/umfula-matter /umfula-matter

# AMD VA-API driver for umfula-conv: Mesa's radeonsi built without LLVM (~20 MB instead of Ubuntu's ~225 MB with
# LLVM), plus the newer libdrm it needs. x86-64 only; on arm64 /mesa-out stays empty. See tools/build-mesa.sh.
FROM ubuntu:24.04 AS mesa
COPY tools/build-mesa.sh /build-mesa.sh
RUN /build-mesa.sh /mesa-out

# Ubuntu 24.04 as the source of the few system libraries the programs load (libva and the Intel and AMD drivers,
# CA certificates).
FROM ubuntu:24.04 AS rootfs
ARG TARGETARCH
# libva and the GPU drivers are for umfula-conv: Intel's full driver (multiverse; the free one has no H.265 encoder)
# and Mesa's (radeonsi, for AMD, from the mesa stage). The GPU is only opened while a conversion runs.
# These packages are only a source of files: tools/runtime-rootfs.sh takes what the programs load into /out, and
# the image is /out on scratch (no apt, perl or coreutils: ~80 MB less).
# libelf, libexpat, libzstd and zlib are what the self-built AMD driver links.
# Both drivers are there for x86-64 only, so the arm64 image has no VA-API driver and umfula-conv cannot use a GPU there.
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates \
        libva2 libva-drm2 libdrm2 \
        busybox-static file \
    && if [ "$TARGETARCH" = amd64 ]; then apt-get install -y --no-install-recommends intel-media-va-driver-non-free libelf1t64 libexpat1 libzstd1 zlib1g; fi \
    && rm -rf /var/lib/apt/lists/*
# The AMD driver and its libdrm go where Ubuntu's would be (the newer libdrm.so.2 replaces Ubuntu's; same ABI), so
# runtime-rootfs.sh finds them like the packaged files. Their licences go straight into the image.
COPY --from=mesa /mesa-out/ /
COPY --from=mesa /mesa-out/usr/share/doc/umfula/ /out/usr/share/doc/umfula/
COPY --from=build /umfula /out/usr/local/bin/umfula
# Connector programs, started only for clients that use them. See connectors/README.md.
COPY connectors/bin/ /out/usr/local/libexec/umfula/bin/
COPY --from=matter /umfula-matter /out/usr/local/libexec/umfula/bin/umfula-matter
COPY --from=snap /umfula-snap /out/usr/local/libexec/umfula/bin/umfula-snap
COPY --from=conv /umfula-conv /out/usr/local/libexec/umfula/bin/umfula-conv
# umfula's own licence and notices, and those of the vendored crates inside umfula-conv; the system libraries'
# licence files are added by runtime-rootfs.sh.
COPY LICENSE NOTICE /out/usr/share/doc/umfula/
COPY connectors/conv/vendor/cros-codecs/LICENSE /out/usr/share/doc/umfula/LICENSE.cros-codecs
COPY connectors/conv/vendor/cros-libva/LICENSE /out/usr/share/doc/umfula/LICENSE.cros-libva
COPY connectors/conv/vendor/PATCHES.md /out/usr/share/doc/umfula/PATCHES.md
COPY tools/runtime-rootfs.sh /runtime-rootfs.sh
RUN /runtime-rootfs.sh /out

FROM scratch
COPY --from=rootfs /out /
# Adopted cameras are saved here; a volume mounted on it starts out writable.
COPY --from=build --chown=65532:65532 /data /data
VOLUME /data
# Mesa (AMD) keeps compiled shaders here; the user has no home directory.
ENV MESA_SHADER_CACHE_DIR=/tmp/mesa-cache
EXPOSE 8554 8555
USER 65532
HEALTHCHECK --interval=60s --timeout=5s --start-period=5s --retries=3 \
    CMD ["/usr/local/bin/umfula", "--config", "/config/umfula.toml", "--healthcheck"]
ENTRYPOINT ["/usr/local/bin/umfula"]
CMD ["--config", "/config/umfula.toml"]
