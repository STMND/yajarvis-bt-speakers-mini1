FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive \
    RUSTUP_HOME=/usr/local/rustup \
    CARGO_HOME=/usr/local/cargo \
    PATH=/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl git xz-utils zip unzip gcc libc6-dev python3 python3-pip \
    && rm -rf /var/lib/apt/lists/*

# Install Zig 0.14.0 via PyPI (ziglang wheel) - fast and gives exact glibc 2.17 armhf + aarch64-musl cross-compilation
RUN pip3 install --no-cache-dir --break-system-packages --retries 10 --timeout 120 "ziglang==0.14.0" \
    && printf '#!/bin/sh\nexec python3 -m ziglang "$@"\n' > /usr/local/bin/zig \
    && chmod +x /usr/local/bin/zig \
    && zig version

# Install Rust stable + aarch64-unknown-linux-musl target
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable \
    && rustup target add aarch64-unknown-linux-musl \
    && rustc --version && cargo --version

WORKDIR /work
