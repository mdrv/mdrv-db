# mdrv-db's every command. prek.toml only calls these recipes, so a commit, a push and a person run the same ones.
set shell := ["bash", "-cu"]

# list every recipe
default:
    @just --list

# the release binary with the turso port: what the CLI suite, `run` and the console embed use
build:
    cargo build --release --locked -p mdrv-db --features turso

# the admin console: builds packages/console/dist, then `just build` copies it into the crate
console:
    cd packages/console && bun install --frozen-lockfile && bun run build
    just build

# formatting, shellcheck, versions in sync (seven places and the toolchain pins), binstall metadata
check:
    cargo fmt --all -- --check
    shellcheck scripts/*.sh install.sh
    just version-check
    scripts/binstall-check.sh

# everything a release must pass first: check, then test
gate: check
    just test

# the embedded console, clippy, the unit tests, the CLI suite and the addon smokes
test:
    just console-check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    cargo test --workspace --all-features
    just citest
    just napi

# the release binary against a scratch fleet of databases: the CLI suite
citest: build
    bash scripts/cli-test.sh

# the npm addon built from this tree, loaded by Bun, then the event kit's smoke on top of it
napi:
    scripts/napi-smoke.sh

# the console built in a temporary directory, compared with packages/console/dist and the embedded copy
console-check:
    scripts/console-check.sh

# the version Cargo.toml names
version:
    @scripts/version.sh

# seven places and the toolchain pins agree; `just version-check --tag vX.Y.Z` asks the tagged commit instead
version-check *args:
    scripts/version-check.sh {{args}}

# move the version everywhere, update Cargo.lock, commit `chore: release x.y.z`; refuses a dirty tree
bump ver:
    scripts/bump.sh {{ver}}

# an annotated tag v<version> on a clean tree that says that version everywhere; pushing it starts the release
tag:
    scripts/tag.sh

# a release tag is annotated, and its commit says the tag's version: those on the commits being pushed, or the names given
tag-check *tags:
    scripts/tag-check.sh {{tags}}

# release readiness: versions and toolchain pins in sync, binstall metadata, the crate as crates.io would package it
publish-dry:
    just version-check
    scripts/binstall-check.sh
    cargo publish --dry-run --locked -p mdrv-db

# after a release: tag, GitHub, crates.io, npm and the AUR all say x.y.z, and the AUR checksums the crate; --wait rides out npm's processing minutes
release-verify *args:
    scripts/release-verify.sh {{args}}

# the fleet console on the Nushell TUI (needs Nushell 0.117+ and mdrv-db on PATH; offline; `--inspect <dir>` for one database, read-only)
nu-tui *args:
    nu nu/console.nu {{args}}

# the daemon and the console from the release binary (needs MDRV_DB_ADMIN_TOKEN)
run config port="8300" host="127.0.0.1":
    MDRV_DB_ADMIN_TOKEN="${MDRV_DB_ADMIN_TOKEN:?set MDRV_DB_ADMIN_TOKEN}" \
      ./target/release/mdrv-db --config {{config}} \
      daemon run --bind {{host}} --port {{port}} --console packages/console/dist
