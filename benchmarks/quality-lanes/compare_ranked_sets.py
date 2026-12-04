#!/usr/bin/env python3
"""Compare the ranked unit sets of two multi-language lane runs (issue #127,
item 2: the rebuild-parity experiment as a runnable harness).

Same-commit rebuilds can differ (issue #75: two of eight fixture queries
reordered between the native and container linkage, including a #1 flip).
This tool turns "unreproducible" into a measured, bounded number: given two
``metrics.json`` payloads produced by ``run_qeval_multilanguage.py`` (or two
``normalized-runs.json`` payloads produced by ``run_qeval.py``), it compares
the per-query ranked unit-id lists and reports every query that reorders,
names the units that swapped, and flags top-1 flips.

The comparison is on ranked unit-id lists only — elapsed times, unmatched
hit reports and metric aggregates are deliberately ignored, because parity
is about the ranking the artifact produces.

Exit codes: 0 when every shared query has an identical ranking; 1 when any
query reorders, a query is missing from either side, or the fixtures do not
match; 2 on usage/input errors.

Manual invocation (the two linkage modes in the tree):

  # build A: the default cargo build (ort crate download-binaries, static ORT)
  cargo build --manifest-path rust/Cargo.toml --release --locked -p zg

  # build B: the native/CLT macOS build per rust/NATIVE_MACOS.md (or a
  # system-ORT build via ORT_DYLIB_PATH where provisioned)

  # run one lane with each binary (unique work-root basenames; zg registers
  # workspaces by folder basename), then:
  python3 compare_ranked_sets.py run-a/metrics.json run-b/metrics.json
"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any


def load_payload(path: Path) -> dict[str, Any]:
    payload = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(payload, dict):
        raise SystemExit(f"{path}: payload is not a JSON object")
    return payload


def query_rankings(payload: dict[str, Any]) -> dict[str, list[str]]:
    """Per-query ranked unit-id lists from a metrics or normalized-runs payload."""
    per_query = payload.get("per_query")
    if isinstance(per_query, list):
        return {
            row["id"]: [hit["unit_id"] for hit in row["results"]]
            for row in per_query
        }
    runs = payload.get("runs")
    if isinstance(runs, list) and runs:
        return {
            row["id"]: [hit["unit_id"] for hit in row["results"]]
            for row in runs[0].get("queries", [])
        }
    raise SystemExit("payload has neither per_query nor runs[0].queries")


def swapped_pairs(left: list[str], right: list[str]) -> list[tuple[str, str]]:
    """Unit pairs whose relative order flipped between the two rankings."""
    position = {unit: index for index, unit in enumerate(right)}
    swaps = []
    for i in range(len(left)):
        for j in range(i + 1, len(left)):
            a, b = left[i], left[j]
            if a in position and b in position and position[a] > position[b]:
                swaps.append((a, b))
    return swaps


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("left", type=Path, help="metrics.json from build A")
    parser.add_argument("right", type=Path, help="metrics.json from build B")
    args = parser.parse_args()

    left_payload = load_payload(args.left)
    right_payload = load_payload(args.right)

    left_fixture = left_payload.get("fixture_id")
    right_fixture = right_payload.get("fixture_id")
    if left_fixture != right_fixture:
        print(
            f"fixtures differ: {left_fixture!r} vs {right_fixture!r}",
            file=sys.stderr,
        )
        return 2

    left_provenance = left_payload.get("provenance", {})
    right_provenance = right_payload.get("provenance", {})
    for side, provenance in (("A", left_provenance), ("B", right_provenance)):
        if isinstance(provenance, dict):
            print(
                f"build {side}: binary_sha256 "
                f"{provenance.get('binary_sha256')}, resolved_model "
                f"{provenance.get('resolved_model')}"
            )

    left = query_rankings(left_payload)
    right = query_rankings(right_payload)
    if set(left) != set(right):
        print(
            f"query sets differ: only in A {sorted(set(left) - set(right))}, "
            f"only in B {sorted(set(right) - set(left))}",
            file=sys.stderr,
        )
        return 1

    reordered = 0
    top1_flips = 0
    for query_id in left:
        a, b = left[query_id], right[query_id]
        if a == b:
            continue
        reordered += 1
        if a and b and a[0] != b[0]:
            top1_flips += 1
            top1 = " [top-1 flip]"
        else:
            top1 = ""
        print(f"{query_id}: REORDERED{top1}")
        print(f"  A: {a}")
        print(f"  B: {b}")
        for first, second in swapped_pairs(a, b):
            print(f"  swapped: {first} <-> {second}")

    total = len(left)
    print(
        f"{left_fixture}: {total} queries, {total - reordered} identical, "
        f"{reordered} reordered, {top1_flips} top-1 flips"
    )
    if reordered:
        print(
            "REBUILD PARITY: rankings differ between the two builds; the "
            "difference above is the measured drift for this lane.",
            file=sys.stderr,
        )
        return 1
    print(f"REBUILD PARITY: {left_fixture} rankings are identical across builds")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
