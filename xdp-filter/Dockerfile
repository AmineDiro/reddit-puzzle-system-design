# Compiles the filter: docker build -o server/src xdp-filter
FROM rust:1-bookworm AS build
RUN rustup toolchain install nightly --profile minimal --component rust-src
# Ready-made: compiling the linker needs all of LLVM.
RUN curl -sSfL https://github.com/cargo-bins/cargo-binstall/releases/latest/download/cargo-binstall-$(uname -m)-unknown-linux-musl.tgz \
    | tar -xz -C /usr/local/bin && cargo binstall -y bpf-linker@0.13.0
WORKDIR /src
COPY . .
RUN RUSTFLAGS="-C linker=bpf-linker" cargo +nightly build --release --locked \
    --target bpfel-unknown-none -Z build-std=core

FROM scratch
COPY --from=build /src/target/bpfel-unknown-none/release/xdp-filter /xdp-filter.o
