FROM rustlang/rust:nightly-bookworm@sha256:1cffc8abb35856fc24974e058999dbaabc29a0f0e78d8a03174c457c375ae69e AS tools

ENV PATH="/usr/local/cargo/bin:${PATH}"

RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        clang \
        libclang-rt-dev \
        binutils \
        cmake \
        llvm \
        nasm \
        ninja-build \
        perl \
        pkg-config \
        python3 \
    && rm -rf /var/lib/apt/lists/*

RUN rustup toolchain install nightly-2026-12-14 --profile minimal \
    && rustup component add llvm-tools-preview --toolchain nightly-2026-12-14 \
    && rustup toolchain install 1.100.1 --profile minimal \
        --component clippy,rustfmt \
    && cargo +nightly-2026-12-14 install cargo-fuzz --version 0.13.2 --locked

ENV CC=clang \
    CXX=clang++ \
    AR=llvm-ar \
    CFLAGS="-fsanitize=address -fno-omit-frame-pointer -fsanitize-coverage=inline-8bit-counters,pc-table,trace-cmp" \
    CXXFLAGS="-fsanitize=address -fno-omit-frame-pointer -fsanitize-coverage=inline-8bit-counters,pc-table,trace-cmp" \
    CMAKE_GENERATOR=Ninja

WORKDIR /work

# Crubit's C++20 support headers need delayed static_assert in templates.
# Keep the default compiler available for the relocated consumer test.
FROM tools AS sdk
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        clang-19 libclang-19-dev llvm-19 \
    && rm -rf /var/lib/apt/lists/*
ENV PATH="/usr/lib/llvm-19/bin:${PATH}" LIBCLANG_PATH="/usr/lib/llvm-19/lib"

FROM tools AS fuzz
