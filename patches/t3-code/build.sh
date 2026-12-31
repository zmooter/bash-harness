#!/usr/bin/env bash
set -euo pipefail

if (( $# > 1 )) || [[ $# == 1 && $1 != --install ]]; then
    echo "Usage: $0 [--install]" >&2
    exit 2
fi

cd "$(dirname "$0")/../.."
export CARGO_TARGET_DIR="$PWD/target/t3-code"
mkdir -p "$CARGO_TARGET_DIR"
work=$(mktemp -d target/t3-code/build.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
cp -R Cargo.toml Cargo.lock src tests "$work/"
git apply --directory="$work" patches/t3-code/*.patch
(
    cd "$work"
    # Different patch sets share Cargo's cache. Reuse dependencies, not the harness.
    cargo clean --locked --release -p bash-harness
    cargo test --locked --release
    cargo build --locked --release
)

binary="$CARGO_TARGET_DIR/release/bash-harness"
if [[ ${1:-} == --install ]]; then
    mkdir -p "$HOME/.local/bin"
    tmp=$(mktemp "$HOME/.local/bin/.bash-harness.XXXXXXXX")
    trap 'rm -rf -- "$work"; rm -f -- "$tmp"' EXIT
    install -m 755 "$binary" "$tmp"
    binary="$HOME/.local/bin/bash-harness"
    mv -fT "$tmp" "$binary"
fi
echo "$binary"
