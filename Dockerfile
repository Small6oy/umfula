# syntax=docker/dockerfile:1
FROM rust:1-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY assets ./assets
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked && cp target/release/umfula /umfula

FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /umfula /usr/local/bin/umfula
EXPOSE 8554 8555
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
    CMD ["/usr/local/bin/umfula", "--config", "/config/umfula.toml", "--healthcheck"]
ENTRYPOINT ["/usr/local/bin/umfula"]
CMD ["--config", "/config/umfula.toml"]
