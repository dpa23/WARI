#!/usr/bin/env bash
# Verificación completa: formato, clippy, tests y huérfanos.
set -euo pipefail
cd "$(dirname "$0")/.."
source "$HOME/.cargo/env" 2>/dev/null || true
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
echo "check: ok"
