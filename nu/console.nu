#!/usr/bin/env nu
# mdrv-db fleet console on the Nushell TUI: the whole fleet as one table.
#
#   just nu-tui                 # offline: the fleet config at its default path
#   MDRV_DB_CONFIG=fleet.toml just nu-tui
#   nu nu/console.nu --server 127.0.0.1:8300    # the fleet a running daemon serves
#   nu nu/console.nu | get selected?.slug   # take the picked slug's id instead
#
# Keys: arrows/hjkl move · b backup now · / filter · r refresh ·
#       Enter return the selected slug · q quit.
#
# Requires Nushell 0.117 or newer (the `tui` command family) and an
# `mdrv-db` 0.6.5 or newer on PATH.
#
# Offline (the default), everything runs against the fleet config
# (`$MDRV_DB_CONFIG` or the default path): the data layer is
# `mdrv-db daemon status --json`, the only action is
# `mdrv-db daemon run <slug> --once`.
#
# `--server <url>` reads the same table from a running daemon over the
# admin REST instead: it logs in with `$env.MDRV_DB_ADMIN_TOKEN`, reads
# `/api/status` and backs up through `POST /api/slugs/<slug>/backup`, so
# the fleet can be somewhere else. There is no live events pane on
# purpose: a hook that returns data replaces the table, and per the tui
# contract it also stops every stream piped into a widget, so a log fed
# by `/api/events` would freeze at the first refresh. The web console on
# `daemon run` is the live side. The offline surgery verbs (verify,
# repair, restore) are absent from both modes: they refuse a running
# owner, and a console is where wrong keys are easy.

# The row both data layers produce. `detail`, `last_backup`, `cron` and
# `lsn` ride along in every row so the preview pane needs no second call,
# and the table shows only four columns. `next_run_ms` is null without a
# schedule (or once one has run out: the 0.6.5 semantics), and the epoch
# values are milliseconds, which `into datetime` reads as nanoseconds.
def row-of [e] {
    {
        next: (if $e.next_run_ms == null {
            "-"
        } else {
            $e.next_run_ms * 1_000_000 | into datetime | format date '%m-%d %H:%M'
        }),
        slug: $e.slug,
        result: $e.last_result,
        backups: $e.backups,
        next_ms: $e.next_run_ms,
        cron: $e.cron,
        detail: $e.detail,
        last_backup: $e.last_backup,
        lsn: $e.applied_lsn,
        dir: $e.data_dir,
    }
}

def sorted [] {
    sort-by {|r| if $r.next_ms == null { 1 } else { 0 }}
}

# The offline data layer: every [db.*] entry of the fleet config.
export def rows [] {
    ^mdrv-db daemon status --json
    | from json
    | each {|r| row-of $r }
    | sorted
}

# Log in to a daemon and keep the session in a cookie jar. The jar is a
# temp file the caller removes when it is done with the session.
export def login [url] {
    let tok = ($env.MDRV_DB_ADMIN_TOKEN? | default "")
    if ($tok | is-empty) {
        error make { msg: "set MDRV_DB_ADMIN_TOKEN to log in to the server" }
    }
    let jar = (mktemp)
    let resp = (curl -fsS -c $jar -H 'content-type: application/json'
        -d ({token: $tok} | to json) ($url + '/login') | from json)
    if ($resp.ok? != true) {
        rm -f $jar
        error make { msg: $"($url) refused the admin token" }
    }
    $jar
}

# The server data layer: the same rows, from a running daemon.
export def rows-server [url, jar] {
    curl -fsS -b $jar ($url + '/api/status')
    | from json
    | get slugs
    | each {|e| row-of $e }
    | sorted
}

# Back up the highlighted slug once, then hand the fresh fleet back so the
# table redraws. Hook output is silenced (printing would draw over the
# screen) while a failing call still raises, and the hook contract renders
# the error on the status bar while the console stays open.
export def backup-now [state] {
    ^mdrv-db daemon run $state.selected.slug --once | ignore
    rows
}

export def backup-now-server [state, url, jar] {
    curl -fsS -b $jar -X POST ($url + '/api/slugs/' + $state.selected.slug + '/backup')
        | ignore
    rows-server $url $jar
}

# The widget tree, without `tui run`, so `tui debug` can drive it headless.
# `fetch` and `act` are the mode's data layer and backup hook.
def tree [fetch, act, statusline] {
    do $fetch
    | tui split --sizes [62 1fr] [
        (tui table --id fleet --columns [next slug result backups])
        (tui preview {|row|
            $"cron: ($row.cron | default 'none')
lsn: ($row.lsn | default '-')
last backup: ($row.last_backup | default '-')
dir: ($row.dir)

($row.detail | default '')"
        })
      ]
    | tui search --bind /
    | tui bind b {|state| do $act $state }
    | tui bind r {|state| do $fetch }
    | tui bind ctrl+r {|state| do $fetch }
    | tui label --status $statusline
}

# The offline tree, driven headless by the tests.
export def build [] {
    tree {|| rows } {|state| backup-now $state } "b backup now  / filter  r refresh  Enter pick slug  q quit"
}

# The server tree: the same layout, the daemon's data, the URL on show.
export def build-server [url, jar] {
    let line = $"($url)  b backup now  / filter  r refresh  Enter pick slug  q quit"
    tree {|| rows-server $url $jar } {|state| backup-now-server $state $url $jar } $line
}

def main [--server: string = ""] {
    if ($server | is-empty) {
        build | tui run --refresh 5sec {|state| rows }
    } else {
        let url = (if ($server | str starts-with 'http') { $server } else { 'http://' + $server })
        let jar = (login $url)
        build-server $url $jar
        | tui run --refresh 5sec {|state| rows-server $url $jar }
        rm -f $jar
    }
}
