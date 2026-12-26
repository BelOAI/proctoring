FROM rust:1.100-slim-bookworm AS build
ENV CARGO_NET_RETRY=10 CARGO_HTTP_TIMEOUT=60 WHISPER_DONT_GENERATE_BINDINGS=1
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential clang cmake libavcodec-dev libavformat-dev libavutil-dev libswresample-dev libswscale-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
RUN rustup component add rustfmt
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY services/analysis-worker ./services/analysis-worker
COPY services/server ./services/server
RUN cargo test --locked -p proctoring-analysis-worker
RUN cargo build --locked --release -p proctoring-analysis-worker

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    libavcodec59 libavformat59 libavutil57 libswresample4 libswscale6 libtesseract5 tesseract-ocr-eng \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 proctoring
COPY --from=build /src/target/release/proctoring-analysis-worker /usr/local/bin/proctoring-analysis-worker
RUN mkdir -p /usr/share/proctoring/test-fixtures
COPY --from=build /src/crates/contracts/tests/fixtures/fmp4-audio.mp4 /usr/share/proctoring/test-fixtures/fmp4-audio.mp4
USER 10001
ENTRYPOINT ["/usr/local/bin/proctoring-analysis-worker"]
