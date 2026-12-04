#!/usr/bin/env python3
"""M4 ast-grep performance measurement (issue #116, per the standard).

ast-grep is stateless: no index, no model — each query is a fresh scan of
the fixture tree. This measures per-query wall time and peak RSS for the
same 9 arm expressions per fixture used in the quality evaluation, on the
same host as the zvec measurements (helios08) for comparability.

The first query per fixture also reflects a cold filesystem cache; note
that zvec's numbers amortize a one-time index build instead.
"""

import argparse
import hashlib
import json
import resource
import subprocess
import sys
import time
from pathlib import Path

EVAL = Path(__file__).resolve().parent.parent
FIXTURES = EVAL.parent / "quality-lanes" / "fixtures"

ALL = ["go-workflow-discovery-v1", "java-workflow-discovery-v1",
       "python-workflow-discovery-v1", "rust-workflow-discovery-v1",
       "typescript-workflow-discovery-v1", "go-inventory-audit-v1",
       "java-inventory-audit-v1", "python-inventory-audit-v1",
       "rust-inventory-audit-v1", "typescript-inventory-audit-v1"]


def load_arm(arms_path, fixture_id):
    """Load an arm: combined file (fixture-sectioned) or single-fixture."""
    import json
    d = json.loads(Path(arms_path).read_text())
    if "fixtures" not in d:
        return d
    fx = d["fixtures"][fixture_id]
    merged = {k: v for k, v in d.items() if k != "fixtures"}
    merged.update(fx)
    return merged


def measure(cmd, cwd):
    proc = subprocess.run(
        [sys.executable, __file__, "--child", json.dumps(cmd), "--child-cwd", str(cwd)],
        capture_output=True, text=True)
    if proc.returncode != 0:
        sys.exit(f"child measurement failed: {proc.stderr[:800]}")
    return json.loads(proc.stdout)


def child_main(cmd, cwd):
    start = time.monotonic()
    proc = subprocess.Popen(cmd, cwd=cwd, stdout=subprocess.DEVNULL,
                            stderr=subprocess.PIPE, text=True)
    _out, err = proc.communicate()
    wall = time.monotonic() - start
    maxrss = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    import platform
    rss = maxrss / (1024 * 1024) if platform.system() == "Darwin" else maxrss / 1024
    print(json.dumps({"rc": proc.returncode, "wall": round(wall, 4),
                      "rss_mb": round(rss, 1), "stderr_tail": err[-400:]}))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--child", help=argparse.SUPPRESS)
    ap.add_argument("--child-cwd", default=".", help=argparse.SUPPRESS)
    ap.add_argument("--ast-grep", default=str(EVAL / "bin" / "ast-grep"))
    ap.add_argument("--fixtures", nargs="+", default=ALL)
    ap.add_argument("--out")
    args = ap.parse_args()

    if args.child:
        child_main(json.loads(args.child), Path(args.child_cwd))
        return
    if not args.out:
        sys.exit("--out is required")

    binary = str(Path(args.ast_grep).resolve())
    bin_sha = hashlib.sha256(Path(binary).read_bytes()).hexdigest()
    results = []

    for fx in args.fixtures:
        fix = FIXTURES / fx
        arms = load_arm(EVAL / "arms" / "astgrep.json", fx)
        lang = arms.get("language", fx.split("-")[0])
        per_query = []
        for expr in arms["expressions"]:
            qid = expr["query_id"]
            if not expr.get("expressible"):
                continue
            cmds = []
            for p in (expr.get("patterns") or ([expr["pattern"]] if "pattern" in expr else [])):
                cmds.append([binary, "run", "--json", "--pattern", p,
                             "--lang", lang, str(fix)])
            if expr.get("rule"):
                cmds.append([binary, "scan", "--json", "--inline-rules",
                             expr["rule"], str(fix)])
            walls = []
            rss = 0.0
            for cmd in cmds:
                m = measure(cmd, fix)
                if m["rc"] != 0:
                    sys.exit(f"ast-grep failed for {fx}/{qid}: {m['stderr_tail']}")
                walls.append(m["wall"])
                rss = max(rss, m["rss_mb"])
            per_query.append({"query_id": qid, "wall_seconds": round(sum(walls), 4),
                              "peak_rss_mb": rss})
        total = sum(q["wall_seconds"] for q in per_query)
        results.append({
            "fixture": fx, "language": lang, "queries": per_query,
            "total_query_seconds": round(total, 3),
            "avg_query_seconds": round(total / len(per_query), 4),
            "max_rss_mb": max(q["peak_rss_mb"] for q in per_query),
        })
        print(f"{fx}: {len(per_query)} queries, avg "
              f"{results[-1]['avg_query_seconds']*1000:.0f}ms/query, "
              f"max rss {results[-1]['max_rss_mb']:.0f}MB")

    report = {
        "provenance": {
            "ast_grep_sha256": bin_sha,
            "host": subprocess.run(["uname", "-sm"], capture_output=True,
                                   text=True).stdout.strip(),
            "note": "stateless: every query is a fresh full-tree scan; no "
                    "index, no model. Filesystem cache warms after the "
                    "first query per fixture.",
        },
        "results": results,
    }
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
