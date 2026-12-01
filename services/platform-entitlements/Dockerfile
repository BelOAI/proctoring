FROM rust:1.100-slim-bookworm AS build
ENV CARGO_NET_RETRY=10 CARGO_HTTP_TIMEOUT=60
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY services/platform-entitlements ./services/platform-entitlements
RUN cargo build --locked --release --target-dir /src/target --manifest-path services/platform-entitlements/Cargo.toml

FROM debian:bookworm-slim
RUN useradd --system --uid 10002 proctoring-platform
COPY --from=build /src/target/release/proctoring-platform-entitlements /usr/local/bin/proctoring-platform-entitlements
USER 10002
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/proctoring-platform-entitlements"]
