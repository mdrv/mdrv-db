# Security policy

`mdrv-db` is personal software (see the top of the README). This page says
what to expect anyway, so a report is not a shot in the dark.

## Supported versions

| Version            | Fixes                                  |
| ------------------ | -------------------------------------- |
| latest `vX.Y.Z`    | fixes land in the next tag             |
| any older tag      | none: upgrade, or patch it yourself (MIT) |

There are no backport branches.

## Reporting a vulnerability

Use GitHub's private vulnerability reporting on this repository (Security
tab, "Report a vulnerability"). If it is unavailable, open an issue that
names the affected verb or API and nothing else, and ask for a contact.

There is no support commitment and no SLA: a report can sit. If you run
`mdrv-db` on data you cannot afford to lose, plan to verify and patch it
yourself.

## What runs, and when

- Every push to `main` and every pull request runs formatting, clippy (default
  and all features), the test suite, a release build, the CLI test, a build
  and smoke of the npm addon, and a check that the embedded console matches
  its source: `.github/workflows/ci.yml`.
- Weekly, and on demand: `cargo audit` over `Cargo.lock`. It fails on
  vulnerabilities. Advisories without a fixed release (unsound or unmaintained
  dependencies) are warnings and stay visible in the job log.
- On a release tag: the versions in Cargo, npm and the README must agree, and
  the toolchain pin must match `rust-toolchain.toml`, or the release stops
  before anything is published.
- GitHub Actions are pinned to commit SHAs (the toolchain action by version).
  Workflows run with read-only access to the repository, except the one job
  that creates the GitHub release.

## Design boundaries worth knowing

- **One read path.** `query()` accepts a single `SELECT` or `VALUES`
  statement, bare or behind a `WITH` clause; anything else is refused before
  it reaches the SQL engine. Writes go through `execute()`, which journals
  first.
- **One owner per data directory.** The engine's lock refuses a second
  process. A CLI verb that opens the engine expects the owner to be stopped,
  and its error says so.
- **Recovery is conservative.** It halts on the first entry it cannot replay
  and names that entry. Nothing is skipped unless an operator says so
  (`mdrv-db repair --skip-lsn N`), and a skipped entry is lost by that choice.
- **No encryption at rest.** Data directories and backups hold plain files:
  whoever can read the disk can read the data.
- **No outbound network.** The engine, the CLI and the daemon's job runner
  open no connections. `mdrv-db daemon run` serves an admin console; it binds
  to 127.0.0.1 unless told otherwise and wants a token
  (`MDRV_DB_ADMIN_TOKEN`).
