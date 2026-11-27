#!/usr/bin/env bash
# Tag HEAD with its own version: an annotated tag v<x.y.z>, the kind the
# release rule wants (it keeps its tagger and date). The tree must be clean
# and say that one version everywhere; `just bump` is what moves it. The tag
# is then checked the way a push checks it, so a bad one is caught here.
set -euo pipefail
cd "$(dirname "$0")/.."

[ -z "$(git status --porcelain)" ] || { echo "refusing: uncommitted changes. A tag names a commit, not a tree." >&2; git status --short >&2; exit 1; }
scripts/version-check.sh >/dev/null
V=$(grep -m1 '^version = ' Cargo.toml | sed 's/version = "\(.*\)"/\1/')
TAG=v$V
BRANCH=$(git rev-parse --abbrev-ref HEAD)
REMOTE=$(git remote | head -1)

if git rev-parse -q --verify "refs/tags/$TAG" >/dev/null; then
  echo "refusing: tag $TAG exists already, on $(git rev-parse --short "$TAG^{commit}")" >&2
  exit 1
fi
git tag -a "$TAG" -m "mdrv-db $V"
scripts/tag-check.sh "$TAG"
echo "tagged $TAG on $(git rev-parse --short HEAD)"
echo "push it with: git push ${REMOTE:-<remote>} $BRANCH --follow-tags"
