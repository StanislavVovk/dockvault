#!/bin/sh
set -eu

REPO_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
BIN="${INFRA_CHECKER_BIN_DIR:-$HOME/.local/bin}/infra-checker"

if [ ! -x "$BIN" ]; then
    sh "$REPO_DIR/install.sh"
fi
exec "$BIN" "$@"
