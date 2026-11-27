#!/usr/bin/env bash
# The binstall metadata in crates/mdrv-db/Cargo.toml must describe exactly the
# archives the release workflow builds. Both of its templates are rendered for
# every target of the release matrix and compared with the names the workflow
# gives the archive and the binary inside it.
# shellcheck disable=SC2016  # the strings quote the workflow's own $VARIABLES, unexpanded on purpose
set -euo pipefail
cd "$(dirname "$0")/.."

META=crates/mdrv-db/Cargo.toml
WF=.github/workflows/release.yml
V=$(scripts/version.sh)
REPO=$(grep -m1 '^repository = ' Cargo.toml | sed 's/repository = "\(.*\)"/\1/')
fail=0
bad() { echo "binstall metadata out of step with $WF: $*" >&2; fail=1; }

field() { sed -n "s/^$1 = \"\\(.*\\)\"\$/\\1/p" "$META"; }
PKG_URL=$(field pkg-url)
BIN_DIR=$(field bin-dir)
[ -n "$PKG_URL" ] && [ -n "$BIN_DIR" ] || {
  echo "no [package.metadata.binstall] pkg-url / bin-dir in $META" >&2
  exit 1
}

# The workflow's own names: the directory (D), the binary's path in it, and
# the two archive forms.
grep -q '^ *D=mdrv-db-v\$V-\$T$' "$WF" || bad 'expected the line D=mdrv-db-v$V-$T'
grep -q '^ *cp \$B pkg/\$D/mdrv-db\$EXE$' "$WF" || bad 'expected cp $B pkg/$D/mdrv-db$EXE'
grep -q 'tar.exe -a -cf \$D\.zip -C pkg \$D$' "$WF" || bad 'expected the Windows archive to be $D.zip'
grep -q '^ *tar -czf \$D\.tar\.gz -C pkg \$D$' "$WF" || bad 'expected the archive to be $D.tar.gz'
# the main table's value; the Windows override below has its own
[ "$(field pkg-fmt | head -1)" = tgz ] || bad 'pkg-fmt must be tgz'

# One archive per target: a zip with an .exe on Windows, tar.gz elsewhere,
# the same choice the workflow makes.
render() { # template, target, archive suffix, binary extension
  local out=$1
  out=${out//\{ repo \}/$REPO}
  out=${out//\{ name \}/mdrv-db}
  out=${out//\{ version \}/$V}
  out=${out//\{ target \}/$2}
  out=${out//\{ archive-suffix \}/$3}
  out=${out//\{ bin \}/mdrv-db}
  out=${out//\{ binary-ext \}/$4}
  printf '%s' "$out"
}
TARGETS=()
while IFS= read -r t; do TARGETS+=("$t"); done \
  < <(grep -o 'target: [a-z0-9_-]*' "$WF" | sed 's/target: //' | sort -u)
for T in ${TARGETS[@]+"${TARGETS[@]}"}; do
  case $T in *windows*) S=.zip; X=.exe ;; *) S=.tar.gz; X= ;; esac
  D=mdrv-db-v$V-$T
  [ "$(render "$PKG_URL" "$T" "$S" "$X")" = "$REPO/releases/download/v$V/$D$S" ] \
    || bad "pkg-url does not name the release asset $D$S"
  [ "$(render "$BIN_DIR" "$T" "$S" "$X")" = "$D/mdrv-db$X" ] \
    || bad "bin-dir does not name $D/mdrv-db$X inside the archive"
done
grep -q "^\\[package\\.metadata\\.binstall\\.overrides\\.x86_64-pc-windows-msvc\\]$" "$META" \
  || bad 'no zip override for the Windows target'

[ "$fail" -eq 0 ] && echo "binstall metadata matches the release archives: $V"
exit $fail
