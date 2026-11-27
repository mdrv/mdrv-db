#!/usr/bin/env bash
# Every place a release writes its version must say the same thing: the
# workspace version, Cargo.lock, the three npm packages, the README line and
# the napi crate's path dependency. Every workflow must build with the
# toolchain pinned in rust-toolchain.toml. A version is X.Y.Z: the release
# workflow publishes to the AUR as well, and a makepkg pkgver takes no hyphen,
# so a pre-release cannot go out this way.
#
#   scripts/version-check.sh               the working tree
#   scripts/version-check.sh --tag vX.Y.Z  the commit the tag points at, which
#                                          must say X.Y.Z everywhere (git hands
#                                          a tag to the release workflow with no
#                                          working tree of its own to compare)
set -euo pipefail
cd "$(dirname "$0")/.."

usage() {
  echo "usage: scripts/version-check.sh [--tag vX.Y.Z]" >&2
  exit 2
}
TAG=
case $# in
  0) ;;
  2) [ "$1" = "--tag" ] || usage; TAG=$2 ;;
  *) usage ;;
esac
fail=0
bad() { echo "$*" >&2; fail=1; }

# X.Y.Z as semver writes a release version (no leading zeros)
VER='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'

# read <path>: the working tree's file, or the tagged commit's
if [ -n "$TAG" ]; then
  V=${TAG#v}
  [[ $V =~ $VER ]] || { echo "tag $TAG is not vX.Y.Z" >&2; exit 2; }
  git rev-parse -q --verify "$TAG^{commit}" >/dev/null || { echo "no tag $TAG in this clone (git fetch --tags)" >&2; exit 1; }
  read_file() { git show "$TAG:$1" 2>/dev/null || true; }
else
  V=$(grep -m1 '^version = ' Cargo.toml | sed 's/version = "\(.*\)"/\1/' || true)
  read_file() { cat "$1"; }
fi
[[ $V =~ $VER ]] || bad "'$V' is not X.Y.Z"
workflow_files() { # the .yml and .yaml files of .github/workflows, bare names
  local f
  if [ -n "$TAG" ]; then
    git ls-tree --name-only "$TAG" .github/workflows/ 2>/dev/null | sed 's#.*/##' | grep -E '\.ya?ml$' || true
  else
    for f in .github/workflows/*.yml .github/workflows/*.yaml; do [ -e "$f" ] && basename "$f"; done
  fi
}

# has <path> <fixed string>. `-c`, not `-q`: it reads the whole file, so the
# writer never dies of SIGPIPE under pipefail.
has() { read_file "$1" | grep -cF -- "$2" >/dev/null; }

[ "$(read_file Cargo.toml | grep -m1 '^version = ' | sed 's/version = "\(.*\)"/\1/')" = "$V" ] \
  || bad "version mismatch in Cargo.toml (expected $V)"
for f in packages/db/package.json packages/db-config/package.json packages/db-events/package.json; do
  has "$f" "\"version\": \"$V\"" || bad "version mismatch in $f (expected $V)"
done
has README.md "Current release: **v$V**" || bad "version mismatch in README.md (expected v$V)"
# The napi crate depends on the core crate by path and by version. The version
# is a caret requirement, so one that is left behind still builds until the
# next minor release (0.7.0 does not satisfy ^0.6.4).
NAPI=crates/mdrv-db-napi/Cargo.toml
read_file "$NAPI" | grep -cE "^mdrv-db = \{.*version = \"$V\"" >/dev/null \
  || bad "version mismatch on the mdrv-db path dependency in $NAPI (expected $V)"
# Cargo.lock repeats the version of both workspace crates; a lock left behind
# fails every `--locked` build, which is every build the workflows make.
for c in mdrv-db mdrv-db-napi; do
  read_file Cargo.lock | grep -A1 "^name = \"$c\"$" | grep -c "^version = \"$V\"$" >/dev/null \
    || bad "version mismatch in Cargo.lock (the $c entry; expected $V)"
done

# Every workflow builds with the toolchain pinned in rust-toolchain.toml; the
# AUR package takes the same pin. A workflow left on another version would
# test or release with a compiler the pin does not name.
R=$(read_file rust-toolchain.toml | sed -n 's/^channel = "\(.*\)"$/\1/p')
[ -n "$R" ] || bad "rust-toolchain.toml names no channel"
P=$(for wf in $(workflow_files); do read_file ".github/workflows/$wf"; done \
  | grep -E '^[[:space:]]*- uses: dtolnay/rust-toolchain@[0-9]' \
  | sed 's/.*rust-toolchain@//; s/[^0-9.].*//' | sort -u | paste -sd' ' || true)
[ -n "$P" ] || bad "no workflow pins dtolnay/rust-toolchain"
[ "$P" = "$R" ] || bad "toolchain pins in the workflows [$P] != rust-toolchain.toml [$R]"

if [ "$fail" -ne 0 ]; then
  exit 1
elif [ -n "$TAG" ]; then
  echo "$TAG: its commit says $V in all 7 places, and its workflows pin Rust $R"
else
  echo "versions in sync: $V"
fi
