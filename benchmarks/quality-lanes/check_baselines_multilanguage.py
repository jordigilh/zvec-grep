#!/usr/bin/env python3
"""No-regression gate for one multi-language retrieval lane result.

The contract is *equal or better* per language and per metric:

- every metric in ``overall`` must be >= its pinned floor in
  ``baselines-multilanguage.json``;
- an improvement passes and is printed, but must be re-pinned in a reviewed
  change so the floor does not silently go stale;
- a regression fails the lane.

Only representation noise is tolerated, plus cross-platform inference drift in
nDCG (``2e-3``, observed at 9.5e-4 between macOS and Ubuntu for an identical
ranked set). MRR, recall and precision are otherwise exact: their quanta are
small enough that a quality tolerance would hide a missed judgement. The
``1e-12`` epsilon exists only because the floors are stored to 12 decimal
places, so a correct run can sit 3e-13 below its own pin.

Build identity (issue #127) is asserted before any metric: the run's
``binary_sha256`` must be one of ``provenance.binary_identities`` in the
baselines file. A mismatch exits 3 with a BUILD IDENTITY MISMATCH report and
skips the metric comparison, so an artifact swap can never pass as drift.
The nDCG tolerance applies to a matching build only.

Cross-language averages are never computed.
"""
from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

from build_identity import identity_problems, print_identity_failure

METRICS = ("ndcg@10", "mrr@10", "recall@10", "precision@10")
# Cross-platform inference drift, not a quality allowance.
NDCG_EPSILON = 2e-3
REPRESENTATION_EPSILON = 1e-12
# Exit code for a build-identity failure: distinct from a metric regression
# (1) and from a usage/configuration error (2) so CI and humans can tell an
# unpinned artifact from a quality change (issue #127).
IDENTITY_EXIT_CODE = 3


def main() -> int:
    here = Path(__file__).resolve().parent
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--baselines", type=Path, default=here / "baselines-multilanguage.json"
    )
    parser.add_argument("--fixture", required=True)
    parser.add_argument("--results", type=Path, required=True)
    args = parser.parse_args()

    baselines = json.loads(args.baselines.read_text(encoding="utf-8"))
    if baselines.get("schema") != "quality-lanes-baselines-multilanguage-v1":
        print("unexpected baselines schema", file=sys.stderr)
        return 2

    entry = baselines.get("fixtures", {}).get(args.fixture)
    if entry is None:
        print(f"no pinned floor for fixture {args.fixture}", file=sys.stderr)
        return 2

    payload = json.loads(args.results.read_text(encoding="utf-8"))
    if payload.get("fixture_id") != args.fixture:
        print(
            f"results are for {payload.get('fixture_id')}, not {args.fixture}",
            file=sys.stderr,
        )
        return 2

    pinned_snapshot = entry.get("fixture_snapshot_sha256")
    measured_snapshot = payload.get("fixture", {}).get("snapshot_sha256")
    if pinned_snapshot != measured_snapshot:
        print(
            f"{args.fixture}: fixture snapshot {measured_snapshot} does not match "
            f"pinned {pinned_snapshot}",
            file=sys.stderr,
        )
        return 2

    # Build identity (issue #127): the floors are only evidence for runs from
    # a pinned artifact, so this check runs before any metric is compared and
    # a mismatch is never absorbed by the nDCG tolerance. A per-fixture
    # ``resolved_model`` pin (optional) also catches a lane that silently
    # resolved a different embedding model than the one the floors measured.
    problems = identity_problems(
        baselines.get("provenance"), payload.get("provenance"), args.fixture
    )
    pinned_resolved_model = entry.get("resolved_model")
    if pinned_resolved_model is not None:
        recorded_resolved_model = (
            payload.get("provenance", {}).get("resolved_model")
            if isinstance(payload.get("provenance"), dict)
            else None
        )
        if recorded_resolved_model != pinned_resolved_model:
            problems.append(
                f"{args.fixture}: pinned resolved_model "
                f"{pinned_resolved_model!r}, but the run resolved "
                f"{recorded_resolved_model!r}"
            )
    if problems:
        print_identity_failure(problems, args.fixture)
        return IDENTITY_EXIT_CODE

    overall = payload.get("overall", {})
    regressions: list[str] = []
    improvements: list[str] = []
    for metric in METRICS:
        got = overall.get(metric)
        floor = entry["retrieval"].get(metric)
        if not isinstance(got, (int, float)) or not isinstance(floor, (int, float)):
            print(f"{args.fixture}: missing {metric}", file=sys.stderr)
            return 2
        epsilon = NDCG_EPSILON if metric == "ndcg@10" else REPRESENTATION_EPSILON
        if got + epsilon < floor:
            regressions.append(
                f"{metric}: {got:.6f} < floor {floor:.6f} ({got - floor:+.6f})"
            )
        elif got > floor + epsilon:
            improvements.append(
                f"{metric}: {got:.6f} > floor {floor:.6f} ({got - floor:+.6f})"
            )

    if improves := improvements:
        for line in improves:
            print(f"{args.fixture}: improvement {line}")
    if regressions:
        print(f"RETRIEVAL REGRESSION: {args.fixture}", file=sys.stderr)
        for line in regressions:
            print(f"  {line}", file=sys.stderr)
        return 1

    print(f"OK: {args.fixture} meets or beats all four pinned floors")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
