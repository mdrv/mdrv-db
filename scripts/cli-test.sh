#!/usr/bin/env bash
# Comprehensive CLI test for mdrv-db. Run from repo root:
#   bash scripts/cli-test.sh
# shellcheck disable=SC2015  # `[ cond ] && ok "..." || bad "..."` is the idiom of this file; ok and bad always return 0
set -u
BIN=target/release/mdrv-db
T=/tmp/opencode/cli-test
S=/tmp/mdrv-db-selftest
PASS=0; FAIL=0
ok()  { PASS=$((PASS+1)); echo "ok   - $1"; }
bad() { FAIL=$((FAIL+1)); echo "FAIL - $1"; }
check() { # desc, expected_exit, actual_exit
  if [ "$2" = "$3" ]; then ok "$1 (exit $3)"; else bad "$1 (expected exit $2, got $3)"; fi
}
expect_contains() { # desc, haystack, needle
  if printf '%s' "$2" | grep -q "$3"; then ok "$1"; else bad "$1 (missing: $3)"; fi
}
expect_fixed() { # desc, haystack, literal (expect_contains takes a regex: `*` and friends differ)
  if printf '%s\n' "$2" | grep -qF -- "$3"; then ok "$1"; else bad "$1 (missing: $3)"; fi
}
partial_dir() { # succeeds when a *.partial entry was left under $1
  local f
  for f in "$1"/*.partial; do [ -e "$f" ] && return 0; done
  return 1
}

rm -rf "$T" "$S"; mkdir -p "$T"

# --- 1. completion + help navigation
OUT=$($BIN completion 2>&1) && expect_contains "completion (bare) prints carapace spec" "$OUT" "name: mdrv-db" || bad "completion failed"
OUT=$($BIN completion print 2>&1) && expect_contains "completion print spec" "$OUT" "name: mdrv-db" || bad "completion print failed"
OUT=$($BIN completion print --shell zsh 2>&1) && expect_contains "completion print --shell zsh" "$OUT" "#compdef mdrv-db" || bad "completion print --shell zsh failed"
if $BIN carapace install >/dev/null 2>&1; then bad "carapace subcommand should be gone"; else ok "carapace subcommand removed"; fi
OUT=$($BIN --help 2>&1)
for sub in init info dump verify backup restore rebuild repair checkpoint prune config daemon completion blob selftest; do
  expect_contains "help lists '$sub'" "$OUT" "$sub"
done

# --- 2. config with temp config (never touches real one)
export MDRV_DB_CONFIG=$T/config.toml
cat > "$T/config.toml" << 'EOF'
[defaults]
durability = "per-write"
[sched]
data_root = "/nonexistent-mdrv-cli-root"
[db.t1]
name = "Test One"
data_dir = "$T/t1"
EOF
# init t1 via CLI (config data_dir uses literal $T for substitution check)
sed -i "s|\$T|$T|g" "$T/config.toml"
OUT=$($BIN config 2>&1); check "config render" 0 $?
expect_contains "config lists t1" "$OUT" "t1"
expect_contains "config says durability is a label" "$OUT" "display only"
OUT=$($BIN config --check 2>&1); check "config --check before init" 1 $?
OUT=$($BIN --config "$T/config.toml" config 2>&1); check "global --config flag" 0 $?
expect_contains "--config override renders" "$OUT" "Test One"

# --- 3. init (skeleton + engine bootstrap + name from config)
OUT=$($BIN init "$T/t1" 2>&1); check "init t1" 0 $?
expect_contains "init prints name from config" "$OUT" "name 't1'"
[ -d "$T/t1/live/fjall" ] && ok "init created live/fjall" || bad "init missing live/fjall"
[ -d "$T/t1/recovery" ] && ok "init created recovery/" || bad "init missing recovery/"
OUT=$($BIN config --check 2>&1); check "config --check after init" 0 $?
[ "$(stat -c %a "$T/t1")" = 700 ] && ok "init makes the data dir owner-only" || bad "data dir mode $(stat -c %a "$T/t1")"
[ "$(stat -c %a "$T/t1/live")" = 700 ] && ok "init makes live/ owner-only" || bad "live mode $(stat -c %a "$T/t1/live")"
[ "$(stat -c %a "$T/t1/recovery")" = 700 ] && ok "init makes recovery/ owner-only" || bad "recovery mode"

# --- 2b. config --set: typed values, quoted strings, bare words, arrays
cat > "$T/set.toml" << 'EOF'
# fleet header
[db.app1]
name = "One"
EOF
S() { $BIN config --file "$T/set.toml" --set "$1" >/dev/null 2>&1; }
S 'db.app1.backup.cron="30 3 * * *"'; check "config --set quoted string" 0 $?
S 'db.app1.backup.cron=30 3 * * *'; check "config --set bare string" 0 $?
expect_fixed "bare value kept verbatim" "$(cat "$T/set.toml")" 'cron = "30 3 * * *"'
S 'db.app1.labels=[school, generation 2026]'; check "config --set bare array" 0 $?
expect_fixed "bare array is a string array" "$(cat "$T/set.toml")" 'labels = ["school", "generation 2026"]'
S 'db.app1.backup.retention_days=14'; check "config --set integer" 0 $?
expect_contains "integer typed" "$(cat "$T/set.toml")" 'retention_days = 14'
S 'db.app1.title=My App'; check "config --set bare word" 0 $?
expect_contains "header comment survives --set" "$(cat "$T/set.toml")" '# fleet header'
[ "$(stat -c %a "$T/set.toml")" = 600 ] && ok "config written owner-only" || bad "config mode $(stat -c %a "$T/set.toml")"
[ ! -e "$T/set.toml.tmp" ] && ok "config --set leaves no temp file" || bad "temp file left behind"

# --- 4. selftest (crash matrix: 8 scenarios)
OUT=$($BIN selftest "$S" 2>&1); RC=$?
check "selftest all scenarios" 0 $RC
# exact count: grep -q 8 would also match 18/28/80
[ "$(printf '%s\n' "$OUT" | grep -c '^PASS')" = "8" ] && ok "8 PASS lines" || bad "expected 8 PASS lines, got: $(printf '%s\n' "$OUT" | grep -c '^PASS')"
printf '%s\n' "$OUT" | grep -q '^FAIL' && bad "selftest had FAIL lines" || ok "no FAIL lines"

# --- 5. info + dump on a populated selftest db
DB=$S/fault_none_fsync_true
[ -d "$DB/live/fjall" ] || DB=$S/random-abort-137_fsync_1
OUT=$($BIN info "$DB" 2>&1); check "info on populated db" 0 $?
expect_contains "info shows applied_lsn" "$OUT" "applied_lsn"
expect_contains "info shows wal keyspace" "$OUT" "wal"
OUT=$($BIN dump wal "$DB" --limit 3 2>&1); check "dump wal" 0 $?
OUT=$($BIN dump wal "$DB" --filter 'v2' --json --limit 2 2>&1); check "dump wal --filter --json" 0 $?
expect_contains "json line has lsn" "$OUT" '"lsn"'
OUT=$($BIN dump wal "$DB" --actor selftest --status committed --reverse --limit 2 2>&1); check "dump wal --actor --status --reverse" 0 $?
OUT=$($BIN dump report "$DB" --limit 3 2>&1); check "dump report" 0 $?
OUT=$($BIN dump marks "$DB" --status pending --limit 3 2>&1); check "dump marks --status" 0 $?
OUT=$($BIN dump idem "$DB" --limit 3 2>&1); check "dump idem" 0 $?
OUT=$($BIN dump meta "$DB" 2>&1); check "dump meta" 0 $?
expect_contains "meta has db_name" "$OUT" "db_name"
OUT=$($BIN dump raw "$DB" meta 2>&1); check "dump raw meta" 0 $?
$BIN dump wal "$DB" --bogus >/dev/null 2>&1; check "dump bad flag rejected" 2 $?
$BIN dump wal "$T/nope" >/dev/null 2>&1; check "dump guard: missing dir" 1 $?
$BIN info "$T/nope" >/dev/null 2>&1; check "info guard: missing dir" 1 $?

# --- 6. verify live + fence
OUT=$($BIN verify "$DB" 2>&1); check "verify live" 0 $?
expect_contains "verify reports fence" "$OUT" '"fence"'

# --- 7. backup → verify backup → tamper → restore
OUT=$($BIN backup "$DB" 2>&1); check "backup default dest" 0 $?
BK=$(printf '%s\n' "$OUT" | grep -o '/tmp/mdrv-db-selftest/[^ ]*recovery/[0-9]*-offline' | head -1)
[ -n "$BK" ] && ok "backup dest resolved: $BK" || bad "no backup dest parsed"
[ -f "$BK/manifest.json" ] && ok "manifest.json exists" || bad "missing manifest.json"
[ "$(stat -c %a "$BK")" = 700 ] && ok "backup dir is owner-only" || bad "backup dir mode $(stat -c %a "$BK")"
[ "$(stat -c %a "$BK/manifest.json")" = 600 ] && ok "manifest.json is owner-only" || bad "manifest mode $(stat -c %a "$BK/manifest.json")"
OUT=$($BIN verify "$BK" 2>&1); check "verify backup dir" 0 $?
expect_contains "backup verify checked files" "$OUT" '"files"'
# tamper
TARGET=$(find "$BK" -name '*.db' | head -1)
printf 'X' | dd of="$TARGET" bs=1 seek=100 conv=notrunc 2>/dev/null
$BIN verify "$BK" >/dev/null 2>&1; check "tampered backup detected" 1 $?
# fresh backup for restore
rm -rf "$BK"; $BIN backup "$DB" >/dev/null 2>&1
BK=$(printf '%s\n' "$($BIN backup "$DB" 2>&1)" | grep -o '/tmp/mdrv-db-selftest/[^ ]*recovery/[0-9]*-offline' | head -1)
REST=$T/restored
OUT=$($BIN restore "$BK" "$REST" 2>&1); check "restore to new dir" 0 $?
expect_contains "restore verifies" "$OUT" 'verify'
[ -d "$REST/live/fjall" ] && ok "restored into live/ layout" || bad "restore missing live/fjall"
OUT=$($BIN info "$REST" 2>&1); check "info on restored" 0 $?
$BIN restore "$BK" "$REST" >/dev/null 2>&1; check "restore refuses overwrite" 1 $?
# a backup is built beside its destination and published by one rename
mkdir -p "$T/bk-full" && printf 'keep' > "$T/bk-full/keep.txt"
OUT=$($BIN backup "$DB" --dest "$T/bk-full" 2>&1); check "backup: non-empty dest refused" 1 $?
expect_contains "non-empty dest explained" "$OUT" "not empty"
[ "$(cat "$T/bk-full/keep.txt")" = "keep" ] && ok "non-empty dest untouched" || bad "dest clobbered"
partial_dir "$T" && bad "partial dir left behind" || ok "refused backup leaves no .partial dir"
mkdir -p "$T/bk-empty"
OUT=$($BIN backup "$DB" --dest "$T/bk-empty" 2>&1); check "backup: existing empty dest accepted" 0 $?
[ -f "$T/bk-empty/manifest.json" ] && ok "backup into empty dest has a manifest" || bad "empty dest backup has no manifest"
partial_dir "$T" && bad "partial dir left behind" || ok "no .partial dir after a good backup"
[ -z "$(find "$T/bk-empty" -name '.staging')" ] && ok "backup never carries .staging" || bad ".staging copied into the backup"
# regression: a flat-layout envelope (fjall/ at the root) must not be
# shadowed by a fresh live/ dir created by restore
mkdir -p "$T/flatdb/fjall" "$T/fakebk"
printf '{ "name": "x" }' > "$T/fakebk/manifest.json"
OUT=$($BIN restore "$T/fakebk" "$T/flatdb" 2>&1); check "restore refuses flat layout" 1 $?
expect_contains "flat refusal explains" "$OUT" "flat-layout"

# --- 8. checkpoint / prune
OUT=$($BIN checkpoint "$DB" --compact 2>&1); check "checkpoint --compact" 0 $?
OUT=$($BIN prune "$DB" 2>&1); check "prune" 0 $?
OUT=$($BIN verify "$DB" 2>&1); check "verify after checkpoint" 0 $?

# --- 8b. fleet daemon (isolated config: scheduled backup + verify + retention) ---
DCFG=$T/daemon.toml
cat > "$DCFG" << EOF
[db.dtest]
data_dir = "$T/dtest"

[db.dtest.backup]
cron = "0 3 * * *"
retention_days = 7
EOF
OUT=$(MDRV_DB_CONFIG=$DCFG $BIN init "$T/dtest" 2>&1); check "daemon: init dtest" 0 $?
OUT=$(MDRV_DB_CONFIG=$DCFG $BIN daemon run dtest --once 2>&1); check "daemon run --once" 0 $?
expect_contains "daemon job reports ok" "$OUT" "\[dtest\] ok"
[ -f "$T/dtest/daemon-state.json" ] && ok "daemon state written" || bad "daemon state missing"
[ "$(stat -c %a "$T/dtest/daemon-state.json")" = 600 ] && ok "daemon state is owner-only" || bad "daemon-state mode $(stat -c %a "$T/dtest/daemon-state.json")"
OUT=$(MDRV_DB_CONFIG=$DCFG $BIN daemon status 2>&1); check "daemon status" 0 $?
expect_contains "status shows dtest" "$OUT" "dtest"
expect_contains "status --json emits rows" "$(MDRV_DB_CONFIG=$DCFG $BIN daemon status --json 2>&1)" '"slug": "dtest"'
N1=$(find "$T/dtest/recovery" -maxdepth 1 -name '*-daemon' | wc -l)
MDRV_DB_CONFIG=$DCFG $BIN daemon run dtest --once >/dev/null 2>&1
N2=$(find "$T/dtest/recovery" -maxdepth 1 -name '*-daemon' | wc -l)
[ "$N1" = 1 ] && [ "$N2" = 2 ] && ok "second run adds a backup" || bad "backup count $N1 -> $N2"
sed -i 's/retention_days = 7/retention_days = 0/' "$DCFG"
MDRV_DB_CONFIG=$DCFG $BIN daemon run dtest --once >/dev/null 2>&1
N3=$(find "$T/dtest/recovery" -maxdepth 1 -name '*-daemon' | wc -l)
[ "$N3" = 1 ] && ok "retention prunes old, keeps newest" || bad "retention left $N3 backups"
# only a dir with its manifest is a backup: one named like a backup
# without it is neither counted nor pruned; a day-old partial dir is swept
mkdir -p "$T/dtest/recovery/9999999999999-daemon/junk" "$T/dtest/recovery/.stale.partial/x"
touch -d '2 days ago' "$T/dtest/recovery/.stale.partial"
NB=$(MDRV_DB_CONFIG=$DCFG $BIN daemon status --json 2>&1 | grep -o '"backups": [0-9]*' | head -1)
[ "$NB" = '"backups": 1' ] && ok "a dir without manifest.json is not counted" || bad "counted a manifest-less dir: $NB"
OUT=$(MDRV_DB_CONFIG=$DCFG $BIN daemon run dtest --once 2>&1)
expect_contains "a stale partial dir is swept" "$OUT" "removed 1 unfinished backup dir(s)"
[ -d "$T/dtest/recovery/9999999999999-daemon/junk" ] && ok "manifest-less dir left alone" || bad "prune deleted a dir that is not a backup"
[ ! -d "$T/dtest/recovery/.stale.partial" ] && ok "stale partial dir removed" || bad "stale partial dir kept"
rm -rf "$T/dtest/recovery/9999999999999-daemon"
# disk guard + keep=N retention
sed -i 's/retention_days = 0/min_free = "9999G"\nkeep = 2/' "$DCFG"
OUT=$(MDRV_DB_CONFIG=$DCFG $BIN daemon run dtest --once 2>&1)
expect_contains "disk guard skips" "$OUT" "insufficient free"
sed -i 's/min_free = "9999G"/min_free = 0/' "$DCFG"
MDRV_DB_CONFIG=$DCFG $BIN daemon run dtest --once >/dev/null 2>&1
MDRV_DB_CONFIG=$DCFG $BIN daemon run dtest --once >/dev/null 2>&1
NG=$(find "$T/dtest/recovery" -maxdepth 1 -name '*-daemon' | wc -l)
[ "$NG" = 2 ] && ok "keep=2 caps backups" || bad "keep left $NG backups"
cat > "$DCFG" << EOF
[db.bad]
data_dir = "$T/nodir"

[db.bad.backup]
cron = "not a cron"
EOF
OUT=$(MDRV_DB_CONFIG=$DCFG $BIN daemon run --once 2>&1); check "bad cron rejected" 1 $?
expect_contains "bad cron message" "$OUT" "bad cron"
OUT=$(MDRV_DB_CONFIG=$DCFG $BIN daemon status 2>&1); check "status rejects bad cron" 1 $?
OUT=$(MDRV_DB_CONFIG=$DCFG $BIN daemon run ghost --once 2>&1); check "unknown slug rejected" 1 $?
# a schedule with no occurrence left is a config error as well: up to 0.6.4
# the daemon took it and fell back to one run a day
cat > "$DCFG" << EOF
[db.never]
data_dir = "$T/nodir"

[db.never.backup]
cron = "0 0 31 2 *"
EOF
OUT=$(MDRV_DB_CONFIG=$DCFG $BIN daemon run --once 2>&1); check "never-firing cron rejected" 1 $?
expect_fixed "never-firing message names slug and rule" "$OUT" "[never] cron '0 0 31 2 *' never fires"
OUT=$(MDRV_DB_CONFIG=$DCFG $BIN daemon status 2>&1); check "status rejects never-firing cron" 1 $?

# daemon install only prints the systemctl steps; the unit it writes stops gently
OUT=$(XDG_CONFIG_HOME="$T/xdgi" $BIN daemon install 2>&1); check "daemon install" 0 $?
UNIT="$T/xdgi/systemd/user/mdrv-db.service"
expect_contains "install names the unit" "$OUT" "unit written"
expect_contains "install leaves enabling to systemctl" "$OUT" "systemctl --user enable --now mdrv-db"
expect_contains "unit: NoNewPrivileges" "$(cat "$UNIT" 2>/dev/null)" "NoNewPrivileges=yes"
expect_contains "unit: PrivateTmp" "$(cat "$UNIT" 2>/dev/null)" "PrivateTmp=yes"
expect_contains "unit: waits for a running job" "$(cat "$UNIT" 2>/dev/null)" "TimeoutStopSec=120"

# --- daemon server mode (REST + SSE + console) ---
# fresh config: [db.bad] from the bad-cron section would abort boot
cat > "$DCFG" << EOF
# sched.data_root keeps the single-instance lock inside the fixture;
# otherwise the daemon flocks the machine-default root and fails when
# any real mdrv-db daemon is running.
[sched]
data_root = "$T/daemon-root"

[db.dtest]
data_dir = "$T/dtest"

[db.dtest.backup]
cron = "0 3 * * *"
retention_days = 7
EOF
if command -v curl >/dev/null; then
    B=http://127.0.0.1:8391
    MDRV_DB_ADMIN_TOKEN=tok MDRV_DB_CONFIG=$DCFG $BIN daemon run --port 8391 >"$T/daemon-http.log" 2>&1 &
    DPID=$!
    sleep 1
    check "console served" 0 0; [ "$(curl -s -o /dev/null -w '%{http_code}' $B/)" = 200 ] || { echo FAIL: console; FAIL=$((FAIL+1)); }
    check "api unauthorized" 0 0; [ "$(curl -s -o /dev/null -w '%{http_code}' $B/api/status)" = 401 ] || { echo FAIL: unauth; FAIL=$((FAIL+1)); }
    check "healthz open" 0 0; [ "$(curl -s -o /dev/null -w '%{http_code}' $B/healthz)" = 200 ] || { echo FAIL: healthz; FAIL=$((FAIL+1)); }
    check "version unauthorized" 0 0; [ "$(curl -s -o /dev/null -w '%{http_code}' $B/api/version)" = 401 ] || { echo FAIL: ver-unauth; FAIL=$((FAIL+1)); }
    curl -s -c "$T/jar" -H 'content-type: application/json' -d '{"token":"tok"}' "$B/login" >/dev/null
    expect_contains "version authed" "$(curl -s -b "$T/jar" $B/api/version)" '"version"'
    expect_contains "status json" "$(curl -s -b "$T/jar" $B/api/status)" "dtest"
    timeout 3 curl -s -N -b "$T/jar" "$B/api/events" > "$T/sse.txt" &
    SPID=$!
    sleep 0.5
    expect_contains "backup-now ok" "$(curl -s -b "$T/jar" -X POST $B/api/slugs/dtest/backup)" '"last_result":"ok"'
    wait $SPID 2>/dev/null
    SSE=$(cat "$T/sse.txt")
    expect_contains "sse status frame" "$SSE" '"type":"status"'
    expect_contains "sse job.started" "$SSE" '"type":"job.started"'
    expect_contains "sse job.finished" "$SSE" '"type":"job.finished"'
    # regression: dot-segment paths must never escape the console dir
    # (curl --path-as-is keeps the ../ segments; without it curl collapses
    # them client-side and the bug would not be exercised)
    check "console traversal blocked" 0 0
    [ "$(curl -s --path-as-is -o /dev/null -w '%{http_code}' $B/../../../../../etc/passwd)" = 404 ] || { echo FAIL: traversal; FAIL=$((FAIL+1)); }
    # SIGTERM with a console stream open: the stream ends by itself and the
    # daemon exits (it neither waits on the stream nor hangs on it)
    curl -s -N -b "$T/jar" "$B/api/events" > "$T/sse-stop.txt" &
    CPID=$!
    sleep 0.5
    kill -TERM $DPID
    STOPPED=no
    for _ in $(seq 1 40); do
        kill -0 $DPID 2>/dev/null || { STOPPED=yes; break; }
        sleep 0.25
    done
    if [ $STOPPED = yes ]; then ok "SIGTERM stops the daemon with a console stream open"; else bad "daemon alive 10s after SIGTERM"; fi
    wait $DPID 2>/dev/null
    expect_contains "the open stream ends with a stopping event" "$(cat "$T/sse-stop.txt" 2>/dev/null)" '"type":"stopping"'
    kill $CPID 2>/dev/null; wait $CPID 2>/dev/null
else
    echo "skip: curl not available"
fi
cat > "$DCFG" << EOF
[db.alias]
data_dir = "$T/nodir-alias"

[db.alias.backup]
cron = "daily"
EOF
OUT=$(MDRV_DB_CONFIG=$DCFG $BIN daemon status 2>&1); check "cron alias 'daily' accepted" 0 $?
expect_contains "alias row rendered" "$OUT" "alias"
# `hourly` means every hour (it ran at 00:00 daily up to 0.6.4): the next
# run the daemon stores is an hour away at most. It is measured from now,
# not from the start of the run: one that straddles the top of the hour
# would look a few seconds late otherwise. The second of slack is for a
# clock read in whole seconds.
cat > "$DCFG" << EOF
[db.hourly]
data_dir = "$T/hdb"

[db.hourly.backup]
cron = "hourly"
EOF
MDRV_DB_CONFIG=$DCFG $BIN init "$T/hdb" >/dev/null 2>&1
OUT=$(MDRV_DB_CONFIG=$DCFG $BIN daemon run hourly --once 2>&1); check "cron alias 'hourly' accepted" 0 $?
J=$(MDRV_DB_CONFIG=$DCFG $BIN daemon status --json 2>&1)
LAST=$(echo "$J" | grep -o '"last_run_ms": [0-9]*' | grep -o '[0-9]*$')
NEXT=$(echo "$J" | grep -o '"next_run_ms": [0-9]*' | grep -o '[0-9]*$')
NOW=$(( $(date +%s) * 1000 ))
if [ -n "$LAST" ] && [ -n "$NEXT" ] && [ "$NEXT" -gt "$LAST" ] && [ $((NEXT - NOW)) -le 3601000 ]; then
    ok "alias 'hourly' is due within the hour"
else
    bad "hourly next run: last=$LAST next=$NEXT"
fi

# --- 9. streaming blob put: 120 MiB random file, hash must match sha256sum
BIG=$T/big.bin
dd if=/dev/urandom of="$BIG" bs=1M count=120 2>/dev/null
WANT=$(sha256sum "$BIG" | cut -d' ' -f1)
OUT=$($BIN blob put "$DB" --file "$BIG" 2>&1); check "blob put 120MiB" 0 $?
GOT=$(printf '%s\n' "$OUT" | cut -d' ' -f1)
SIZE=$(printf '%s\n' "$OUT" | cut -d' ' -f2)
[ "$GOT" = "$WANT" ] && ok "streaming hash == sha256sum" || bad "hash mismatch: $GOT vs $WANT"
[ "$SIZE" = "125829120" ] && ok "byte count exact" || bad "size $SIZE"
OUT=$($BIN blob get "$DB" "$WANT" 2>&1); check "blob get path" 0 $?
P=$(printf '%s\n' "$OUT" | head -1)
cmp -s "$P" "$BIG" && ok "blob content identical" || bad "blob content differs"
# dedup: put again, disk usage must not double
BLOBS="$DB/live/blobs"; [ -d "$BLOBS" ] || BLOBS="$DB/blobs"
DU1=$(du -sk "$BLOBS" | cut -f1)
$BIN blob put "$DB" --file "$BIG" >/dev/null 2>&1
DU2=$(du -sk "$BLOBS" | cut -f1)
[ "$DU1" = "$DU2" ] && ok "dedup: no double storage" || bad "dedup failed ($DU1 -> $DU2 KiB)"
# leftover staging swept?
[ -z "$(ls -A "$BLOBS/.staging" 2>/dev/null)" ] && ok "staging empty after finish" || bad "staging has leftovers"
# blob delete (offline; owner stopped): existing blob, then absent + invalid hashes
OUT=$($BIN blob delete "$DB" "$WANT" 2>&1); check "blob delete" 0 $?
expect_contains "blob delete names hash" "$OUT" "deleted $WANT"
[ ! -e "$BLOBS/${WANT:0:2}/$WANT" ] && ok "blob file removed" || bad "blob file still present"
$BIN blob get "$DB" "$WANT" >/dev/null 2>&1; check "blob get after delete fails" 1 $?
$BIN blob delete "$DB" "$WANT" >/dev/null 2>&1; check "blob delete absent fails" 1 $?
$BIN blob delete "$DB" "NOTAHASH" >/dev/null 2>&1; check "blob delete invalid hash fails" 1 $?

# --- 9b. rebuild: port replaced from newest backup, journal tail preserved ---
RDB=$T/rdb
OUT=$($BIN init "$RDB" 2>&1); check "rebuild: init rdb" 0 $?
OUT=$($BIN blob put "$RDB" --file "$BIG" 2>&1); check "rebuild: pre-backup blob" 0 $?
OUT=$($BIN backup "$RDB" 2>&1); check "rebuild: backup" 0 $?
BK2=$(printf '%s\n' "$OUT" | grep -o "$T/rdb/recovery/[0-9]*-offline" | head -1)
[ -n "$BK2" ] && ok "rebuild: backup dest parsed" || bad "rebuild: no backup dest"
printf 'rebuild-tail' > "$T/small.bin"
OUT=$($BIN blob put "$RDB" --file "$T/small.bin" 2>&1); check "rebuild: post-backup blob" 0 $?
H2=$(printf '%s\n' "$OUT" | cut -d' ' -f1)
dd if=/dev/urandom of="$RDB/live/app.db" bs=4096 count=8 conv=notrunc 2>/dev/null
$BIN verify "$RDB" >/dev/null 2>&1; check "rebuild: corrupted port detected" 1 $?
OUT=$($BIN rebuild "$RDB" 2>&1); check "rebuild replaces port from newest backup" 0 $?
expect_contains "rebuild reports applied_lsn" "$OUT" '"applied_lsn"'
expect_contains "rebuild verify ok" "$OUT" '"ok":true'
[ -n "$(ls -A "$RDB/live/quarantine" 2>/dev/null)" ] && ok "damaged port quarantined" || bad "quarantine empty"
OUT=$($BIN blob get "$RDB" "$H2" 2>&1); check "rebuild: post-backup blob survives" 0 $?
$BIN verify "$RDB" >/dev/null 2>&1; check "rebuild: verify clean after" 0 $?
# a damaged newer backup is skipped for the newest one that verifies
$BIN backup "$RDB" >/dev/null 2>&1; check "rebuild: third backup" 0 $?
BK3=$(find "$RDB/recovery" -maxdepth 1 -name '[0-9]*-offline' | sort | tail -1)
printf 'X' | dd of="$BK3/app.db" bs=1 seek=100 conv=notrunc 2>/dev/null
$BIN verify "$BK3" >/dev/null 2>&1; check "rebuild: damaged newest backup detected" 1 $?
dd if=/dev/urandom of="$RDB/live/app.db" bs=4096 count=8 conv=notrunc 2>/dev/null
OUT=$($BIN rebuild "$RDB" 2>&1); check "rebuild skips a damaged newest backup" 0 $?
expect_contains "rebuild says what it skipped" "$OUT" "skipped 1 newer backup(s)"
expect_contains "rebuild used the older backup" "$OUT" "$BK2"
$BIN rebuild "$RDB" --backup "$BK3" >/dev/null 2>&1; check "rebuild: damaged --backup refused" 1 $?
$BIN rebuild "$RDB" --backup "$T/nope" >/dev/null 2>&1; check "rebuild: bad --backup fails" 1 $?
mkdir -p "$T/nobk" && $BIN rebuild "$T/nobk" >/dev/null 2>&1; check "rebuild: no backups fails" 1 $?

# --- 9c. repair: a poison entry is named, and only an explicit skip passes it ---
# A fresh dir given another database's journal (the port has no watermark
# and none of the tables) makes every journaled row op a poison entry.
PDB=$T/pdb
SRC=$S/fault_after_persist_fsync_true
OUT=$($BIN init "$PDB" 2>&1); check "repair: init pdb" 0 $?
rm -rf "$PDB/live/fjall" && cp -a "$SRC/fjall" "$PDB/live/fjall"
NWAL=$($BIN dump wal "$PDB" --limit 50 --json 2>/dev/null | grep -c '"lsn"')
[ "$NWAL" -ge 1 ] && [ "$NWAL" -le 20 ] && ok "journal transplanted ($NWAL entries)" || bad "unexpected journal size: $NWAL"
PROBE=$($BIN blob get "$PDB" 0000000000000000000000000000000000000000000000000000000000000000 2>&1)
expect_contains "default recovery halts on the poison entry" "$PROBE" "engine open failed: corrupt: lsn "
expect_contains "the halt names the failure" "$PROBE" ": replay failed"
expect_contains "the halt names the way out" "$PROBE" "mdrv-db repair --skip-lsn"
$BIN repair "$PDB" >/dev/null 2>&1; check "repair without --skip-lsn is a usage error" 2 $?
OUT=$($BIN repair "$PDB" --skip-lsn 999999 2>&1); check "repair still halts on an unlisted entry" 1 $?
expect_contains "unlisted entry still named" "$OUT" "mdrv-db repair --skip-lsn"
SKIPPED=""
for _ in $(seq 1 50); do
  PROBE=$($BIN blob get "$PDB" 0000000000000000000000000000000000000000000000000000000000000000 2>&1)
  printf '%s' "$PROBE" | grep -q ": replay failed" || break
  K=$(printf '%s' "$PROBE" | grep -oE 'lsn [0-9]+: replay failed' | head -1 | grep -oE '[0-9]+')
  [ -n "$K" ] || { bad "could not read the poison LSN from: $PROBE"; break; }
  OUT=$($BIN repair "$PDB" --skip-lsn "$K" 2>&1); check "repair --skip-lsn $K" 0 $? || break
  expect_contains "lsn $K reported as marked Aborted" "$OUT" "lsn $K marked Aborted"
  if printf '%s\n' "$OUT" | grep -A3 '"skipped_by_operator"' | grep -qE "^ +$K\$"; then ok "lsn $K in the recovery report"; else bad "lsn $K missing from the recovery report"; fi
  SKIPPED="$SKIPPED $K"
done
[ -n "$SKIPPED" ] && ok "poison entries skipped one by one:$SKIPPED" || bad "no poison entry was skipped"
expect_contains "engine opens again" "$PROBE" "no blob "
# shellcheck disable=SC2086  # the keys are one word each
set -- $SKIPPED
FIRST=$1
OUT=$($BIN dump marks "$PDB" --status aborted --limit 500 2>&1); check "dump marks --status aborted" 0 $?
for K in $SKIPPED; do
  if printf '%s\n' "$OUT" | grep -qE "^$K +aborted"; then ok "mark of lsn $K is aborted"; else bad "mark of lsn $K is not aborted"; fi
done
OUT=$($BIN repair "$PDB" --skip-lsn "$FIRST" 2>&1); check "repair again: already Aborted is fine" 0 $?
if printf '%s' "$OUT" | grep -q "marked Aborted"; then bad "second repair claims to skip again"; else ok "second repair skips nothing"; fi
OUT=$($BIN repair "$PDB" --skip-lsn 999999 2>&1); check "repair: unknown LSN refused" 1 $?
expect_contains "unknown LSN explained" "$OUT" "not skipped"
OUT=$($BIN repair "$T/nope" --skip-lsn 1 2>&1); check "repair: missing dir fails" 1 $?

echo
# --- carapace install (user spec dir; system-wide is ignored by carapace-bin) ---
export XDG_CONFIG_HOME="$T/xdgconf"
if OUT=$($BIN completion install 2>&1) && [ -s "$T/xdgconf/carapace/specs/mdrv-db.yaml" ]; then
  ok "completion install writes user spec"
else
  bad "completion install writes user spec ($OUT)"
fi
unset XDG_CONFIG_HOME

echo "cli-test: $PASS passed, $FAIL failed"
[ $FAIL -eq 0 ]
