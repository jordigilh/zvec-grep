#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
workspace_dir="$(cd -- "${script_dir}/.." && pwd)"
cd "${workspace_dir}"

cargo fmt --all --check
# Derived from workspace members, mirroring the CI lane's derivation so
# the local mirror cannot drift (owner directive: "Fix in this PR").
# python3 is a repo prerequisite (scripts/*.py already require it).
# Assign-then-assert, never a bare for-in-$(): a command substitution in
# a for-list swallows pipeline failures even under set -e (ensemble
# round-1 HIGH).
packages=$(cargo metadata --locked --no-deps --format-version 1 | python3 -c 'import json,sys; [print(m["name"]) for m in json.load(sys.stdin)["packages"]]')
test -n "$packages"
for package in $packages; do
  cargo check --locked --package "${package}" --all-targets
done
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo metadata --locked --no-deps --format-version 1 >/dev/null
node --test scripts/npm-local.test.mjs npm/meta/install.test.cjs
