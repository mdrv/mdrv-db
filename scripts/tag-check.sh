#!/usr/bin/env bash
# A tag pushed to GitHub starts the release, so it is checked before the push:
# annotated (it keeps its tagger and date), and pointing at a commit that
# carries the tag's version everywhere a release writes it.
#
# Only tags named v* are looked at: they are the ones the release workflow
# starts on. git's pre-push hook hands the refs over on stdin, one line per
# ref: the local ref, its sha, the remote ref, its sha. prek passes the same
# four fields as arguments.
set -euo pipefail
cd "$(dirname "$0")/.."

check_ref() { # local ref, local sha, remote ref, remote sha
  local ref=$3 sha=$2 tag=${3#refs/tags/} kind
  case $ref in
    refs/tags/v*) ;;
    *) return 0 ;;
  esac
  case $sha in
    *[!0]*) ;;
    *) return 0 ;; # all zeros: the tag is being deleted, nothing is pushed
  esac
  kind=$(git cat-file -t "$sha" 2>/dev/null || echo missing)
  case $kind in
    tag) ;;
    commit)
      echo "$ref is a lightweight tag. The release wants an annotated one, which keeps its tagger and date." >&2
      echo "  git tag -a -f $tag -m 'mdrv-db ${tag#v}' && git push -f <remote> $tag" >&2
      return 1 ;;
    *)
      echo "$ref: $sha is neither a tag nor a commit in this clone" >&2
      return 1 ;;
  esac
  scripts/version-check.sh --tag "$tag"
}

if [ $# -gt 0 ]; then
  while [ $# -ge 4 ]; do check_ref "$1" "$2" "$3" "$4"; shift 4; done
elif [ -t 0 ]; then
  echo "usage: scripts/tag-check.sh <local ref> <local sha> <remote ref> <remote sha> ..." >&2
  echo "       (a push hands the refs to the pre-push hook; there is nothing to check by hand)" >&2
  exit 2
else
  while read -r lref lsha rref rsha; do check_ref "$lref" "$lsha" "$rref" "$rsha"; done
fi
