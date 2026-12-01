FROM rust:1.100-slim-bookworm AS build
ENV CARGO_NET_RETRY=10 CARGO_HTTP_TIMEOUT=60
WORKDIR /src
COPY Cargo.toml ./
COPY Cargo.lock ./
COPY crates ./crates
COPY services/server ./services/server
COPY services/analysis-worker ./services/analysis-worker
RUN cargo build --locked --release -p proctoring-server

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates ffmpeg \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 proctoring
COPY --from=build /src/target/release/proctoring-server /usr/local/bin/proctoring-server
USER 10001
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/proctoring-server"]
