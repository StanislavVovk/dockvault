#!/bin/sh
set -eu

REPO_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
BIN="${DOCKVAULT_BIN_DIR:-${INFRA_CHECKER_BIN_DIR:-$HOME/.local/bin}}/dockvault"

if [ ! -x "$BIN" ]; then
    sh "$REPO_DIR/install.sh"
fi
exec "$BIN" "$@"
