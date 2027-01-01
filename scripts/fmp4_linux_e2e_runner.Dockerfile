FROM node:22-bookworm AS frontend
WORKDIR /workspace/desktop
COPY desktop/package.json desktop/package-lock.json ./
COPY desktop/scripts/wdio-domutils/ ./scripts/wdio-domutils/
RUN npm ci
COPY desktop/ ./
RUN npm run build

FROM node:22-bookworm AS review-sdk
WORKDIR /workspace/sdks/react-review
COPY sdks/react-review/package.json sdks/react-review/package-lock.json ./
RUN npm ci
COPY sdks/react-review/ ./
RUN npm run build

FROM rust:1.100-bookworm AS build
ENV CARGO_NET_RETRY=10 CARGO_HTTP_TIMEOUT=60 \
    CC=clang-22 CXX=clang++-22 LIBCLANG_PATH=/usr/lib/llvm-14/lib
RUN apt-get update && apt-get install -y --no-install-recommends \
    build-essential curl ca-certificates clang-22 clang++-22 libclang-14-dev \
    file libxdo-dev libssl-dev \
    libayatana-appindicator3-dev librsvg2-dev libwebkit2gtk-4.1-dev \
    libpipewire-0.3-dev libspa-0.2-dev libdbus-1-dev libasound2-dev \
    libavcodec-dev libavformat-dev libavutil-dev libswscale-dev \
    libswresample-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /workspace
COPY . .
COPY --from=frontend /workspace/desktop/dist /workspace/desktop/dist
RUN cargo build --locked --manifest-path desktop/src-tauri/Cargo.toml \
    --features ci-virtual-capture --bin proctoring-virtual-capture

FROM python:3.12-slim-bookworm AS review-browser
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates openssl nodejs npm chromium \
    && rm -rf /var/lib/apt/lists/*
COPY --from=review-sdk /workspace/sdks/react-review/dist /opt/proctoring-review/dist
COPY --from=review-sdk /workspace/sdks/react-review/package.json /opt/proctoring-review/package.json
COPY scripts/react-review-browser/package.json scripts/react-review-browser/package-lock.json /opt/review-browser/
RUN PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm ci --prefix /opt/review-browser \
    && ln -s /opt/review-browser/node_modules /opt/proctoring-review/node_modules
COPY scripts/react-review-browser/index.html scripts/react-review-browser/main.jsx /opt/review-browser/
WORKDIR /workspace

FROM review-browser
RUN apt-get update && apt-get install -y --no-install-recommends \
    libxdo3 libssl3 libayatana-appindicator3-1 librsvg2-2 \
    libwebkit2gtk-4.1-0 libpipewire-0.3-0 libspa-0.2-modules libdbus-1-3 \
    libasound2 libavcodec59 libavformat59 libavutil57 libswscale6 libswresample4 \
    && rm -rf /var/lib/apt/lists/*
RUN pip install --no-cache-dir livekit==1.3.0
COPY --from=build /workspace/desktop/src-tauri/target/debug/proctoring-virtual-capture \
    /usr/local/bin/proctoring-virtual-capture
WORKDIR /workspace
