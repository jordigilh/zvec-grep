#!/usr/bin/env python3
"""Hash-pin the cross-tool evaluation tree (M3, per the standard).

Pins the fixture truths, arm files, and reconciliation records — the
evaluation's inputs. Generated artifacts under out/ are NOT pinned here;
the lane runner's drift check owns them (regenerate-and-diff, excluding
provenance.host).

Usage:
  pin_cross_tool.py --regenerate   # write baselines-cross-tool.json
  pin_cross_tool.py                # verify
"""

import argparse
import hashlib
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent  # benchmarks/cross-tool-eval
BASELINES = ROOT / "baselines-cross-tool.json"

PIN_GLOBS = [
    "fixtures/*/truth-cross-tool-v1.json",
    "arms/*.json",
    "blind/reconciliation-*.json",
    "blind/grades-*.json",
    "blind/report-*.json",
    "blind/package-*.json",
    "REPORT.md",
]


def pin_map():
    pins = {}
    for pattern in PIN_GLOBS:
        for p in sorted(ROOT.glob(pattern)):
            rel = str(p.relative_to(ROOT))
            pins[rel] = hashlib.sha256(p.read_bytes()).hexdigest()
    return pins


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--regenerate", action="store_true")
    args = ap.parse_args()

    pins = pin_map()
    if args.regenerate:
        BASELINES.write_text(json.dumps(
            {"schema": "cross-tool-baselines-v1",
             "policy": ("Report-only lane pins: evaluation inputs (truths, arms, "
                        "reconciliations, report) must not drift; re-pin only via "
                        "--regenerate in a reviewed change. Generated out/ artifacts "
                        "are drift-checked by the lane runner, not pinned here."),
             "files": pins}, indent=2) + "\n")
        print(f"regenerated pin map: {len(pins)} files")
        return

    if not BASELINES.exists():
        sys.exit("baselines-cross-tool.json missing; run --regenerate in a reviewed change")
    committed = json.loads(BASELINES.read_text())["files"]
    problems = []
    for rel, sha in committed.items():
        p = ROOT / rel
        if not p.exists():
            problems.append(f"{rel}: pinned but missing")
        elif hashlib.sha256(p.read_bytes()).hexdigest() != sha:
            problems.append(f"{rel}: hash mismatch")
    for rel in pins:
        if rel not in committed:
            problems.append(f"{rel}: present but not pinned")
    if problems:
        print("CROSS-TOOL PIN MISMATCH:")
        for p in problems:
            print(f"  {p}")
        sys.exit("Vendored evaluation inputs must not drift; re-pin only via a reviewed change.")
    print(f"OK: all {len(committed)} cross-tool files match their pins")


if __name__ == "__main__":
    main()
