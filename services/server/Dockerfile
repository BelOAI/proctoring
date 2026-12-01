FROM rust:1.100-slim-bookworm AS build
WORKDIR /src
COPY Cargo.toml ./
COPY Cargo.lock ./
COPY crates ./crates
COPY services/server ./services/server
COPY services/analysis-worker ./services/analysis-worker
RUN cargo build --locked --release -p proctoring-server

FROM debian:bookworm-slim
RUN useradd --system --uid 10001 proctoring
COPY --from=build /src/target/release/proctoring-server /usr/local/bin/proctoring-server
USER 10001
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/proctoring-server"]
