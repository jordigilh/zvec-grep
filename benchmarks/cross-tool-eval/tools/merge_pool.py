#!/usr/bin/env python3
"""Merge per-arm candidate files into the M2 adjudication pool.

Per the cross-tool evaluation standard: the pool is the union of candidate
units from every arm's output plus the manifest units, per query, so no
arm's recall is capped by another arm's output. candidate_pool_complete is
declared per query: true when the pool equals the full unit universe (or
the arms' union plus manifest units, which by construction it always does
here — the flag therefore records whether any POOLING arm contributed a
strict subset, i.e. whether unjudged units remain possible).

Inputs: --candidates <file> (repeatable), --manifest, --truth.
Output: { provenance: {sources}, queries: {qid: {pool: [...], arms:
{arm_name: {units, lane_gap}} }} }
"""

import argparse
import json
from pathlib import Path


def arm_name(path: str) -> str:
    """e.g. zvec-candidates-go-workflow-discovery-v1-default -> zvec/default."""
    stem = Path(path).stem
    if stem.startswith("zvec-candidates-"):
        return "zvec/" + stem.rsplit("-", 1)[-1]
    if stem.startswith("astgrep-candidates-"):
        return "ast-grep"
    return stem


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--candidates", action="append", required=True)
    ap.add_argument("--manifest", required=True)
    ap.add_argument("--truth", required=True)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    manifest = json.loads(Path(args.manifest).read_text())
    truth = json.loads(Path(args.truth).read_text())
    all_units = {u["unit_id"] for u in manifest["units"]}

    arms = {}
    for path in args.candidates:
        payload = json.loads(Path(path).read_text())
        arms[arm_name(path)] = payload["queries"]

    out = {}
    for q in truth["queries"]:
        qid = q["id"]
        pool = set(all_units)  # manifest units always in the pool
        arm_views = {}
        for name, queries in arms.items():
            units = set(queries.get(qid, {}).get("units", []))
            lane_gap = bool(queries.get(qid, {}).get("lane_gap"))
            pool |= units
            arm_views[name] = {
                "units": sorted(units),
                "lane_gap": lane_gap,
            }
        out[qid] = {
            "pool": sorted(pool),
            "pool_size": len(pool),
            "candidate_pool_complete": pool == all_units,
            "arms": arm_views,
        }

    result = {
        "provenance": {"sources": args.candidates,
                       "manifest_units": len(all_units)},
        "queries": out,
    }
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(result, indent=2) + "\n")
    print(f"wrote {args.out}: {len(out)} queries pooled")


if __name__ == "__main__":
    main()
