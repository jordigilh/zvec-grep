#!/usr/bin/env python3
"""Run the full cross-tool evaluation lane (report-only, M3).

Per fixture: collect ast-grep candidates, collect zvec candidates for all
model configs (cross-tool + semantic lanes), merge pools, score. Then:
  - verify input pins (pin_cross_tool.py)
  - drift-check the regenerated out/ artifacts against the committed ones,
    excluding provenance.host (cross-host byte comparability per README)

Report-only: results are printed and written; quality changes do NOT fail
the run (no baselines to gate on yet). Pin failures and drift DO fail.
"""

import argparse
import json
import subprocess
import sys
import tempfile
from pathlib import Path

EVAL = Path(__file__).resolve().parent.parent
REPO = EVAL.parent.parent
FIXTURES = EVAL.parent / "quality-lanes" / "fixtures"

ALL = ["go-workflow-discovery-v1", "java-workflow-discovery-v1",
       "python-workflow-discovery-v1", "rust-workflow-discovery-v1",
       "typescript-workflow-discovery-v1", "go-inventory-audit-v1",
       "java-inventory-audit-v1", "python-inventory-audit-v1",
       "rust-inventory-audit-v1", "typescript-inventory-audit-v1"]


def run(cmd, **kw):
    proc = subprocess.run(cmd, capture_output=True, text=True, **kw)
    if proc.returncode != 0:
        sys.exit(f"FAILED: {' '.join(map(str, cmd))}\n{proc.stdout}\n{proc.stderr}")
    return proc.stdout


VOLATILE_PROVENANCE_KEYS = {
    # host and build/platform-dependent binary shas: verified by the
    # fail-closed pin checks, excluded from the drift comparison
    "host", "zg_sha256", "ast_grep_sha256", "zg_pin_mode", "drop_failed",
}


def strip_volatile(obj):
    """Normalize provenance fields that legitimately vary across hosts."""
    if isinstance(obj, dict):
        return {k: ("<<excluded>>" if k in VOLATILE_PROVENANCE_KEYS
                    else strip_volatile(v)) for k, v in obj.items()}
    if isinstance(obj, list):
        return [strip_volatile(x) for x in obj]
    return obj


def drift_check(path: Path, committed_root: Path, failures: list):
    committed = committed_root / "out" / path.name
    if not committed.exists():
        failures.append(f"out/{path.name}: regenerated but not committed")
        return
    a = strip_volatile(json.loads(committed.read_text()))
    b = strip_volatile(json.loads(path.read_text()))
    if a != b:
        failures.append(f"out/{path.name}: drift vs committed (excluding provenance.host)")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ast-grep", default=str(EVAL / "bin" / "ast-grep"))
    ap.add_argument("--zg", default=str(REPO / "rust" / "target" / "release" / "zg"))
    ap.add_argument("--model-cache", default="~/.zvec-grep/models")
    ap.add_argument("--zg-source-build", action="store_true",
                    help="cross-platform zg pin mode (CI): verify the repo "
                         "contains the pinned zg_commit, then collect with "
                         "the source pin instead of the binary sha")
    ap.add_argument("--score-out",
                    help="persistent copy of the score report (CI uploads this)")
    ap.add_argument("--skip-drift", action="store_true",
                    help="skip the drift comparison; regenerated artifacts "
                         "are still discarded (outputs go to a tempdir)")
    args = ap.parse_args()

    # 1. input pins
    run([sys.executable, str(EVAL / "tools" / "pin_cross_tool.py")])

    if args.zg_source_build:
        arm = json.loads((EVAL / "arms" / "zvec-go-workflow-v1.json").read_text())
        commit = arm["zg_commit"].split()[0]
        proc = subprocess.run(["git", "-C", str(REPO), "cat-file", "-e",
                               f"{commit}^{{commit}}"], capture_output=True)
        if proc.returncode != 0:
            sys.exit(f"--zg-source-build: pinned zg_commit {commit} not found "
                     f"in this repository")

    # collectors change cwd; arm binaries must be absolute
    ast_grep = str(Path(args.ast_grep).resolve())
    zg = str(Path(args.zg).resolve())
    model_cache = str(Path(args.model_cache).expanduser().resolve())
    failures = []

    with tempfile.TemporaryDirectory(prefix="cross-tool-lane-") as tmp:
        out_dir = Path(tmp) / "out"
        out_dir.mkdir()
        for fx in ALL:
            fix = FIXTURES / fx
            lang = fx.split("-")[0]
            dom = "inventory" if "inventory" in fx else "workflow"
            run([sys.executable, str(EVAL / "tools" / "collect_astgrep.py"),
                 "--ast-grep", ast_grep, "--fixture-root", str(fix),
                 "--manifest", str(fix / "manifest.json"),
                 "--arms", str(EVAL / f"arms/astgrep-{lang}-{dom}-v1.json"),
                 "--lang", lang,
                 "--out", str(out_dir / f"astgrep-candidates-{fx}.json")])
            for cfg in ("default", "model2vec", "best-per-language"):
                for lane, arms, truth in (
                    ("cross", EVAL / f"arms/zvec-{lang}-{dom}-v1.json",
                     EVAL / f"fixtures/{fx}/truth-cross-tool-v1.json"),
                    ("semantic", EVAL / f"arms/zvec-{fx}-semantic.json",
                     fix / "truth.json")):
                    name = (f"zvec-candidates-{fx}-{cfg}.json" if lane == "cross"
                            else f"zvec-semantic-{fx}-{cfg}.json")
                    run([sys.executable, str(EVAL / "tools" / "collect_zvec.py"),
                         "--zg", zg, "--ast-grep", ast_grep,
                         "--fixture-root", str(fix),
                         "--manifest", str(fix / "manifest.json"),
                         "--arms", str(arms), "--truth", str(truth),
                         "--model-cache", model_cache,
                         *(["--zg-source-build"] if args.zg_source_build else []),
                         "--model-config", cfg,
                         "--out", str(out_dir / name)])
            run([sys.executable, str(EVAL / "tools" / "merge_pool.py"),
                 "--candidates", str(out_dir / f"astgrep-candidates-{fx}.json"),
                 "--candidates", str(out_dir / f"zvec-candidates-{fx}-default.json"),
                 "--candidates", str(out_dir / f"zvec-candidates-{fx}-model2vec.json"),
                 "--candidates", str(out_dir / f"zvec-candidates-{fx}-best-per-language.json"),
                 "--manifest", str(fix / "manifest.json"),
                 "--truth", str(EVAL / f"fixtures/{fx}/truth-cross-tool-v1.json"),
                 "--out", str(out_dir / f"pool-{fx}.json")])
            print(f"collected {fx}")

        run([sys.executable, str(EVAL / "tools" / "score.py"),
             "--fixtures", *ALL,
             "--eval-root", str(EVAL), "--lanes-root", str(EVAL.parent / "quality-lanes"),
             "--out", str(out_dir / "score-report.json")])
        if args.score_out:
            import shutil as _sh
            _sh.copy2(out_dir / "score-report.json", args.score_out)
            print(f"score report copied to {args.score_out}")

        # 2. drift check (report-only quality; drift in artifacts fails).
        # Both directions: regenerated files must match committed, and
        # committed files the lane no longer regenerates are orphans.
        if not args.skip_drift:
            regenerated = {p.name for p in out_dir.glob("*.json")}
            for p in sorted(out_dir.glob("*.json")):
                drift_check(p, EVAL, failures)
            for p in sorted((EVAL / "out").glob("*.json")):
                if p.name not in regenerated:
                    failures.append(f"out/{p.name}: committed but not regenerated "
                                    f"by the lane (orphaned artifact)")

    if failures:
        print("LANE DRIFT (inputs changed or artifacts not regenerated):")
        for f in failures:
            print(f"  {f}")
        sys.exit(1)
    print("CROSS-TOOL LANE OK (report-only; pins verified, artifacts reproducible)")


if __name__ == "__main__":
    main()
