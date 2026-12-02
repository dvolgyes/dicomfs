#!/bin/bash
# Usage: scripts/build-static.sh [cargo build flags]
# Builds a static dicomfs for this machine's architecture with musl, in a Rust Alpine
# container, and prints the path of the binary. Needs docker and readelf.
set -euo pipefail
image=rust:1.100.1-alpine@sha256:18f976945a72e7862f00f6aa3b3c96e4abb0db4316dbb098498b0eb1b936c915
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
channel=$(sed -n 's/^channel = "\(.*\)"$/\1/p' "$root/rust-toolchain.toml")
tag=${image#rust:}
tag=${tag%%-alpine@*}
if [ "$channel" != "$tag" ]; then
  echo "build-static.sh: the image has Rust $tag, but rust-toolchain.toml asks for $channel" >&2
  exit 1
fi
target=$(uname -m)-unknown-linux-musl
out=$root/target/static
registry=${CARGO_HOME:-$HOME/.cargo}/registry
mkdir -p "$out" "$registry"
docker run --rm -u "$(id -u):$(id -g)" \
  -e CARGO_HOME=/cargo -e RUSTUP_TOOLCHAIN="$channel" -e CARGO_TARGET_DIR=/target \
  -e CARGO_PROFILE_RELEASE_STRIP=symbols -e CARGO_TERM_COLOR \
  -v "$registry:/cargo/registry" -v "$root:/src:ro" -v "$out:/target" -w /src \
  "$image" cargo build --release --locked -p dicomfs --target "$target" "$@" >&2
bin=$out/$target/release/dicomfs
if readelf -d "$bin" | grep -q NEEDED || readelf -l "$bin" | grep -q INTERP; then
  echo "build-static.sh: $bin links shared libraries" >&2
  exit 1
fi
"$bin" --version >&2
echo "$bin"
