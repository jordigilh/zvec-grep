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

Exit codes: 0 when every query has an identical ranking; 1 when any query
reorders, or the two payloads' query sets differ (both non-empty); 2 on
usage/input errors: mismatched or missing fixture ids, missing or malformed
payload/query/hit fields, empty query sets on either side, duplicate query
ids.

Manual invocation (toolchain-environment comparison; both builds currently
link the crate-static ORT, since the ort crate is pinned to
`download-binaries` and `load-dynamic`/`ORT_DYLIB_PATH` is not adopted):

  # build A: the default cargo build (ort crate download-binaries, static ORT)
  cargo build --manifest-path rust/Cargo.toml --release --locked -p zg

  # build B: the native/CLT macOS build per rust/NATIVE_MACOS.md — a different
  # toolchain environment, not a different ORT linkage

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

EXIT_INPUT_ERROR = 2


class InputError(Exception):
    """A payload or invocation is unusable (exit 2, never ranking drift)."""


def load_payload(path: Path) -> dict[str, Any]:
    try:
        payload = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise InputError(f"{path}: cannot read JSON payload: {error}") from error
    if not isinstance(payload, dict):
        raise InputError(f"{path}: payload is not a JSON object")
    return payload


def _rankings_from_rows(rows: object, context: str) -> dict[str, list[str]]:
    if not isinstance(rows, list):
        raise InputError(f"{context}: expected a list of query rows")
    rankings: dict[str, list[str]] = {}
    for index, row in enumerate(rows):
        if not isinstance(row, dict):
            raise InputError(f"{context}: query row [{index}] is not an object")
        query_id = row.get("id")
        if not isinstance(query_id, str) or not query_id:
            raise InputError(f"{context}: query row [{index}] has no id")
        if query_id in rankings:
            raise InputError(f"{context}: duplicate query id {query_id!r}")
        results = row.get("results")
        if not isinstance(results, list):
            raise InputError(
                f"{context}: query {query_id!r} results is not a list"
            )
        units: list[str] = []
        for hit_index, hit in enumerate(results):
            if not isinstance(hit, dict) or not isinstance(hit.get("unit_id"), str):
                raise InputError(
                    f"{context}: query {query_id!r} hit [{hit_index}] has no "
                    "unit_id"
                )
            units.append(hit["unit_id"])
        rankings[query_id] = units
    return rankings


def query_rankings(payload: dict[str, Any]) -> dict[str, list[str]]:
    """Per-query ranked unit-id lists from a metrics or normalized-runs payload."""
    if "per_query" in payload:
        return _rankings_from_rows(payload["per_query"], "per_query")
    runs = payload.get("runs")
    if not isinstance(runs, list) or not runs:
        raise InputError(
            "payload has neither per_query nor a non-empty runs list"
        )
    if not isinstance(runs[0], dict):
        raise InputError("runs[0] is not an object")
    if "queries" not in runs[0]:
        raise InputError("runs[0] has no queries")
    return _rankings_from_rows(runs[0]["queries"], "runs[0].queries")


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

    try:
        left_payload = load_payload(args.left)
        right_payload = load_payload(args.right)

        left_fixture = left_payload.get("fixture_id")
        right_fixture = right_payload.get("fixture_id")
        for side, fixture in (("A", left_fixture), ("B", right_fixture)):
            if not isinstance(fixture, str) or not fixture:
                raise InputError(f"payload {side} records no fixture_id")
        if left_fixture != right_fixture:
            print(
                f"fixtures differ: {left_fixture!r} vs {right_fixture!r}",
                file=sys.stderr,
            )
            return EXIT_INPUT_ERROR

        left = query_rankings(left_payload)
        right = query_rankings(right_payload)
    except InputError as error:
        print(f"INPUT ERROR: {error}", file=sys.stderr)
        return EXIT_INPUT_ERROR

    # A zero-query ranking is never a legitimate parity input: both-empty
    # would otherwise report "identical" without comparing anything, and a
    # one-sided empty set is a malformed run, not ranking drift.
    if not left and not right:
        print(
            "INPUT ERROR: no queries to compare on either side",
            file=sys.stderr,
        )
        return EXIT_INPUT_ERROR
    if not left or not right:
        print(
            f"INPUT ERROR: one side has no queries (A={len(left)}, "
            f"B={len(right)})",
            file=sys.stderr,
        )
        return EXIT_INPUT_ERROR

    left_provenance = left_payload.get("provenance", {})
    right_provenance = right_payload.get("provenance", {})
    for side, provenance in (("A", left_provenance), ("B", right_provenance)):
        if isinstance(provenance, dict):
            print(
                f"build {side}: binary_sha256 "
                f"{provenance.get('binary_sha256')}, resolved_model "
                f"{provenance.get('resolved_model')}"
            )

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
