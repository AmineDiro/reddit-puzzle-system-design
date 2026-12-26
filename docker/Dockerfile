# Release images: --target server, --target loadgen.
# Build from the repository root: docker build -f docker/Dockerfile --target server .
FROM rust:1-bookworm AS sources
RUN apt-get update && apt-get install -y cmake clang pkg-config && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY protocol ./protocol
COPY server ./server
COPY client ./client

FROM sources AS build-server
RUN cargo build --release --locked -p server

FROM sources AS build-loadgen
RUN cargo build --release --locked -p client

FROM debian:bookworm-slim AS server
RUN apt-get update && apt-get install -y libzstd1 && rm -rf /var/lib/apt/lists/*
COPY --from=build-server /src/target/release/server /usr/local/bin/server
EXPOSE 4433/udp
# Memory in pages of 2 MB, not 4 KB: the CPU has fewer addresses to look up.
# The second value lets the heap grow in steps of 64 MB, to fill such pages.
ENV GLIBC_TUNABLES=glibc.malloc.hugetlb=1:glibc.malloc.top_pad=67108864
# io_uring is blocked by Docker's default seccomp profile. Run with
# --privileged, or with docker/seccomp-io-uring.json as compose.bench.yml does.
CMD ["server"]

FROM debian:bookworm-slim AS loadgen
COPY --from=build-loadgen /src/target/release/client /loadgen
WORKDIR /
