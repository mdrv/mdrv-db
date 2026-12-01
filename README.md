# mdrv-db

[![ci](https://github.com/mdrv/mdrv-db/actions/workflows/ci.yml/badge.svg)](https://github.com/mdrv/mdrv-db/actions/workflows/ci.yml)

> [!CAUTION]
> **Personal software, maintained for the author only.** The repo is public so
> the CI and install pipeline have a home, not because it is a supported
> product. Development is heavily LLM-assisted: most commits are written with
> AI agents and verified only against the author's own apps. Expect breaking
> changes at any minor bump, no support, no stability guarantee, no release
> schedule. Read it as a reference for your own durable-engine design; if you
> want a supported embedded database, use SQLite or Turso directly.

A multi-layer durable database system: an embeddable Rust engine that wraps a SQL data port
(Turso/SQLite) and a content-addressed blob store inside a **Fjall durability envelope**.
Every mutation is journaled WAL-first with a monotonic LSN, applied in one port transaction,
and marked committed only after the port confirms. Recovery replays journal entries above the
data layer's watermark: committed ones, and ones a crash interrupted before their commit mark.
When an entry cannot be replayed, recovery stops and names it; skipping one is an explicit
operator decision (`mdrv-db repair --skip-lsn N`). Backups, integrity verification, and verbose
report logs are first-class, all inspectable offline.

## Status

Current release: **v0.6.5**. The data port is pinned to turso 0.8.4 (feature-gated).

| Piece | State |
| --- | --- |
| Engine crate `mdrv_db` (WAL/recovery/blobs/backup/verify/report/rebuild) | ✅ crash-matrix-proven (`mdrv-db selftest`, 8 fault-injected scenarios) |
| CLI `mdrv-db` (clap + carapace completion) | ✅ `init` `info` `dump` `config` `verify` `repair` `backup` `restore` `rebuild` `checkpoint` `prune` `blob` `daemon` `selftest` `completion` |
| Fleet config (`~/.config/mdrv-db/config.toml`) | ✅ read/check/set via CLI |
| `@mdrv/db` npm binding (napi; async open, streaming blobs, streaming BLAKE3) | ✅ published: linux x64/arm64 (gnu), darwin x64/arm64, win32-x64; musl ships as static CLI tarballs only |
| `@mdrv/db-config` + `@mdrv/db-events` (outbox + `/events` + consumer) | ✅ published |
| `daemon run` / `status` / `install` (scheduler: backup, retention) | ✅ shipped; stops on SIGINT or SIGTERM |
| Admin REST + SSE + embedded console (`packages/console`) | ✅ shipped (read-mostly + backup-now/prune; restore stays CLI) |
| Platforms | ✅ linux (battle-tested) · ✅ darwin + windows (verified 0.6.1) · 🧪 android aarch64 (compile-verified) |

## Layout (per-database)

```
~/.local/share/mdrv-db/<slug>/
├── live/                ← owned engine: live/fjall/ + live/app.db + live/blobs/   (rsync: IGNORE)
├── recovery/            ← backup output: <ts>-offline/{manifest.json, app.db, fjall/, blobs/}  (rsync: THIS)
└── daemon-state.json    ← daemon run log (last/next run, result, backup)
```

`live` is single-owner (fjall + turso file locks); `recovery` is safe to sync offsite.
On unix the data dir, every backup and the daemon state are owner-only (`0700` dirs, `0600`
state and manifest files). A backup holds exactly `manifest.json`, `app.db`, `fjall/` and
`blobs/`, and appears under its final name only once it is complete (it is built as
`.<name>.partial` beside it and renamed; a failed backup leaves nothing behind).
Dumps/inspection never touch `live` while an app owns it; work on `recovery` copies.

## Install (prebuilt)

macOS & Linux (x86_64/aarch64):

```sh
curl -fsSL https://github.com/mdrv/mdrv-db/releases/latest/download/install.sh | sh
```

Or with [cargo-binstall](https://github.com/cargo-bins/cargo-binstall), which fetches the same
archives for all seven release targets:

```sh
cargo binstall mdrv-db
```

Arch Linux (AUR): `mdrv-db`, built from the crates.io release with the pinned toolchain.

Windows (x64, PowerShell):

```powershell
irm https://github.com/mdrv/mdrv-db/releases/latest/download/install.ps1 | iex
```

macOS & Windows targets shipped in 0.6.1 (verified on real hardware); Linux
remains the longest-tested platform.

## Build

```bash
cargo build --release -p mdrv-db --features turso
#                ^ the CLI bin requires the `turso` feature; without it only
#                  the lib + napi cdylib are built
# add --offline if crate fetch times out (cache has everything)
```

Binary: `target/release/mdrv-db`.

`rust-toolchain.toml` pins the build to Rust 1.99.1 and rustup honours it on a
git checkout. `turso_core` 0.8.x does not compile on Rust 1.100 or newer (E0308
in `index_method/fts/directory.rs`), so a source build outside the repo needs
the pin passed by hand; the AUR package already does this:

```bash
cargo +1.99.1 install mdrv-db --locked --features turso
```

`Cargo.toml` pins `turso` to exactly `=0.8.4` for the same reason: a newer 0.8.x
could break the build on a different compiler, and cargo cannot express the
toolchain bound.

## Developing

`just` is the one door: `just` lists the recipes, and `prek.toml` only calls
them, so a commit, a push and CI run the same checks. The scripts need bash and
ShellCheck. The release scripts were run under bash 3.2.57 as well, the bash macOS
ships with, though on Linux: the BSD tools of a Mac were not exercised. The test
scripts ran on Linux with bash 5 only. The rest needs `cargo`, `bun` and the pinned
Rust toolchain.

```bash
just check   # fmt, shellcheck, versions in sync, binstall metadata: what a commit runs
just test    # console embed, clippy, unit tests, the CLI suite, the addon smokes
just gate    # check, then test: what a push runs and what a release must pass
just citest  # the release binary against a scratch fleet of databases
```

`prek install` in a clone makes the hooks: `just check` at every commit, and
at every push the release-tag check, `just gate` and a few file checks (a
private key, a large file, broken JSON, TOML or YAML). CI runs the same
scripts.

### Cutting a release

The version is written in seven places (the workspace manifest, `Cargo.lock`,
three npm manifests, the napi crate's path dependency and the line at the top
of this README), and the Rust pin in every workflow has to equal
`rust-toolchain.toml`. `scripts/version-check.sh` compares them all.

```bash
just publish-dry     # versions, binstall metadata, the crate as crates.io would package it
just bump 0.6.5      # moves the version, updates Cargo.lock, commits `chore: release v0.6.5`
just tag             # an annotated tag v0.6.5 on a clean tree, checked the way a push checks it
git push origin main --follow-tags   # starts the release workflow
just release-verify 0.6.5 --wait      # once the workflow is through: GitHub, crates.io, npm, AUR; npm lags minutes behind
```

A release tag is annotated, and its commit carries the tag's version
everywhere. The release workflow starts with that check, so a wrong tag fails
before anything is built or published. Before a push, the hook catches the
tags on the commits being pushed; a tag pushed on its own starts no local hook
(that is how prek works), which is why the workflow's first step is the gate
that counts. The AUR package version takes no hyphen, so a release is always
X.Y.Z.

## Shell completion (carapace)

```bash
mdrv-db completion install
```

## Nushell fleet console

`nu/console.nu` is the fleet in a terminal: one table of every `[db.*]`
entry with its next run, result and backup count, a preview pane, a filter,
and `b` to back the highlighted slug up now. Offline it needs
[Nushell](https://www.nushell.sh) 0.117 or newer (its `tui` commands), an
`mdrv-db` 0.6.5 or newer on PATH, and nothing else: the data layer is
`daemon status --json` and the only action is `daemon run <slug> --once`,
against the fleet config, while the web console on `daemon run` stays the
live side.

```bash
just nu-tui                                        # or: nu nu/console.nu
MDRV_DB_CONFIG=fleet.toml just nu-tui              # a specific fleet config
nu nu/console.nu --server 127.0.0.1:8300           # a fleet a running daemon serves
nu nu/console.nu --inspect ~/.local/share/mdrv-db/app.example.id   # one database, read-only
nu nu/console.nu | get selected?.slug              # the picked slug, empty after q
```

With `--server <url>` the same table comes from a running daemon over the
admin REST: the console logs in with `$env.MDRV_DB_ADMIN_TOKEN`, reads
`/api/status`, and backs up through `POST /api/slugs/<slug>/backup`, so the
fleet can be on another machine. This mode needs `curl` and the token, and
no fleet config or local data directories. There is no live events pane on
purpose: a hook that returns data replaces the table and also stops every
stream piped into a widget, so an `/api/events` log would freeze at the
first refresh.

With `--inspect <dir>` the same script looks at one database, read-only, on
three pages: Report, the engine's own log (`dump report`, newest first, at
most its 5000 newest rows, and the tab title says when there are more);
Backups, one row per finished backup under `recovery/`; and Summary, what
`info` prints plus whatever `dump report` reported about rows it could not
decode. `1` to `3` or `[` and `]` switch pages, Tab reaches the filter box
of the page shown, and Enter picks a row. Nothing in this mode writes: no
backup, verify or repair. `mdrv-db info` runs first, so a directory that is
not a database, or one a running backup holds, stops the console with the
CLI's own words before any page opens.

Once the TUI closed, the script is `{action, page, selected}` on Enter, with
the picked row under `selected`, and nothing on `q`.

## CLI

```bash
mdrv-db init ~/.local/share/mdrv-db/app.example.id            # create live/ + recovery/ (owner-only)
mdrv-db info ~/.local/share/mdrv-db/app.example.id                   # keyspace sizes, applied_lsn, blobs
mdrv-db dump wal ~/.local/share/mdrv-db/app.example.id \
    --since '2026-09-10 04:50' --filter 'register' --status committed --reverse
mdrv-db dump report ~/.local/share/mdrv-db/app.example.id --level 3 --limit 50
mdrv-db config --check                           # fleet sanity (missing live/fjall etc.)
mdrv-db config --set 'db.app.title=Main app database'   # typed: TOML values as typed, the rest verbatim
mdrv-db verify ~/.local/share/mdrv-db/app.example.id                 # WAL hashes, blob re-hash, PRAGMA integrity
mdrv-db backup ~/.local/share/mdrv-db/app.example.id                 # → recovery/<ts>-offline + manifest (blake3)
mdrv-db restore ~/.local/share/mdrv-db/app.example.id/recovery/<ts>-offline ~/.local/share/mdrv-db/app.example.id
mdrv-db rebuild ~/.local/share/mdrv-db/app.example.id                # swap a corrupt app.db for the newest backup, keep the journal
mdrv-db repair ~/.local/share/mdrv-db/app.example.id --skip-lsn 128  # never replay entry 128 again (its write is lost)
mdrv-db checkpoint ~/.local/share/mdrv-db/app.example.id --compact   # prune WAL ≤ applied_lsn (+ major compact)
mdrv-db blob put ~/.local/share/mdrv-db/app.example.id big.bin       # streaming CAS upload (dedup by sha256)
mdrv-db daemon run --once                            # run every scheduled job now, then exit
mdrv-db daemon run                                   # scheduler + admin REST + console on 127.0.0.1:8300
mdrv-db daemon run --port 8301 --console ./dist      # flags override config/defaults
mdrv-db daemon status                                # per-slug last/next run, result, backups (add --json for scripts)
mdrv-db daemon install                               # print the systemd --user steps for `daemon run`
mdrv-db selftest                                     # 8 fault-injected crash scenarios; PASS = durability holds
mdrv-db completion install                           # carapace spec for shell completions
mdrv-db serve                                        # stub (exits 1): the admin REST + console live in `daemon run`
```

`dump` runs fully offline (stopped owner or `recovery` copy); `verify|backup|restore|
rebuild|checkpoint|prune|repair` open the engine; run them while the owning app is stopped (the
file lock enforces this loudly, never silently). Exit code `2` from `dump` = decode warnings.

Recovery halts on the first journal entry it cannot replay and names it (exit 1). Fix the
cause if you can; `repair --skip-lsn N` is the way past an entry that is beyond saving: it
marks the entry Aborted, so it is never replayed and its write is lost by decision. Without
`--skip-lsn` the command refuses (exit 2). An LSN that is already applied or unknown is
reported as not skipped (exit 1); one an earlier repair skipped is left as it is (exit 0).

## Fleet config

`mdrv-db/config.toml` (override with `$MDRV_DB_CONFIG`): `~/.config/` on
Linux, `%APPDATA%\mdrv-db\config.toml` on Windows, `~/Library/Application
Support/mdrv-db/config.toml` on macOS.

```toml
[sched]
data_root = "~/.local/share/mdrv-db"

[daemon] # server-mode defaults; --bind/--port flags win
host = "127.0.0.1"
port = 8300

[db.app]
owner = "alice" # engine name is NOT set here: it lives in live/ meta (stamped
# by `init`), and a mismatched `name =` field makes the daemon
# skip the slug (name-guard refuses the open)
data_dir = "~/.local/share/mdrv-db/app.example.id"
title = "Main app database" # human label shown in the console
description = "Primary store for the main app" # free-form, optional
labels = ["prod", "core"] # console filter chips, optional
order = 1 # console display rank (PATCH /api/fleet/order rewrites ranks densely)

[db.app.rpc] # admin RPC when the owner app is up (display-only in `config` output today)
url = "http://127.0.0.1:8100/mdrv/rpc"
token_env = "MAIN_ADMIN_TOKEN"

[db.app.backup]
cron = "daily"
retention_days = 30 # or keep = 5 for count-based; min_free = "10G" guards backup disk (1G default floor, 0 = off)

[db.app.myapp] # app-domain settings: ignored by the CLI + daemon, free for the owning app
admins = ["alice"]
```

Envelope knobs are generic fleet-wide; `[db.<slug>.<app>]` subtables belong to
the owning app and are ignored by the CLI and daemon.

Older files may carry a `[defaults]` section (`durability`, `verify`), and a per-slug
`durability` or `verify`. Nothing routes those into an engine: the fsync setting is the owning
app's call (`fsyncEachWrite` on the `MdrvDb` constructor, on by default), and every backup job
verifies its own backup. `durability` is a label for `mdrv-db config` output, nothing more.

`title`, `description`, and `labels` are editable from the console (PATCH
`/api/slugs/{slug}/meta`) or `mdrv-db config --set 'db.app.title=...'`;
edits go through `toml_edit` so comments and formatting in the file survive.
A `--set` value is typed when it parses as TOML (`14`, `1.5`, `true`, `"30 3 * * *"`,
`["a", "b"]`), a bracketed list of bare words (`[school, generation 2026]`) is an array of
strings, anything else is stored verbatim as a string.

Fleet display order: the console lists slugs by `order = N` (ascending),
then the rest alphabetically. The console's move buttons (or PATCH
`/api/fleet/order` with `{slug, direction}`) rewrite ranks densely via
`toml_edit`; slugs without an `order` key stay unranked at the bottom.

A `cron` value is the daemon's local time: five fields (minute, hour, day of month,
month, weekday), six with seconds first, or seven with a year last; or one of the
aliases `hourly`, `daily` (03:00), `weekly` (Sunday 03:00) and `monthly` (1st, 03:00).
Weekdays count `0` = Sunday to `6` = Saturday. When both the day of month and the
weekday are restricted, a day matching either fires (`+mon` asks for both on one day).
Across a daylight-saving change a job with one time of day runs at the first valid
second after a spring-forward gap, and once when its time occurs twice in a fall-back
hour. An expression the daemon cannot parse, or that has no occurrence left
(`0 0 31 2 *`), is a config error: the daemon names the slug and exits instead of
starting.

## Guarantees (as shipped)

| Area | Guaranteed | Not guaranteed |
| --- | --- | --- |
| Write | One `execute` = one journal batch, one port transaction, then the commit mark. With fsync on (default) the journal and staged blobs are fsynced before the port transaction runs. | With fsync off a write is crash-safe (process kill) but not power-loss safe. The port's own WAL settings are the engine's defaults. |
| Recovery | Entries above the watermark are replayed: committed ones and ones interrupted before their commit mark. The first entry that cannot be replayed stops recovery and is named. | Recovery never skips on its own. `repair --skip-lsn N` loses that entry's write, by operator decision. |
| Blobs | Content-addressed (sha256). Staged first, promoted at commit; content missing at that moment is reported (`blob.promote.missing`), never ignored. `BlobDrop` deletes after the commit. | An orphan blob (no journal entry references it any more, e.g. after a checkpoint) is neither reported nor removed by `verify`. |
| Idempotency | A repeated `idem_key` within 24 h returns the first response and writes nothing. A failed attempt does not count: the key is executed again. | After 24 h the key executes again. |
| Reads | `query()` takes one `SELECT` or `VALUES` statement, bare or behind `WITH`. Anything else is a usage error. | The gate is lexical (comments and literals are parsed; nothing is executed). The port itself has no read-only mode on turso 0.8.x. |
| Backup | A consistent copy: port snapshot, journal copied key by key, every blob as an independent file, a manifest of blake3 digests. Published whole by a rename after the manifest is fsynced. | Not incremental: every blob is copied every time. To another filesystem the blob copy runs under the write lock (writes wait). Not encrypted; the manifest proves integrity, not authenticity. |
| Concurrency | One owner per data dir (file lock). In the npm addon reads do not queue behind a backup or a verify. | No multi-process or multi-writer access. |
| Disk full | A write the port cannot complete is refused with the I/O error and marked aborted; it never replays later. The connection an I/O error left unusable is dropped and the database is opened again for the next call, so reads and later writes need no restart. A commit that was durable before it failed is kept and reported (`port.commit.landed`); that call answers `Ok` with `rows_changed` 0, since the port did not count. | The engine does not wait for room: a refused write is the caller's to retry. `port.reopen` goes to the report at most once a minute; `status()` carries the live count (`port_reopens`) and the latest reason (`port_last_reopen`). |
| Report | Every open, backup, skip and loss leaves an entry (`mdrv-db dump report`). | The report keyspace is capped (64 MB, 30 days): old entries go. `reportExport` returns the oldest `limit` entries. |
| Schedule | Each job runs at its next occurrence in local time, never before it, once it has a recorded state. A job with one time of day runs once across a fall-back hour. | A job with no recorded state yet (just added, or its state file was removed) runs at the first poll. A run starts at the first poll after its time, not on the second. A job skipped because the owner app is running waits for its next occurrence; nothing retries it in between. |

## Known limitations

- `mdrv-db serve` is a stub; the admin REST API and console live in `daemon run`.
- `query()` is read-only by inspection of the statement text, not by the port.
- No encryption at rest, in backups, or in the report log.
- The npm addon has no musl build (the loader says so); nothing is built from source.
- Backups are full copies; a large blob store makes each one expensive.
- A skipped journal entry (`repair --skip-lsn`) is gone for good.
- `daemon install` prints the systemd steps instead of running them, and is Linux-only.

## Upgrading from 0.6.4

Data directories and backups need no migration: a backup made by 0.6.4 verifies and
restores as it is. What changes for an existing setup:

- **Cron.** Weekdays count `0` = Sunday to `6` = Saturday (0.6.4 counted `1` as Sunday),
  so read every schedule that names a weekday. A restricted day of month and a restricted
  weekday match either day (0.6.4 wanted both); `+mon` asks for both. The `hourly` alias
  runs every hour; it ran once a day at 00:00.
- **Schedules that cannot fire** (such as `0 0 31 2 *`) are a config error: the daemon
  names the slug and exits. 0.6.4 accepted them and ran the job daily. `next_run_ms` is
  `null` once a schedule has run out (`never` in `daemon status`).
- **`durability`** is a label with one value, `per-write` (`@mdrv/db-config` no longer
  offers `group-commit-10ms`). The fsync setting is the owning app's: `fsyncEachWrite`.
- **Recovery** names the entry it stops at. `mdrv-db repair --skip-lsn N` marks the listed
  entries as aborted, so the database opens again.
- **`query()`** takes a `WITH` query, a leading comment and a `;` inside a string literal,
  and refuses everything but one `SELECT` or `VALUES` statement.
- **Idempotency keys** are replayed only inside their 24 h window; an expired key runs
  again (reported as `idem.replay.expired`).
- **Event kit.** `wrap` and `v.int` throw a `RangeError` for an integer beyond 2^53-1,
  `NaN` or `Infinity`. Sessions end after seven days on the server as well as in the browser.
- **File modes.** Data directories, backups, the daemon state and config writes are
  owner-only (0700 / 0600) on unix.
- **Building from source** takes the pinned toolchain and the `turso` feature:
  `cargo +1.99.1 install mdrv-db --locked --features turso`.

## Security

See [SECURITY.md](SECURITY.md) for the support policy and how to report. In short: the
daemon binds `127.0.0.1` unless told otherwise, wants `MDRV_DB_ADMIN_TOKEN` (it prints an
ephemeral one when unset), sessions last seven days, and the workflows run with read-only
permissions except for the release job.

## Migrating a legacy (flat) layout

Old data dirs were flat (`fjall/`, `app.db`, `blobs/` side by side). The current layout nests them
under `live/`. Migration is the backup→restore drill; the engine still opens flat dirs read/write
(`live_dir()` falls back to the root when `live/` is absent):

```bash
mdrv-db backup /old/flat/dir --dest /tmp/mig           # flat layout works
mdrv-db restore /tmp/mig ~/.local/share/mdrv-db/<slug> # writes the nested layout + verifies
```

## Roadmap

- **Daemon (done)**: `mdrv-db daemon run|status|install`: per-slug cron from
  `[db.<slug>.backup]`; each job = backup → verify that backup → checkpoint → retention prune
  (newest always kept); a running owner is a clean skip, retried next occurrence.
  Server mode adds the admin REST + SSE (`/api/*`, cookie auth via `POST /login`,
  `MDRV_DB_ADMIN_TOKEN`) and serves the embedded console; host/port overridable via
  `[daemon]` in the fleet config or `--bind`/`--port` flags. `GET /healthz` is an
  unauthenticated liveness probe; `GET /api/version` (authed) reports the binary
  version. Console scope: fleet dashboard, backup browser, report viewer, backup-now +
  prune (restore stays CLI), live `job.started`/`job.finished` badges via SSE.
  It stops on SIGINT or SIGTERM and lets a running job finish. Retention: `retention_days`
  and/or `keep = N` (newest always kept); the disk guard skips a job when the backup volume
  has less free space than `min_free` (default 1 GiB, `0` disables). A skip is surfaced in
  status/SSE; nothing is ever auto-deleted.
- releases: `just bump`, `just tag`, one push. The workflow checks the tag first, then
  publishes crates.io + npm + AUR ([Cutting a release](#cutting-a-release)).
