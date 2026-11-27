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
#     names that range in PRE_COMMIT_FROM_REF and PRE_COMMIT_TO_REF (the
#     range its own check-signed-commit hook reads) and the remote in
#     PRE_COMMIT_REMOTE_NAME. A tag pushed on its own, once its commit is on
#     the remote, starts no hook at all.
#     There is one exception, and only there: a lightweight tag that the
#     remote holds already, as the same object. Such a tag was published
#     before this rule existed (v0.2.0 to v0.6.4 are), and a published tag
#     is left as it is: moving it would run the release of a version that
#     is out.
#   - by hand, with no argument: the tag of the version in the working tree.
set -euo pipefail
cd "$(dirname "$0")/.."

VER='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
NL='
'

check_tag() { # v<x.y.z> [remote whose copy may be a tag published before the rule]
  local tag=$1 published=${2:-} kind out sha have
  [[ ${tag#v} =~ $VER ]] || { echo "tag $tag is not vX.Y.Z, and every v* tag starts the release workflow" >&2; return 1; }
  git rev-parse -q --verify "refs/tags/$tag^{commit}" >/dev/null || { echo "tag $tag is not in this clone" >&2; return 1; }
  kind=$(git cat-file -t "$tag" 2>/dev/null || echo missing)
  case $kind in
    tag) ;;
    commit)
      if [ -n "$published" ]; then
        sha=$(git rev-parse "refs/tags/$tag")
        if have=$(GIT_TERMINAL_PROMPT=0 git ls-remote --tags -- "$published" "refs/tags/$tag" 2>/dev/null); then
          if [ "$(printf '%s\n' "$have" | cut -f1)" = "$sha" ]; then
            echo "$tag is a lightweight tag on $published already: a published tag is left as it is"
            return 0
          fi
        else
          echo "$tag is a lightweight tag; remote '$published' could not be asked whether it holds that tag already" >&2
        fi
      fi
      echo "$tag is a lightweight tag. The release wants an annotated one, which keeps its tagger and date." >&2
      echo "  while it is on no remote: git tag -a -f $tag -m 'mdrv-db ${tag#v}'" >&2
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
  published= # a named tag is checked the way the release workflow checks it
elif [ -n "${PRE_COMMIT_TO_REF:-}" ]; then # a push, through prek
  if [ -n "${PRE_COMMIT_FROM_REF:-}" ]; then
    range=$PRE_COMMIT_FROM_REF..$PRE_COMMIT_TO_REF
  else
    range=$PRE_COMMIT_TO_REF # a root push has no base
  fi
  count=$(git rev-list --count "$range")
  pushed=$NL$(git rev-list "$range")$NL
  vt=()
  while IFS= read -r t; do vt+=("$t"); done < <(git tag --list 'v*')
  for t in ${vt[@]+"${vt[@]}"}; do
    c=$(git rev-parse -q --verify "refs/tags/$t^{commit}") || continue
    case $pushed in *"$NL$c$NL"*) tags+=("$t") ;; esac
  done
  if [ ${#tags[@]} -eq 0 ]; then
    echo "no release tag among the $count commits being pushed"
    exit 0
  fi
  published=${PRE_COMMIT_REMOTE_NAME:-${PRE_COMMIT_REMOTE_URL:-}}
else # by hand
  published=
  V=$(scripts/version.sh)
  if git rev-parse -q --verify "refs/tags/v$V" >/dev/null; then
    tags=("v$V")
  else
    echo "no tag v$V yet: just tag makes it"
    exit 0
  fi
fi

fail=0
for t in ${tags[@]+"${tags[@]}"}; do check_tag "$t" "$published" || fail=1; done
[ "$fail" -eq 0 ] || exit 1
