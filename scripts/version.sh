#!/usr/bin/env bash
# The version of the working tree: the line of Cargo.toml that every other
# release file has to repeat (scripts/version-check.sh compares them). The
# scripts that start from it call this one, so the line is read in one place.
#
#   scripts/version.sh            # prints 0.6.4
set -euo pipefail
cd "$(dirname "$0")/.."

grep -m1 '^version = ' Cargo.toml | sed 's/version = "\(.*\)"/\1/'
