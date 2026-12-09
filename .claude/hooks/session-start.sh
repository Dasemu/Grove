#!/usr/bin/env bash
# Cloud sessions start from a fresh clone: install what tests and lint need.
set -euo pipefail
[ "${CLAUDE_CODE_REMOTE:-}" = true ] || exit 0
cd "$CLAUDE_PROJECT_DIR"
if [ "$(id -u)" = 0 ]; then
  apt-get update -qq
  apt-get install -y -qq pkg-config libdbus-1-dev libfontconfig1-dev libxkbcommon-dev libwayland-dev
fi
rustup component add clippy rustfmt
cargo fetch --locked
