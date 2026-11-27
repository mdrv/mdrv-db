#!/usr/bin/env bash
# The CLI embeds crates/mdrv-db/console-dist, and the crate's build.rs copies
# packages/console/dist into it. Three things must agree: the console source,
# packages/console/dist as built from it, and the embedded copy. A console
# change committed without a rebuild would ship a stale console.
#
# The working tree is asked whether its two copies agree: when they do not,
# the next cargo build would rewrite the embedded copy, which a hook must
# never do. The last commit is asked whether its copies are what its source
# builds: a push sends commits, not a working tree. The console is built in a
# temporary copy of the committed files, so nothing in the tree is written.
#
#   scripts/console-check.sh
set -euo pipefail
cd "$(dirname "$0")/.."
EMBED=crates/mdrv-db/console-dist
W=$(mktemp -d "${TMPDIR:-/tmp}/mdrv-db-console-check.XXXXXX")
trap 'rm -rf "$W"' EXIT

# show <title> <output of diff -rq>: the first lines of what differs
show() {
  echo "$1:" >&2
  printf '%s\n' "$2" | sed -n "s#$W/##g; 1,6p" | sed 's/^/  /' >&2
}
FIX="run \`just console\`, then commit packages/console/dist and $EMBED"

D=$(diff -rq packages/console/dist "$EMBED" 2>&1 || true)
if [ -n "$D" ]; then
  show "packages/console/dist and the embedded copy differ in the working tree" "$D"
  echo "a cargo build would copy the first over the second. $FIX." >&2
  exit 1
fi

git archive HEAD packages/console "$EMBED" | tar -x -C "$W"
# quiet while it works; the log is shown when it does not
if ! (cd "$W/packages/console" && bun install --frozen-lockfile && bun run build -- --outDir "$W/build" --emptyOutDir) >"$W/build.log" 2>&1; then
  sed -n '1,40p' "$W/build.log" >&2
  echo "the console of commit $(git rev-parse --short HEAD) does not build" >&2
  exit 1
fi

fail=0
D=$(diff -rq "$W/build" "$W/packages/console/dist" 2>&1 || true)
if [ -n "$D" ]; then
  show "packages/console/dist of commit $(git rev-parse --short HEAD) is not what its console source builds" "$D"
  fail=1
fi
D=$(diff -rq "$W/packages/console/dist" "$W/$EMBED" 2>&1 || true)
if [ -n "$D" ]; then
  show "$EMBED of commit $(git rev-parse --short HEAD) differs from its packages/console/dist" "$D"
  fail=1
fi
[ "$fail" -eq 0 ] || { echo "$FIX." >&2; exit 1; }
echo "the console source, packages/console/dist and the embedded copy agree ($(git rev-parse --short HEAD))"
