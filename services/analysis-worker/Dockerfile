# Keep build and runtime on the same glibc and packaged FFmpeg ABI.
FROM cgr.dev/chainguard/wolfi-base@sha256:b21adfae7b9dbb0d111b082ad484b38ec007d86b3bdc5b67b2bdeafbeebb82d1 AS base
RUN apk upgrade --no-cache

FROM base AS build
ENV CARGO_NET_RETRY=10 CARGO_HTTP_TIMEOUT=60 WHISPER_DONT_GENERATE_BINDINGS=1 LIBCLANG_PATH=/usr/lib/llvm-23/lib
RUN apk add --no-cache build-base clang-23 cmake ffmpeg-9.1-dev pkgconf rust-1.100
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY services/analysis-worker ./services/analysis-worker
COPY services/server ./services/server
RUN cargo test --locked -p proctoring-analysis-worker
RUN cargo build --locked --release -p proctoring-analysis-worker

FROM base
ENV TESSERACT_LIBRARY=/usr/lib/libtesseract.so.5.5
RUN apk add --no-cache ca-certificates-bundle libstdc++ tesseract tesseract-eng \
    ffmpeg-9.1-libavutil61 ffmpeg-9.1-libavformat63 ffmpeg-9.1-libavcodec63 \
    ffmpeg-9.1-libswscale10 ffmpeg-9.1-libswresample7 \
    && test -f "$TESSERACT_LIBRARY"
COPY --from=build /src/target/release/proctoring-analysis-worker /usr/local/bin/proctoring-analysis-worker
COPY --from=build /src/crates/contracts/tests/fixtures/fmp4-audio.mp4 /usr/share/proctoring/test-fixtures/fmp4-audio.mp4
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/proctoring-analysis-worker"]
