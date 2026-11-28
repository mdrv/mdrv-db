#!/usr/bin/env bash
# After a release: the tag, the GitHub release, crates.io, the three npm
# packages and the AUR must all say the same version, the GitHub release must
# hold the release assets and nothing else, and the AUR package must checksum
# the very crate crates.io holds. Reads public pages only.
#
#   scripts/release-verify.sh 0.6.5 [--wait [seconds]]
#
# Two of the five are not there the moment the workflow is green: npm answers
# "Your package is being processed and may take a few minutes to become
# available" (seen on 0.6.5), and the AUR's plain view served the previous
# PKGBUILD for a minute after its update. --wait asks again until everything
# agrees, for 600 seconds unless given another number. A tag that fails its
# check ends the run at once: that one is a fact of the clone, not of the
# network.
set -euo pipefail
cd "$(dirname "$0")/.."

V=${1:-}
VER='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
WAIT=0
usage() {
  echo "usage: scripts/release-verify.sh <x.y.z> [--wait [seconds]]" >&2
  exit 2
}
case $# in
  1) ;;
  2 | 3) [ "$2" = --wait ] || usage; WAIT=${3:-600} ;;
  *) usage ;;
esac
[[ $V =~ $VER && $WAIT =~ ^[0-9]+$ ]] || usage
TAG=v$V
REPO=$(grep -m1 '^repository = ' Cargo.toml | sed 's/repository = "\(.*\)"/\1/')
fail=0
good() { echo "  ok    $*"; }
bad() { echo "  FAIL  $*" >&2; fail=$((fail + 1)); }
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

REPORT=$(mktemp "${TMPDIR:-/tmp}/mdrv-db-release-verify.XXXXXX")
trap 'rm -rf "$REPORT"' EXIT
deadline=$(( $(date +%s) + WAIT ))
while :; do
  fail=0
  tag_ok=1
  {
    echo "release $TAG"

    # 1. the tag and the commit it names: annotated, and saying its version in
    #    all seven places (the check the release workflow starts with)
    HAVE_TAG=0
    if git rev-parse -q --verify "refs/tags/$TAG^{commit}" >/dev/null; then
      HAVE_TAG=1
      if OUT=$(scripts/tag-check.sh "$TAG" 2>&1); then good "$OUT"
      else
        tag_ok=0
        bad "tag $TAG is not a release tag:"
        printf '%s\n' "$OUT" | sed 's/^/          /' >&2
      fi
    else
      tag_ok=0
      bad "no tag $TAG in this clone (git fetch --tags)"
    fi

    # 2. the GitHub release and its assets: one archive per target of the
    #    release matrix, the two installers and the checksums, and no other
    #    file (the workflow downloads artifacts by name pattern, so a stray
    #    one would be noticed here)
    API=${REPO/#https:\/\/github.com\//https:\/\/api.github.com\/repos\/}
    ASSETS=$(get "$API/releases/tags/$TAG" | json '" ".join(sorted(a["name"] for a in d["assets"]))' || true)
    if [ -z "$ASSETS" ]; then
      bad "no GitHub release for $TAG (is the workflow finished?)"
    else
      WANT="install.sh install.ps1 SHA256SUMS.txt"
      if [ "$HAVE_TAG" = 1 ]; then WF=$(git show "$TAG:.github/workflows/release.yml"); else WF=$(cat .github/workflows/release.yml); fi
      TARGETS=()
      while IFS= read -r t; do TARGETS+=("$t"); done \
        < <(printf '%s\n' "$WF" | grep -o 'target: [a-z0-9_-]*' | sed 's/target: //' | sort -u)
      for t in ${TARGETS[@]+"${TARGETS[@]}"}; do
        case $t in *windows*) WANT="$WANT mdrv-db-v$V-$t.zip" ;; *) WANT="$WANT mdrv-db-v$V-$t.tar.gz" ;; esac
      done
      read -r -a WANTED <<<"$WANT"
      read -r -a GIVEN <<<"$ASSETS"
      MISSING=
      EXTRA=
      for a in "${WANTED[@]}"; do
        case " $ASSETS " in *" $a "*) ;; *) MISSING="$MISSING $a" ;; esac
      done
      for a in "${GIVEN[@]}"; do
        case " $WANT " in *" $a "*) ;; *) EXTRA="$EXTRA $a" ;; esac
      done
      if [ -z "$MISSING$EXTRA" ]; then good "GitHub release has all ${#WANTED[@]} assets, and nothing else"
      else
        [ -z "$MISSING" ] || bad "GitHub release lacks:$MISSING"
        [ -z "$EXTRA" ] || bad "GitHub release holds what is no release asset:$EXTRA"
      fi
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

    # 4. npm: the version, with `latest` pointing at it (what a plain
    #    `bun add @mdrv/db` installs)
    for p in db db-config db-events; do
      GOT=$(get "https://registry.npmjs.org/@mdrv%2F$p/$V" | json 'd["version"]' || true)
      LATEST=$(get "https://registry.npmjs.org/@mdrv%2F$p" | json 'd["dist-tags"]["latest"]' || true)
      if [ "$GOT" != "$V" ]; then bad "npm does not have @mdrv/$p $V"
      elif [ "$LATEST" != "$V" ]; then bad "npm has @mdrv/$p $V, but latest is ${LATEST:-unset}"
      else good "npm has @mdrv/$p $V, and latest points at it"
      fi
    done

    # 5. the AUR: the version, and the same checksum crates.io holds. The
    #    PKGBUILD is read for its pkgver first: a plain view that still serves
    #    the previous package would otherwise be reported as a wrong checksum.
    GOT=$(get "https://aur.archlinux.org/rpc/v5/info?arg[]=mdrv-db" | json 'd["results"][0]["Version"] if d.get("results") else ""' || true)
    if [[ $GOT == "$V"-* ]]; then good "AUR has mdrv-db $GOT"
    elif [ -n "$GOT" ]; then bad "AUR has mdrv-db $GOT, not $V"
    else bad "AUR does not have mdrv-db"; fi
    PKGBUILD=$(get "https://aur.archlinux.org/cgit/aur.git/plain/PKGBUILD?h=mdrv-db" || true)
    AVER=$(printf '%s\n' "$PKGBUILD" | sed -n 's/^pkgver=\(.*\)$/\1/p')
    ACK=$(printf '%s\n' "$PKGBUILD" | sed -n "s/^sha256sums=('\([0-9a-f]*\)')\$/\1/p")
    if [ "$AVER" != "$V" ]; then
      bad "the AUR's PKGBUILD says pkgver ${AVER:-none}, not $V"
    elif [ -z "$CK" ]; then bad "AUR checksum cannot be compared: crates.io gave none"
    elif [ "$ACK" = "$CK" ]; then good "AUR checksums the crate crates.io serves ($CK)"
    else bad "AUR checksum ${ACK:-none} != crates.io checksum $CK"
    fi
  } > "$REPORT" 2>&1
  now=$(date +%s)
  if [ "$fail" -eq 0 ] || [ "$tag_ok" -eq 0 ] || [ "$now" -ge "$deadline" ]; then break; fi
  grep '  FAIL' "$REPORT" >&2 || true
  echo "  not everywhere yet: asking again in 20 s, for up to $((deadline - now)) s more" >&2
  sleep 20
done

cat "$REPORT"
if [ "$fail" -eq 0 ]; then
  echo "release $TAG agrees everywhere"
  exit 0
fi
if [ "$tag_ok" -eq 1 ] && [ "$WAIT" -eq 0 ]; then
  echo "right after a release, npm and the AUR lag a few minutes behind the workflow: --wait" >&2
fi
echo "release $TAG does not agree everywhere" >&2
exit 1
