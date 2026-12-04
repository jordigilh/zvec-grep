#!/usr/bin/env python3
"""M4 performance measurement (issue #116, per the standard).

On the same fixtures as the quality evaluation, per model config:
  - index build time (wall)
  - cold query latency (first hybrid query after a fresh index)
  - warm query latency (average of subsequent queries)
  - peak memory (max RSS per measured invocation)

Measured on helios08 (linux/amd64) or the ubuntu CI runner — never macOS
for CI-referenceable numbers. Binary shas recorded alongside. Performance
never overrides quality verdicts.

Each measurement runs in an isolated child process (this script re-execs
itself in --child mode) so ru_maxrss is per-invocation and portable.
"""

import argparse
import hashlib
import json
import resource
import subprocess
import sys
import tempfile
import time
from fnmatch import fnmatch
from pathlib import Path

EVAL = Path(__file__).resolve().parent.parent
REPO = EVAL.parent.parent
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
    """Run cmd in an isolated child; return {rc, wall, rss_mb, stderr_tail}."""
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
    # darwin reports bytes, linux reports KiB
    import platform
    rss = maxrss / (1024 * 1024) if platform.system() == "Darwin" else maxrss / 1024
    print(json.dumps({"rc": proc.returncode, "wall": round(wall, 4),
                      "rss_mb": round(rss, 1), "stderr_tail": err[-400:]}))


def copy_sources(fixture_root: Path, manifest: dict, work_root: Path):
    import shutil
    include = manifest["source"]["include"]
    exclude = manifest["source"]["exclude"]
    for src in fixture_root.rglob("*"):
        if not src.is_file():
            continue
        rel = str(src.relative_to(fixture_root))
        if not any(fnmatch(rel, p) for p in include):
            continue
        if any(fnmatch(rel, p) for p in exclude):
            continue
        dst = work_root / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--child", help=argparse.SUPPRESS)
    ap.add_argument("--child-cwd", default=".", help=argparse.SUPPRESS)
    ap.add_argument("--zg", default=str(REPO / "rust" / "target" / "release" / "zg"))
    ap.add_argument("--model-cache", default="~/.zvec-grep/models")
    ap.add_argument("--fixtures", nargs="+", default=ALL)
    ap.add_argument("--warm-queries", type=int, default=5)
    ap.add_argument("--out")
    args = ap.parse_args()

    if args.child:
        child_main(json.loads(args.child), Path(args.child_cwd))
        return

    if not args.out:
        sys.exit("--out is required")

    zg = str(Path(args.zg).resolve())
    model_cache = str(Path(args.model_cache).expanduser().resolve())
    zg_sha = hashlib.sha256(Path(zg).read_bytes()).hexdigest()
    results = []

    for fx in args.fixtures:
        fix = FIXTURES / fx
        manifest = json.loads((fix / "manifest.json").read_text())
        truth = json.loads((fix / "truth.json").read_text())
        query_texts = [q["query"] for q in truth["queries"]][:1 + args.warm_queries]
        arms = load_arm(EVAL / "arms" / "zvec.json", fx)
        for cfg_name, cfg in arms["model_configs"].items():
            with tempfile.TemporaryDirectory(prefix="perf-") as tmp:
                run_name = f"perf-{fx[:12]}-{cfg_name}"
                work = (Path(tmp) / run_name).resolve()
                work.mkdir()
                copy_sources(fix, manifest, work)
                m = measure([zg, "--index", "--name", run_name,
                             "--embedding", cfg["model"],
                             "--model-cache", model_cache,
                             "--device", cfg["device"],
                             "--mode", "direct"], work)
                if m["rc"] != 0:
                    sys.exit(f"index build failed for {fx}/{cfg_name}: {m['stderr_tail']}")
                index_s, index_rss = m["wall"], m["rss_mb"]
                latencies = []
                for qt in query_texts:
                    m = measure([zg, "--mode", "direct", "--refresh", "off",
                                 "--limit", "7", "--model-cache", model_cache,
                                 "--device", cfg["device"],
                                 "--hybrid", qt], work)
                    if m["rc"] != 0:
                        sys.exit(f"query failed for {fx}/{cfg_name}: {m['stderr_tail']}")
                    latencies.append(m["wall"])
                subprocess.run([zg, "--index", "--drop", "--yes"], cwd=work,
                               capture_output=True)
                cold = latencies[0]
                warm = sum(latencies[1:]) / max(len(latencies) - 1, 1)
                results.append({
                    "fixture": fx, "model_config": cfg_name, "model": cfg["model"],
                    "index_build_seconds": round(index_s, 3),
                    "index_peak_rss_mb": round(index_rss, 1),
                    "cold_query_seconds": round(cold, 3),
                    "warm_query_seconds_avg": round(warm, 3),
                    "warm_query_count": len(latencies) - 1,
                })
                print(f"{fx} {cfg_name}: index {index_s:.1f}s "
                      f"cold {cold*1000:.0f}ms warm {warm*1000:.0f}ms "
                      f"rss {index_rss:.0f}MB")

    report = {
        "provenance": {
            "zg_sha256": zg_sha,
            "zg_source": "built on this host from 0ed2da9 (rust/ pin) via "
                         "ORT_LIB_LOCATION + ORT_PREFER_DYNAMIC_LINK against the "
                         "PyPI onnxruntime 1.28.0 wheel",
            "host": subprocess.run(["uname", "-sm"], capture_output=True,
                                   text=True).stdout.strip(),
            "note": "M4 per the standard: performance never overrides quality",
        },
        "results": results,
    }
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
