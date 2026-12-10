#!/usr/bin/env bash
# Verificación completa: formato, clippy, tests y huérfanos.
set -euo pipefail
cd "$(dirname "$0")/.."
# Con el rustup de Homebrew (macOS) no existe, y un `source` fallido termina el
# bash 3.2 de macOS aunque lleve `|| true`.
if [ -f "$HOME/.cargo/env" ]; then
    source "$HOME/.cargo/env"
fi
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
echo "check: ok"
