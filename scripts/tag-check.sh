#!/usr/bin/env bash
# A tag pushed to GitHub starts the release, so it is checked before the push:
# annotated (it keeps its tagger and date), named vX.Y.Z, and pointing at a
# commit that carries its version everywhere a release writes it.
#
# Which tags, in this order:
#   - the names given as arguments (`just tag-check v0.6.5`; the release
#     workflow passes the tag it runs on, and that step is the gate that
#     holds whatever a clone's hooks did or did not do);
#   - at a push: the release tags (v*) sitting on the commits being pushed.
#     prek does not hand git's ref lines to a hook. It runs the pre-push hooks
#     once, for the first pushed ref that carries commits the remote lacks,
#     and names that range in PRE_COMMIT_FROM_REF and PRE_COMMIT_TO_REF (the
#     range its own check-signed-commit hook reads). A tag pushed on its own,
#     once its commit is on the remote, starts no hook at all.
#   - by hand, with no argument: the tag of the version in the working tree.
set -euo pipefail
cd "$(dirname "$0")/.."

VER='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'

check_tag() { # v<x.y.z>
  local tag=$1 kind out
  [[ ${tag#v} =~ $VER ]] || { echo "tag $tag is not vX.Y.Z, and every v* tag starts the release workflow" >&2; return 1; }
  git rev-parse -q --verify "refs/tags/$tag^{commit}" >/dev/null || { echo "tag $tag is not in this clone" >&2; return 1; }
  kind=$(git cat-file -t "$tag" 2>/dev/null || echo missing)
  case $kind in
    tag) ;;
    commit)
      echo "$tag is a lightweight tag. The release wants an annotated one, which keeps its tagger and date." >&2
      echo "  git tag -a -f $tag -m 'mdrv-db ${tag#v}' && git push -f <remote> $tag" >&2
      return 1 ;;
    *)
      echo "$tag is a $kind here, neither a tag nor a commit" >&2
      return 1 ;;
  esac
  if out=$(scripts/version-check.sh --tag "$tag" 2>&1); then
    echo "$tag is annotated, and $out"
  else
    printf '%s\n' "$out" >&2
    return 1
  fi
}

tags=()
if [ $# -gt 0 ]; then
  tags=("$@")
elif [ -n "${PRE_COMMIT_TO_REF:-}" ]; then # a push, through prek
  if [ -n "${PRE_COMMIT_FROM_REF:-}" ]; then
    range=$PRE_COMMIT_FROM_REF..$PRE_COMMIT_TO_REF
  else
    range=$PRE_COMMIT_TO_REF # a root push has no base
  fi
  mapfile -t pushed < <(git rev-list "$range")
  declare -A in_pushed=()
  for c in "${pushed[@]}"; do in_pushed[$c]=1; done
  mapfile -t vt < <(git tag --list 'v*')
  for t in "${vt[@]}"; do
    c=$(git rev-parse -q --verify "refs/tags/$t^{commit}")
    [ -z "${in_pushed[$c]:-}" ] || tags+=("$t")
  done
  if [ ${#tags[@]} -eq 0 ]; then
    echo "no release tag among the $(git rev-list --count "$range") commits being pushed"
    exit 0
  fi
else # by hand
  V=$(grep -m1 '^version = ' Cargo.toml | sed 's/version = "\(.*\)"/\1/' || true)
  if git rev-parse -q --verify "refs/tags/v$V" >/dev/null; then
    tags=("v$V")
  else
    echo "no tag v$V yet: just tag makes it"
    exit 0
  fi
fi

fail=0
for t in "${tags[@]}"; do check_tag "$t" || fail=1; done
[ "$fail" -eq 0 ] || exit 1
