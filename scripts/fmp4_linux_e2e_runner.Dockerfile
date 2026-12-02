FROM node:22-bookworm AS frontend
WORKDIR /workspace/desktop
COPY desktop/package.json desktop/package-lock.json ./
RUN npm ci
COPY desktop/ ./
RUN npm run build

FROM rust:1.100-bookworm AS build
ENV CARGO_NET_RETRY=10 CARGO_HTTP_TIMEOUT=60 \
    CC=clang-22 CXX=clang++-22 LIBCLANG_PATH=/usr/lib/llvm-22/lib
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential curl wget ca-certificates lsb-release software-properties-common \
    file libxdo-dev libssl-dev \
    libayatana-appindicator3-dev librsvg2-dev libwebkit2gtk-4.1-dev \
    libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev libasound2-dev \
    libavcodec-dev libavformat-dev libavutil-dev libswscale-dev \
    libswresample-dev pkg-config \
    && wget -O /tmp/llvm.sh https://apt.llvm.org/llvm.sh \
    && chmod +x /tmp/llvm.sh \
    && /tmp/llvm.sh 22 \
    && apt-get install -y --no-install-recommends clang-22 clang++-22 libclang-22-dev \
    && rm -rf /var/lib/apt/lists/* /tmp/llvm.sh
WORKDIR /workspace
COPY . .
COPY --from=frontend /workspace/desktop/dist /workspace/desktop/dist
RUN cargo build --locked --manifest-path desktop/src-tauri/Cargo.toml \
    --features ci-virtual-capture --bin proctoring-virtual-capture

FROM python:3.12-slim-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates openssl libxdo3 libssl3 libayatana-appindicator3-1 librsvg2-2 \
    libwebkit2gtk-4.1-0 libpipewire-0.3-0 libspa-0.2-modules libdbus-1-3 \
    libasound2 libavcodec59 libavformat59 libavutil57 libswscale6 \
    libswresample4 \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /workspace/desktop/src-tauri/target/debug/proctoring-virtual-capture \
    /usr/local/bin/proctoring-virtual-capture
WORKDIR /workspace
