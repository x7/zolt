#!/bin/sh
# Builds Zolt and installs it to ~/.zolt, or to the folder given as $1.
set -e
cd "$(dirname "$0")"
target=${1:-$HOME/.zolt}
cargo build --release
mkdir -p "$target/bin" "$target/lib"
cp target/release/zolt "$target/bin/zolt"
cp target/release/libzolt_runtime.a "$target/lib/libzolt_runtime.a"
echo "installed to $target"
case ":$PATH:" in
    *":$target/bin:"*) ;;
    *) echo "add it to your PATH with: export PATH=\"$target/bin:\$PATH\"" ;;
esac
