FROM rust:1.100-slim-bookworm AS build
ENV CARGO_NET_RETRY=10 CARGO_HTTP_TIMEOUT=60
WORKDIR /src
COPY Cargo.toml ./
COPY Cargo.lock ./
COPY crates ./crates
COPY services/server ./services/server
COPY services/analysis-worker ./services/analysis-worker
RUN cargo build --locked --release -p proctoring-server

FROM cgr.dev/chainguard/wolfi-base@sha256:b21adfae7b9dbb0d111b082ad484b38ec007d86b3bdc5b67b2bdeafbeebb82d1 AS runtime
RUN apk upgrade --no-cache && apk add --no-cache ca-certificates-bundle ffmpeg-9.1
USER 10001:10001
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/proctoring-server"]

# Local Kind can package a host-built Linux binary without running the Rust
# compiler in the same VM as the 4 GiB cluster. CI and release builds use server.
FROM runtime AS host-built
COPY proctoring-server /usr/local/bin/proctoring-server

FROM runtime AS server
COPY --from=build /src/target/release/proctoring-server /usr/local/bin/proctoring-server
