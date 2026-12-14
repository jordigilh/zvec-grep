#!/usr/bin/env python3
"""Merge per-arm candidate files into the M2 adjudication pool.

Per the cross-tool evaluation standard: the pool is the union of candidate
units from every arm's output plus the manifest units, per query, so no
arm's recall is capped by another arm's output. Because manifest units are
always pooled in and every arm's candidates are manifest unit IDs, the pool
equals the full unit universe by construction; candidate_pool_complete is
therefore true by construction here and is kept as an explicit, checkable
assertion of that fact (it would carry signal only for corpora where the
manifest is not the whole universe).

Inputs: --candidates <file> (repeatable), --manifest, --truth.
Output: { provenance: {sources}, queries: {qid: {pool: [...], arms:
{arm_name: {units, lane_gap}} }} }
"""

import argparse
import json
import sys
from pathlib import Path


def arm_name(path: str, fixture_id: str) -> str:
    """Derive a stable arm label from a candidates filename.

    zvec-candidates-<fixture>-<config> -> zvec/<config>
    astgrep-candidates-<fixture>       -> ast-grep
    """
    stem = Path(path).stem
    if stem.startswith("zvec-candidates-"):
        rest = stem[len("zvec-candidates-"):]
        if rest.startswith(fixture_id + "-"):
            rest = rest[len(fixture_id) + 1:]
        return "zvec/" + rest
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
    fixture_id = manifest.get("fixture_id", "")
    truth = json.loads(Path(args.truth).read_text())
    all_units = {u["unit_id"] for u in manifest["units"]}

    arms = {}
    for path in args.candidates:
        payload = json.loads(Path(path).read_text())
        label = arm_name(path, fixture_id)
        if label in arms:
            sys.exit(f"duplicate arm label {label!r} from {path}; "
                     f"already loaded from another file")
        queries = payload["queries"]
        truth_ids = {q["id"] for q in truth["queries"]}
        foreign = set(queries) - truth_ids
        if foreign:
            sys.exit(f"candidates file {path} carries query ids not in the "
                     f"truth suite: {sorted(foreign)}")
        missing = truth_ids - set(queries)
        if missing:
            sys.exit(f"candidates file {path} omits truth query ids "
                     f"(silently dropped expression or collector bug): "
                     f"{sorted(missing)}")
        bad_units = set()
        for view in queries.values():
            bad_units |= {u for u in view.get("units", []) if u not in all_units}
        if bad_units:
            sys.exit(f"candidates file {path} carries unit ids not in the "
                     f"fixture manifest: {sorted(bad_units)}")
        arms[label] = queries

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
        "provenance": {"sources": [f"out/{Path(p).name}" for p in args.candidates],
                       "manifest_units": len(all_units)},
        "queries": out,
    }
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(result, indent=2) + "\n")
    print(f"wrote {args.out}: {len(out)} queries pooled")


if __name__ == "__main__":
    main()
