#!/usr/bin/env bash
# After a release: the tag, the GitHub release, crates.io, the three npm
# packages and the AUR must all say the same version, and the AUR package must
# checksum the very crate crates.io holds. Reads public pages only.
#
#   scripts/release-verify.sh 0.6.5
set -euo pipefail
cd "$(dirname "$0")/.."

V=${1:-}
SEMVER='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z.-]+)?$'
[[ $V =~ $SEMVER ]] || { echo "usage: scripts/release-verify.sh <x.y.z>" >&2; exit 2; }
TAG=v$V
REPO=$(grep -m1 '^repository = ' Cargo.toml | sed 's/repository = "\(.*\)"/\1/')
fail=0
good() { echo "  ok    $*"; }
bad() { echo "  FAIL  $*" >&2; fail=1; }
# One request at the start names a network problem for what it is; the rest
# fail quietly, each with its own line.
PROBE=$(curl -fsS -m 15 -o /dev/null https://api.github.com 2>&1) || { echo "cannot reach api.github.com: $PROBE" >&2; exit 1; }
get() { curl -fsSL -m 30 -A "mdrv-db-release-verify" "$1" 2>/dev/null || true; }
# json <python expression on d>: prints it, or nothing when the page lacks it
json() {
  python3 -c 'import json, sys
try:
    d = json.load(sys.stdin)
    print('"$1"')
except Exception:
    pass'
}

echo "release $TAG"

# 1. the tag and the commit it names
HAVE_TAG=0
if git rev-parse -q --verify "refs/tags/$TAG^{commit}" >/dev/null; then
  HAVE_TAG=1
  if [ "$(git cat-file -t "refs/tags/$TAG")" = tag ]; then good "tag $TAG is annotated"
  else bad "tag $TAG is lightweight (the release wants an annotated one)"; fi
  if OUT=$(scripts/version-check.sh --tag "$TAG" 2>&1); then good "its commit says $V in all 7 places"
  else bad "its commit does not say $V everywhere: $(printf '%s' "$OUT" | tr '\n' ';')"; fi
else
  bad "no tag $TAG in this clone (git fetch --tags)"
fi

# 2. the GitHub release and its assets: one archive per target of the release
#    matrix, the two installers and the checksums
API=${REPO/#https:\/\/github.com\//https://api.github.com/repos/}
ASSETS=$(get "$API/releases/tags/$TAG" | json '" ".join(sorted(a["name"] for a in d["assets"]))' || true)
if [ -z "$ASSETS" ]; then
  bad "no GitHub release for $TAG (is the workflow finished?)"
else
  WANT="install.sh install.ps1 SHA256SUMS.txt"
  if [ "$HAVE_TAG" = 1 ]; then WF=$(git show "$TAG:.github/workflows/release.yml"); else WF=$(cat .github/workflows/release.yml); fi
  mapfile -t TARGETS < <(printf '%s\n' "$WF" | grep -o 'target: [a-z0-9_-]*' | sed 's/target: //' | sort -u)
  for t in "${TARGETS[@]}"; do
    case $t in *windows*) WANT="$WANT mdrv-db-v$V-$t.zip" ;; *) WANT="$WANT mdrv-db-v$V-$t.tar.gz" ;; esac
  done
  read -r -a WANTED <<<"$WANT"
  MISSING=
  for a in "${WANTED[@]}"; do
    case " $ASSETS " in *" $a "*) ;; *) MISSING="$MISSING $a" ;; esac
  done
  if [ -z "$MISSING" ]; then good "GitHub release has all ${#WANTED[@]} assets"
  else bad "GitHub release lacks:$MISSING"; fi
fi

# 3. crates.io: the version, and the checksum of the .crate it serves
CK=
GOT=$(get "https://crates.io/api/v1/crates/mdrv-db/$V" | json 'd["version"]["num"] + " " + d["version"]["checksum"]' || true)
if [[ $GOT == "$V "* ]]; then
  CK=${GOT#"$V "}
  good "crates.io has mdrv-db $V"
else
  bad "crates.io does not have mdrv-db $V"
fi

# 4. npm
for p in db db-config db-events; do
  GOT=$(get "https://registry.npmjs.org/@mdrv%2F$p/$V" | json 'd["version"]' || true)
  if [ "$GOT" = "$V" ]; then good "npm has @mdrv/$p $V"; else bad "npm does not have @mdrv/$p $V"; fi
done

# 5. the AUR: the version, and the same checksum crates.io holds
GOT=$(get "https://aur.archlinux.org/rpc/v5/info?arg[]=mdrv-db" | json 'd["results"][0]["Version"] if d.get("results") else ""' || true)
if [[ $GOT == "$V"-* ]]; then good "AUR has mdrv-db $GOT"
elif [ -n "$GOT" ]; then bad "AUR has mdrv-db $GOT, not $V"
else bad "AUR does not have mdrv-db"; fi
ACK=$(get "https://aur.archlinux.org/cgit/aur.git/plain/PKGBUILD?h=mdrv-db" \
  | sed -n "s/^sha256sums=('\([0-9a-f]*\)')\$/\1/p" || true)
if [ -z "$CK" ]; then bad "AUR checksum cannot be compared: crates.io gave none"
elif [ "$ACK" = "$CK" ]; then good "AUR checksums the crate crates.io serves ($CK)"
else bad "AUR checksum ${ACK:-none} != crates.io checksum $CK"; fi

if [ "$fail" -eq 0 ]; then
  echo "release $TAG agrees everywhere"
  exit 0
fi
echo "release $TAG does not agree everywhere" >&2
exit 1
