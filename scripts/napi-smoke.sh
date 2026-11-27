#!/usr/bin/env bash
# Build the npm addon from this tree, put it where packages/db's loader looks,
# and run both smokes: the addon's, then the event kit's on top of it. What it
# writes is git-ignored (the .node file and node_modules). Linux and macOS.
set -euo pipefail
cd "$(dirname "$0")/.."

# the loader tries mdrv-db.<os>-<arch>-gnu.node, then mdrv-db.<os>-<arch>.node
case $(uname -s) in
  Linux) OS=linux; LIB=libmdrv_db_napi.so ;;
  Darwin) OS=darwin; LIB=libmdrv_db_napi.dylib ;;
  *) echo "the addon smoke runs on Linux and macOS, not $(uname -s)" >&2; exit 1 ;;
esac
case $(uname -m) in
  x86_64) ARCH=x64 ;;
  aarch64 | arm64) ARCH=arm64 ;;
  *) echo "no addon name for $(uname -m)" >&2; exit 1 ;;
esac
ADDON=packages/db/mdrv-db.$OS-$ARCH
if [ "$OS" = linux ]; then ADDON=$ADDON-gnu; fi

cargo build --release --locked -p mdrv-db-napi
cp "target/release/$LIB" "$ADDON.node"
bun packages/db/smoke.ts

# the event kit imports @mdrv/db: link the package in the repo, as CI does, so
# the smoke runs against the addon built above and not a registry copy
mkdir -p packages/db-events/node_modules/@mdrv
ln -sfn ../../../db packages/db-events/node_modules/@mdrv/db
bun packages/db-events/smoke.ts
