FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y ca-certificates curl wget gnupg software-properties-common build-essential pkg-config libssl-dev cmake git python3 nsis nsis-pluginapi wine64 xvfb xauth file unzip && wget -qO /tmp/llvm.sh https://apt.llvm.org/llvm.sh && chmod +x /tmp/llvm.sh && /tmp/llvm.sh 22 && apt-get install -y clang-22 lld-22 llvm-22 && rm /tmp/llvm.sh
ENV PATH=/root/.cargo/bin:/usr/lib/llvm-22/bin:$PATH
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain 1.100.0 --profile minimal && rustup target add x86_64-pc-windows-msvc && cargo install --locked --version 0.24.2 cargo-xwin
RUN curl -fsSL https://deb.nodesource.com/setup_22.x | bash - && apt-get install -y nodejs
ENV RC_x86_64_pc_windows_msvc=/usr/lib/llvm-22/bin/llvm-rc
RUN dpkg --add-architecture i386 && apt-get update && apt-get install -y --no-install-recommends wine32:i386
WORKDIR /workspace/desktop
