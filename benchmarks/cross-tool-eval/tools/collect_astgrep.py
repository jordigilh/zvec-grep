#!/usr/bin/env python3
"""Collect ast-grep candidate units per query for one fixture.

Reads the ast-grep arm expressions (arms/astgrep-<fixture>.json), runs every
expressible pattern with the pinned binary, normalizes matches to manifest
unit IDs via normalize_astgrep, and writes one candidate file:

  out_dir/astgrep-candidates-<fixture>.json
    { "provenance": {...}, "queries": { query_id: { units: [...],
      match_count: N, unmatched: [...] } } }

The provenance block records the computed ast-grep binary sha, the
version and source from the arms file, and the host. The binary is
verified against the arms file's ast_grep_sha256 pin BEFORE collection:
a missing pin fails closed, a mismatched pin aborts, and no output file
is written on failure.

Lane-gap queries (expressible=false) are recorded with units: [] and a
lane_gap: true marker, never silently omitted.
"""

import argparse
import hashlib
import json
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import platform

import normalize_astgrep  # noqa: E402


def verify_arm_pin(arms, ast_grep_arg):
    """Resolve the binary, hash it, and verify the arm-file pin. Fails closed.

    Platform-aware: the arm records per-platform release shas in
    ast_grep_release; the sha for THIS platform is the pin. Arms without
    ast_grep_release fall back to the single ast_grep_sha256 (reference
    platform only).
    """
    which = shutil.which(ast_grep_arg)
    if not which:
        sys.exit(f"ast-grep binary {ast_grep_arg!r} not found on PATH")
    computed_sha = hashlib.sha256(Path(which).resolve().read_bytes()).hexdigest()
    release = arms.get("ast_grep_release") or {}
    system = platform.system().lower()
    key = {"darwin": "macos_binary_sha256",
           "linux": "linux_binary_sha256"}.get(system)
    pinned_sha = release.get(key) if key else None
    if pinned_sha is None:
        pinned_sha = arms.get("ast_grep_sha256")
    if not pinned_sha:
        sys.exit(f"arms file must pin an ast-grep sha for this platform "
                 f"(fail closed); found binary {which} hashes to {computed_sha}")
    if computed_sha != pinned_sha:
        sys.exit(f"ast-grep binary sha mismatch: arms file pins {pinned_sha}, "
                 f"but {which} hashes to {computed_sha}")
    return computed_sha


def load_arm(arms_path, fixture_id):
    """Load an arm: combined file (fixture-sectioned) or single-fixture."""
    d = json.loads(Path(arms_path).read_text())
    if "fixtures" not in d:
        return d  # single-fixture arm (e.g. lane-generated semantic arms)
    fx = d["fixtures"][fixture_id]
    merged = {k: v for k, v in d.items() if k != "fixtures"}
    merged.update(fx)
    return merged


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ast-grep", default="ast-grep")
    ap.add_argument("--fixture-root", required=True)
    ap.add_argument("--manifest", required=True)
    ap.add_argument("--arms", required=True,
                    help="combined arms/astgrep.json")
    ap.add_argument("--lang", default=None,
                    help="overrides the fixture section's language")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    root = Path(args.fixture_root).resolve()
    manifest = json.loads(Path(args.manifest).read_text())
    arms = load_arm(args.arms, manifest["fixture_id"])
    if args.lang is None:
        args.lang = arms["language"]

    # Verify the arm pin before any collection work: a missing or mismatched
    # pin must fail closed, before output exists.
    computed_sha = verify_arm_pin(arms, args.ast_grep)

    out = {}
    for expr in arms["expressions"]:
        qid = expr["query_id"]
        if not expr.get("expressible"):
            out[qid] = {"units": [], "lane_gap": True, "reason": expr.get("reason", "")}
            continue

        patterns = expr.get("patterns") or ([expr["pattern"]] if "pattern" in expr else [])
        rule = expr.get("rule")
        raw = []
        for p in patterns:
            for m in normalize_astgrep.run_astgrep(args.ast_grep, root, p, args.lang):
                m["query_id"] = qid
                raw.append(m)
        if rule:
            for m in normalize_astgrep.run_astgrep_rule(args.ast_grep, root, rule):
                m["query_id"] = qid
                raw.append(m)

        with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as f:
            json.dump(raw, f)
            tmp = f.name
        proc = subprocess.run(
            [sys.executable, str(Path(__file__).parent / "normalize_astgrep.py"),
             "--ast-grep", args.ast_grep, "--fixture-root", str(root),
             "--manifest", args.manifest, "--matches", tmp, "--lang", args.lang],
            capture_output=True, text=True)
        Path(tmp).unlink()
        if proc.returncode != 0:
            sys.exit(proc.stderr)
        norm = json.loads(proc.stdout)
        units = sorted(u for u, v in norm["unit_hits"].items()
                       if qid in v["query_ids"])
        out[qid] = {
            "units": units,
            "match_count": norm["matches_total"],
            "unmatched_count": len(norm["unmatched"]),
            "unmatched": norm["unmatched"],
        }

    provenance = {
        "ast_grep_version": arms.get("ast_grep_version"),
        "ast_grep_sha256": computed_sha,
        "ast_grep_source": arms.get("ast_grep_source"),
        "host": subprocess.run(["uname", "-sm"], capture_output=True,
                               text=True).stdout.strip(),
    }
    result = {"provenance": provenance, "queries": out}
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(result, indent=2) + "\n")
    print(f"wrote {args.out}: {len(out)} queries")


if __name__ == "__main__":
    main()
