#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
profile=${1:-release}
if [ "$#" -gt 1 ]; then
    echo 'usage: scripts/package-macos.sh [debug|release]' >&2
    exit 2
fi
case "$profile" in
    debug) set -- ;;
    release) set -- --release ;;
    *) echo 'usage: scripts/package-macos.sh [debug|release]' >&2; exit 2 ;;
esac
artifacts=$(mktemp)
trap 'rm -f "$artifacts"' EXIT
cargo build --locked --bin atum --message-format=json-render-diagnostics "$@" > "$artifacts"
python3 scripts/bundle-macos.py "$artifacts" "$profile"
