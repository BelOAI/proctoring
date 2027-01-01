FROM rust:1.100-slim-bookworm AS build
ENV CARGO_NET_RETRY=10 CARGO_HTTP_TIMEOUT=60
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY services/platform-entitlements ./services/platform-entitlements
RUN cargo build --locked --release --target-dir /src/target --manifest-path services/platform-entitlements/Cargo.toml

FROM cgr.dev/chainguard/glibc-dynamic@sha256:3371bb1e032be3728ed6c2d511e1304224e1ab491698b9fb931300801fa84e72
# The chart runs migrations by executable name under its own non-root UID.
ENV PATH=/usr/local/bin:/usr/bin:/bin
COPY --from=build /src/target/release/proctoring-platform-entitlements /usr/local/bin/proctoring-platform-entitlements
USER 10002:10002
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/proctoring-platform-entitlements"]
