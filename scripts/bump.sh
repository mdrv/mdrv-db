#!/usr/bin/env bash
# Move every place a release writes its version to <x.y.z>, then commit.
#
#   scripts/bump.sh 0.6.5
#
# Refuses a tree with uncommitted changes, a version that does not come after
# the current one, and a version that has a tag already. The tag is the next
# step, `just tag`: a second, deliberate step.
set -euo pipefail
cd "$(dirname "$0")/.."

NEW=${1:-}
SEMVER='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z.-]+)?$'
[[ $NEW =~ $SEMVER ]] || { echo "usage: scripts/bump.sh <x.y.z> (got '$NEW')" >&2; exit 2; }
[ -z "$(git status --porcelain)" ] || { echo "refusing: uncommitted changes. Commit or stash them first:" >&2; git status --short >&2; exit 1; }
OLD=$(grep -m1 '^version = ' Cargo.toml | sed 's/version = "\(.*\)"/\1/')

# succeeds when $1 is a later release than $2: the three numbers first, then
# a pre-release before the release it names, two pre-releases as text
newer() {
  local a=${1%%-*} b=${2%%-*}
  if [ "$a" != "$b" ]; then
    [ "$(printf '%s\n%s\n' "$b" "$a" | sort -t. -k1,1n -k2,2n -k3,3n | tail -1)" = "$a" ]
  elif [ "$1" = "$2" ]; then
    return 1
  elif [[ $2 == *-* && $1 != *-* ]]; then
    return 0
  elif [[ $1 == *-* && $2 == *-* ]]; then
    [[ ${1#*-} > ${2#*-} ]]
  else
    return 1
  fi
}
newer "$NEW" "$OLD" || { echo "refusing: $NEW does not come after $OLD" >&2; exit 1; }
if git rev-parse -q --verify "refs/tags/v$NEW" >/dev/null; then
  echo "refusing: tag v$NEW exists already" >&2
  exit 1
fi

FILES=(Cargo.toml crates/mdrv-db-napi/Cargo.toml packages/db/package.json packages/db-config/package.json packages/db-events/package.json README.md)
for f in "${FILES[@]}"; do [ -f "$f" ] || { echo "refusing: $f is missing" >&2; exit 1; }; done

# The tree was clean a moment ago, so it is also the record of what the files
# said: any failure below puts them back.
if ! (
  set -e
  sed -i "s/^version = \"$OLD\"\$/version = \"$NEW\"/" Cargo.toml
  sed -i "s/^\(mdrv-db = {.*\)version = \"$OLD\"/\1version = \"$NEW\"/" crates/mdrv-db-napi/Cargo.toml
  for f in packages/db/package.json packages/db-config/package.json packages/db-events/package.json; do
    sed -i "s/\"version\": \"$OLD\"/\"version\": \"$NEW\"/" "$f"
  done
  sed -i "s/Current release: \*\*v$OLD\*\*/Current release: **v$NEW**/" README.md
  cargo update --workspace --offline # the two Cargo.lock entries
  scripts/version-check.sh
); then
  git checkout -q -- Cargo.lock "${FILES[@]}"
  echo "the bump did not finish: the tree is as it was, nothing is committed" >&2
  exit 1
fi
git commit -q -am "chore: release v$NEW"
echo "committed: $(git log -1 --format=%h) chore: release v$NEW"
echo "next: just tag"
