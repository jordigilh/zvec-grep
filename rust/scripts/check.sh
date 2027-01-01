#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
workspace_dir="$(cd -- "${script_dir}/.." && pwd)"
cd "${workspace_dir}"

cargo fmt --all --check
# Derived from workspace members, mirroring the CI lane's derivation so
# the local mirror cannot drift (owner directive: "Fix in this PR").
for package in $(cargo metadata --locked --no-deps --format-version 1 | python3 -c 'import json,sys; [print(m["name"]) for m in json.load(sys.stdin)["packages"]]'); do
  cargo check --package "${package}" --all-targets
done
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo metadata --no-deps --format-version 1 >/dev/null
node --test scripts/npm-local.test.mjs npm/meta/install.test.cjs
