#!/bin/sh
# Checks Cargo.lock against the RustSec advisory database. Any advisory,
# unmaintained crate or yanked version fails; fix it by updating the
# dependency. `.cargo/audit.toml` may only list advisories without a fixed
# release, each with its reason.
set -eu
cd "$(dirname "$0")/.."
exec cargo audit --deny warnings "$@"
