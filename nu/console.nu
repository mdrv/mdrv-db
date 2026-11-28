#!/usr/bin/env nu
# mdrv-db fleet console on the Nushell TUI: the whole fleet as one table.
#
#   just nu-tui                 # the fleet config at its default path
#   MDRV_DB_CONFIG=fleet.toml just nu-tui
#   nu nu/console.nu | get selected?.slug   # take the picked slug instead
#
# Keys: arrows/hjkl move · b backup now · / filter · r refresh ·
#       Enter return the selected slug · q quit.
#
# Requires Nushell 0.117 or newer (the `tui` command family) and an
# `mdrv-db` 0.6.5 or newer on PATH. Everything runs offline against the
# fleet config (`$MDRV_DB_CONFIG` or the default path): the data layer is
# `mdrv-db daemon status --json`, the only action is
# `mdrv-db daemon run <slug> --once`. The web console on `daemon run`
# covers the live REST/SSE side in a browser; the surgery verbs (verify,
# repair, restore) are deliberately absent here: they refuse a running
# owner, and a console is where wrong keys are easy.

# The whole fleet as one table: jobs with a next run first, then the rest.
# `detail`, `last_backup`, `cron` and `lsn` ride along in every row so the
# preview pane needs no second call, and the table shows only four columns.
# `next_run_ms` is null without a schedule (or once one has run out: the
# 0.6.5 semantics), and the epoch values are milliseconds, which `into
# datetime` reads as nanoseconds.
export def rows [] {
    (^mdrv-db daemon status --json | from json)
    | each {|r|
        {
            next: (if $r.next_run_ms == null {
                "-"
            } else {
                $r.next_run_ms * 1_000_000 | into datetime | format date '%m-%d %H:%M'
            }),
            slug: $r.slug,
            result: $r.last_result,
            backups: $r.backups,
            next_ms: $r.next_run_ms,
            cron: $r.cron,
            detail: $r.detail,
            last_backup: $r.last_backup,
            lsn: $r.applied_lsn,
            dir: $r.data_dir,
        }
    }
    | sort-by {|r| if $r.next_ms == null { 1 } else { 0 }}
}

# Back up the highlighted slug once, then hand the fresh fleet back so the
# table redraws. Hook output is silenced (printing would draw over the
# screen) while a failing CLI still raises, and the hook contract renders
# the error on the status bar while the console stays open.
export def backup-now [state] {
    ^mdrv-db daemon run $state.selected.slug --once | ignore
    rows
}

# The widget tree, without `tui run`, so `tui debug` can drive it headless.
export def build [] {
    rows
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
    | tui bind b {|state| backup-now $state }
    | tui bind r {|state| rows }
    | tui bind ctrl+r {|state| rows }
    | tui label --status "b backup now  / filter  r refresh  Enter pick slug  q quit"
}

def main [] {
    build | tui run --refresh 5sec {|state| rows }
}
