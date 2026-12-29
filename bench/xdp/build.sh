#!/bin/sh
# Inside the container: compile the sources from stdin as a commit.
set -e
[ -f "/cache/$1/server" ] && [ -f "/cache/$1/client" ] && { cat > /dev/null; exit; }
mkdir -p /src "/cache/$1" && tar -xm -C /src && cd /src
export CARGO_HOME=/cache/cargo CARGO_TARGET_DIR=/cache/build
export RUSTFLAGS="-C target-cpu=native -C force-frame-pointers=yes"
cargo build --release --locked --quiet -p client
cargo build --release --locked --quiet -p server \
    --config 'profile.release.lto="fat"' --config profile.release.codegen-units=1
cp /cache/build/release/server /cache/build/release/client "/cache/$1"
