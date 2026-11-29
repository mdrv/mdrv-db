#!/usr/bin/env nu
# mdrv-db fleet console on the Nushell TUI: the whole fleet as one table.
#
#   just nu-tui                 # offline: the fleet config at its default path
#   MDRV_DB_CONFIG=fleet.toml just nu-tui
#   nu nu/console.nu --server 127.0.0.1:8300    # the fleet a running daemon serves
#   nu nu/console.nu --inspect ~/.local/share/mdrv-db/app   # one stopped database
#   nu nu/console.nu | get selected?.slug   # the picked slug, empty after q
#
# Keys: arrows/hjkl move · b backup now · / filter · r refresh ·
#       Enter return the selected slug · q quit.
# Inspector: 1-3 or [ ] pages · Tab to the filter box of the page shown
#       (Esc clears, Esc again or Tab leaves it) · Enter pick a row · q quit.
# Once the TUI closed the script is `{action, page, selected}` on Enter and
# nothing on `q`.
#
# Requires Nushell 0.117 or newer (the `tui` command family); offline also
# an `mdrv-db` 0.6.5 or newer on PATH, server mode instead `curl` and
# `MDRV_DB_ADMIN_TOKEN`.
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
#
# `--inspect <dir>` is the third mode, for one database whose owner is
# stopped: three pages, read-only. Report is the engine's own log
# (`dump report`, in the machine's zone), its newest rows up to a cap the
# tab title names, Backups one row per finished backup (the manifests
# under recovery/), Summary what `info` prints and what `dump report`
# had to say about rows it could not decode. Each page has its own
# filter box. Nothing there writes: no backup, verify or repair, because
# a console is where wrong keys are easy.

# The row both data layers produce. `detail`, `last_backup`, `cron` and
# `lsn` ride along in every row so the preview pane needs no second call,
# and the table shows only four columns. `next_run_ms` is null without a
# schedule (or once one has run out: the 0.6.5 semantics); the epoch
# values are milliseconds, which `into datetime` reads as nanoseconds,
# and the result is rendered in the machine's zone, the way
# `mdrv-db daemon status` prints it.
def row-of [e] {
    {
        next: (if $e.next_run_ms == null {
            "-"
        } else {
            $e.next_run_ms * 1_000_000 | into datetime | date to-timezone local | format date '%m-%d %H:%M'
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

# The offline data layer: every [db.*] entry of the fleet config. A
# missing binary or config must fail with the CLI's own words, and a
# config without [db.*] entries must say so, not die in a parse error.
export def rows [] {
    let out = (^mdrv-db daemon status --json | complete)
    if $out.exit_code != 0 {
        let why = ($out.stderr | str trim)
        error make { msg: (if ($why | is-empty) { 'mdrv-db daemon status failed' } else { $why }) }
    }
    let slugs = (json-list $out.stdout 'the fleet config has no [db.*] entries: nothing to show')
    $slugs | each {|r| row-of $r } | sorted
}

# `--server <url>` in any spelling: add the scheme, drop a trailing
# slash (a `//login` path falls through to the web console's HTML).
def base-url [u] {
    let base = (if ($u | str starts-with 'http') { $u } else { 'http://' + $u })
    $base | str trim --right --char '/'
}

# nu's `from json` hands text that does not look like JSON back as a
# string, and raises on text that does; either way the answer is wrong,
# and both must end in one clear error.
def json-record [body, why] {
    let parsed = (try { $body | from json } catch {
        error make { msg: $why }
    })
    if ($parsed | describe | str starts-with 'record') { $parsed } else {
        error make { msg: $why }
    }
}

def json-list [body, why] {
    let parsed = (try { $body | from json } catch {
        error make { msg: $why }
    })
    let d = ($parsed | describe)
    if (($d | str starts-with 'list') or ($d | str starts-with 'table')) {
        $parsed
    } else {
        error make { msg: $why }
    }
}

# Log in to a daemon and keep the session in a cookie jar. The token is
# piped (never an argv element), the body is not suppressed with -f so a
# refused token reaches the check below, and the jar is a temp file: it
# goes on every way out of here that leaves no session behind (a failed
# call, an answer that is not JSON, a refused token), and the caller
# removes it when it is done with the session.
export def login [url] {
    let url = (base-url $url)
    let tok = ($env.MDRV_DB_ADMIN_TOKEN? | default "")
    if ($tok | is-empty) {
        error make { msg: "set MDRV_DB_ADMIN_TOKEN to log in to the server" }
    }
    let jar = (mktemp)
    let resp = (try {
        let body = (({token: $tok} | to json) | curl -sS -c $jar -H 'content-type: application/json' -d @- ($url + '/login'))
        json-record $body $"($url) refused the admin token"
    } catch {|err|
        rm -f $jar
        error make { msg: $err.msg }
    })
    if ($resp.ok? != true) {
        rm -f $jar
        error make { msg: $"($url) refused the admin token" }
    }
    $jar
}

# Close the session and the jar. Best effort on both: after Ctrl-C, a
# headless run or any other raise, the session id must not outlive the
# console (it would stay valid for days).
def end-session [url, jar] {
    try { curl -fs -b $jar -X POST ($url + '/logout') | ignore }
    rm -f $jar
}

# The server data layer: the same rows, from a running daemon. Errors are
# silent on stderr (it would draw over the screen) but still raise, which
# the status bar renders.
export def rows-server [url, jar] {
    let url = (base-url $url)
    let body = (curl -fs -b $jar ($url + '/api/status'))
    let data = (json-record $body 'the daemon did not answer with fleet data: session expired, or the server is down')
    ($data.slugs? | default []) | each {|e| row-of $e } | sorted
}

# Back up the highlighted slug once, then hand the fresh fleet back so the
# table redraws. Hook output is silenced (printing would draw over the
# screen) while a failing call still raises, and the hook contract renders
# the error on the status bar while the console stays open.
export def backup-now [state] {
    let slug = ($state.selected?.slug? | default '')
    if ($slug | is-empty) {
        error make { msg: 'nothing selected' }
    }
    ^mdrv-db daemon run $slug --once | ignore
    rows
}

export def backup-now-server [state, url, jar] {
    let slug = ($state.selected?.slug? | default '')
    if ($slug | is-empty) {
        error make { msg: 'nothing selected' }
    }
    if ($slug =~ '[/?#]') {
        error make { msg: $"slug '($slug)' is not a plain name" }
    }
    let url = (base-url $url)
    curl -fs -b $jar -X POST ($url + '/api/slugs/' + $slug + '/backup') | ignore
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

# The offline tree, driven headless with `tui debug`.
export def build [] {
    tree {|| rows } {|state| backup-now $state } 'b backup · / filter · r refresh · Enter pick · q quit'
}

# The server tree: the same layout, the daemon's data, the URL on show.
export def build-server [url, jar] {
    let line = $"($url) · b backup · / filter · r refresh · Enter pick · q quit"
    tree {|| rows-server $url $jar } {|state| backup-now-server $state $url $jar } $line
}

# ---- Inspector: one stopped database, read-only -------------------------

# `dump report` hands out its oldest rows first and, unless told otherwise,
# only a hundred of them, while the log keeps about 64 MB of the newest
# entries. The inspector reads the other end: this many of the newest rows,
# and the tab title says when there are more.
const report_cap = 5000

def human [b] {
    if $b >= 1073741824 {
        (($b / 1073741824.0) | math round --precision 1 | into string) + ' GiB'
    } else if $b >= 1048576 {
        (($b / 1048576.0) | math round --precision 1 | into string) + ' MiB'
    } else {
        (($b / 1024.0) | math round --precision 1 | into string) + ' KiB'
    }
}

# `dump report --json` numbers the levels the way the engine stores them.
def level-name [n] {
    match $n { 0 => 'debug', 1 => 'info', 2 => 'warn', 3 => 'error', _ => '?' }
}

# One row's `data` for the preview: indented when it is a JSON container,
# as it came otherwise. Decided by the text's shape, because `from json`
# hands non-JSON text back as a string instead of failing. Done for the
# highlighted row only, so a long log stays cheap.
def pretty [detail] {
    let t = ($detail | str trim)
    if not ($t starts-with '{' or $t starts-with '[') {
        return $detail
    }
    try { $t | from json | to json --indent 2 } catch { $detail }
}

# The engine's own report log of one database, newest first. The JSON form
# carries the time as epoch milliseconds, so nothing here leans on the text
# layout. `data` stays the JSON text it came as. `dump report` exits 2 when
# it could not decode every row and says why on stderr: that comes back as
# `notes`, for the Summary page.
export def report-rows [dir, limit] {
    let out = (^mdrv-db dump report --json --reverse --limit $limit $dir | complete)
    if $out.exit_code not-in [0 2] {
        let why = ($out.stderr | str trim)
        error make { msg: (if ($why | is-empty) { $"mdrv-db dump report failed for ($dir)" } else { $why }) }
    }
    let rows = ($out.stdout | lines | each {|l|
        let r = ($l | from json)
        {
            time: ($r.ts_ms * 1_000_000 | into datetime | date to-timezone local | format date '%m-%d %H:%M:%S'),
            level: (level-name $r.level),
            event: $r.event,
            detail: $r.data,
        }
    })
    { rows: $rows, notes: ($out.stderr | lines) }
}

# What `info` counted in the report keyspace, or nothing. The figure is an
# estimate, hence the `≈` the CLI prints in front of it.
def report-total [summary] {
    let hit = ($summary | parse -r '^\s*report\s+entries≈(?<n>\d+)')
    if ($hit | is-empty) { null } else { $hit.0.n | into int }
}

# One row per finished backup, newest first: the directories under
# recovery/ that have a manifest, read by nu itself. The listing is `ls`
# on the literal path, for two reasons: the hidden `.<name>.partial`
# directory a crashed backup leaves behind does have a manifest (it is
# written before the publish rename) and `ls` leaves dot entries out,
# where a glob lists them; and a `[`, `*` or `?` in a directory name
# would be pattern syntax to a glob. Sorting is by the manifest's
# `created_at` number; the shown `MM-DD HH:MM` would sort wrong across
# New Year. A manifest nu cannot read still gets a row, marked.
export def backup-rows [dir] {
    let root = ($dir | path join 'recovery')
    let dirs = (if ($root | path exists) { ls $root | where type == dir | get name } else { [] })
    $dirs
    | where {|bdir| ($bdir | path join 'manifest.json') | path exists }
    | each {|bdir|
        let name = ($bdir | path basename)
        try {
            let m = (open ($bdir | path join 'manifest.json'))
            {
                created: ($m.created_at * 1_000_000 | into datetime | date to-timezone local | format date '%m-%d %H:%M'),
                name: $name,
                lsn: ($m.applied_lsn | default '-'),
                files: ($m.files | length),
                bytes: (human ($m.files | get bytes | math sum)),
                dir: $bdir,
                engine: ($m.engine_version | default '-'),
                order: $m.created_at,
            }
        } catch {
            { created: '?', name: $name, lsn: '-', files: '-', bytes: '-', dir: $bdir, engine: 'manifest unreadable', order: 0 }
        }
    }
    | sort-by --reverse order
    | reject order
}

export def info-lines [dir] {
    let out = (^mdrv-db info $dir | complete)
    if $out.exit_code != 0 {
        let why = ($out.stderr | str trim)
        error make { msg: (if ($why | is-empty) { $"mdrv-db info failed for ($dir)" } else { $why }) }
    }
    $out.stdout | lines
}

# One filter box per table, inside its page: a search wrapping the tabs
# would filter every page at once, and a word typed on Report blanks
# Backups, whose rows do not contain it. The boxes carry no `--bind`: with
# two boxes bound to the same key the first one wins on every page, and
# the focus lands in a box on a hidden page. Tab reaches the box of the
# page shown; Esc clears the query, Esc again leaves the box, Tab leaves
# it with the filter kept.
def inspect-tree [dir, summary] {
    let rep = (report-rows $dir $report_cap)
    let shown = ($rep.rows | length)
    let total = (report-total $summary)
    let title = (if $shown < $report_cap {
        'Report'
    } else if ($total | describe) == 'nothing' {
        $"Report, newest ($shown)"
    } else {
        $"Report, newest ($shown) of ≈($total)"
    })
    let notes = (if ($rep.notes | is-empty) { [] } else { ['' 'dump report said:'] ++ $rep.notes })
    tui tab $title [
        ($rep.rows | tui table --id report --columns [time level event] | tui search --placeholder 'filter')
        (tui preview --title 'detail' {|row| $"($row.time)  ($row.level)  ($row.event)\n\n(pretty $row.detail)" })
    ]
    | tui tab 'Backups' [
        (backup-rows $dir | tui table --id backups --columns [created name lsn files bytes] | tui search --placeholder 'filter')
        (tui preview --title 'backup' {|row| $"dir: ($row.dir)\nengine: ($row.engine)\nfiles: ($row.files), ($row.bytes)" })
    ]
    | tui tab 'Summary' [
        (($summary ++ $notes) | tui log --title 'mdrv-db info')
    ]
    | tui bind / {|state| error make { msg: 'Tab to the filter box' } }
    | tui label --titlebar $"mdrv-db ($dir | path basename)"
    | tui label --status '1-3 or [ ] tabs · Tab filter · Enter pick · q quit'
}

# The inspector tree, without `tui run`, for `tui debug`. `mdrv-db info`
# runs first: a directory that is not a database stops here, with the
# CLI's own words, instead of opening three empty pages.
export def build-inspect [dir] {
    if not ($dir | path exists) {
        error make { msg: $"no directory ($dir)" }
    }
    let summary = (info-lines $dir)
    inspect-tree $dir $summary
}

# What leaves the script once the TUI closed: on Enter `{action, page,
# selected}` with the picked row under `selected`, on `q` a null (a bare
# `if` would end the pipeline empty, and `get` after it fails), so a run
# on a terminal ends quietly and `| get selected?.slug` is empty when
# nothing was picked.
def picked [result] {
    if $result.action == 'submit' { $result | select action page selected } else { null }
}

def main [--server: string = "", --inspect: string = ""] {
    if (not ($inspect | is-empty)) and (not ($server | is-empty)) {
        error make { msg: 'pass --server or --inspect, not both' }
    }
    let result = (if not ($inspect | is-empty) {
        build-inspect $inspect | tui run
    } else if ($server | is-empty) {
        build | tui run --refresh 5sec {|state| rows }
    } else {
        let base = (if ($server | str starts-with 'http') { $server } else { 'http://' + $server })
        let url = ($base | str trim --right --char '/')
        let jar = (login $url)
        let run = (try {
            build-server $url $jar | tui run --refresh 5sec {|state| rows-server $url $jar }
        } catch {|err|
            end-session $url $jar
            error make { msg: $err.msg }
        })
        end-session $url $jar
        $run
    })
    picked $result
}
