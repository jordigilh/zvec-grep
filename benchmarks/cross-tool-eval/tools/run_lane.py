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
    # fail-closed pin checks, excluded from the drift comparison.
    # drop_failed: a failed drop exits the run before any artifact is
    # committed (collect_zvec exits 1), so committed artifacts always
    # carry null — excluded for shape stability, not pin coverage.
    "host", "zg_sha256", "ast_grep_sha256", "zg_pin_mode", "drop_failed",
}


def strip_volatile(obj):
    """Normalize the top-level provenance block only.

    Volatile keys are excluded solely inside a dict named `provenance`;
    identically-named keys elsewhere (query ids, unit fields) keep their
    value so drift coverage is never silently narrowed.
    """
    if isinstance(obj, dict):
        return {k: ({vk: ("<<excluded>>" if vk in VOLATILE_PROVENANCE_KEYS else vv)
                     for vk, vv in v.items()}
                    if (k == "provenance" and isinstance(v, dict))
                    else strip_volatile(v))
                for k, v in obj.items()}
    if isinstance(obj, list):
        return [strip_volatile(x) for x in obj]
    return obj


# committed out/ files are the drift baselines; candidate intermediates
# are intentionally uncommitted (regenerated every run, gate coverage via
# pools + score-report, into which every candidate change propagates)
DRIFT_BASELINES = {"pools.json", "score-report.json"}


def is_baseline(name: str) -> bool:
    from fnmatch import fnmatch
    return any(fnmatch(name, p) for p in DRIFT_BASELINES)


def drift_check(path: Path, committed_root: Path, failures: list):
    if not is_baseline(path.name):
        return  # intermediate artifact, not a committed baseline
    committed = committed_root / "out" / path.name
    if not committed.exists():
        failures.append(f"out/{path.name}: baseline missing from the committed tree")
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
    ap.add_argument("--fixtures", nargs="+", default=ALL)
    ap.add_argument("--frozen", action="store_true",
                    help="pull the OCI index artifacts instead of building; "
                         "query-path-only evaluation (ingestion is covered by "
                         "the rebuild lane). Requires oras on PATH.")
    ap.add_argument("--score-out",
                    help="persistent copy of the score report (CI uploads this)")
    ap.add_argument("--out-dir",
                    help="persistent output directory for the regenerated "
                         "artifacts (default: tempdir, discarded after the "
                         "drift check). Used to refresh the committed out/ "
                         "baselines in a reviewed change: run with --out-dir, "
                         "copy pools.json + score-report.json into out/, run "
                         "prettier --write on them (the quality job's "
                         "format:check covers them), then re-run without it "
                         "to confirm the lane is green")
    ap.add_argument("--skip-drift", action="store_true",
                    help="skip the drift comparison; regenerated artifacts "
                         "are still discarded (outputs go to a tempdir)")
    args = ap.parse_args()

    # 1. input pins
    run([sys.executable, str(EVAL / "tools" / "pin_cross_tool.py")])

    # collectors change cwd; arm binaries must be absolute
    ast_grep = str(Path(args.ast_grep).resolve())
    zg = str(Path(args.zg).resolve())
    model_cache = str(Path(args.model_cache).expanduser().resolve())
    failures = []

    with tempfile.TemporaryDirectory(prefix="cross-tool-lane-") as tmp:
        if args.out_dir:
            out_dir = Path(args.out_dir).resolve()
            if out_dir == (EVAL / "out").resolve():
                sys.exit("--out-dir must not be the committed out/ baseline "
                         "directory (the drift check would compare each "
                         "file against itself)")
        else:
            out_dir = Path(tmp) / "out"
        out_dir.mkdir(parents=True, exist_ok=True)
        frozen_dir = Path(tmp) / "frozen"
        for fx in args.fixtures:
            fix = FIXTURES / fx
            run([sys.executable, str(EVAL / "tools" / "collect_astgrep.py"),
                 "--ast-grep", ast_grep, "--fixture-root", str(fix),
                 "--manifest", str(fix / "manifest.json"),
                 "--arms", str(EVAL / "arms" / "astgrep.json"),
                 "--out", str(out_dir / f"astgrep-candidates-{fx}.json")])
            for cfg in ("default", "model2vec", "best-per-language"):
                frozen_root = None
                if args.frozen:
                    frozen_root = frozen_dir / f"{fx}-{cfg}"
                    # sources must sit next to the pulled .zvec-grep
                    run([sys.executable, str(EVAL / "tools" / "oci_indexes.py"),
                         "pull", "--fixtures", fx, "--configs", cfg,
                         "--dest", str(frozen_dir)])
                    run([sys.executable, "-c",
                         f"import sys; sys.path.insert(0, {str(EVAL / 'tools')!r}); "
                         f"from collect_zvec import copy_sources; "
                         f"import json; from pathlib import Path; "
                         f"m = json.loads(Path({str(fix / 'manifest.json')!r}).read_text()); "
                         f"copy_sources(Path({str(fix)!r}), m, Path({str(frozen_root)!r}))"])
                # semantic arm files are generated per-run (derived from
                # the quality-lanes truths); only cross arms are committed
                semantic_arms = Path(tmp) / "arms" / f"zvec-{fx}-semantic.json"
                semantic_arms.parent.mkdir(parents=True, exist_ok=True)
                run([sys.executable, str(EVAL / "tools" / "make_semantic_arms.py"),
                     "--fixture-root", str(fix),
                     "--zvec-arm", str(EVAL / "arms" / "zvec.json"),
                     "--out", str(semantic_arms)])
                for lane, arms, truth in (
                    ("cross", EVAL / "arms" / "zvec.json",
                     EVAL / f"fixtures/{fx}/truth-cross-tool-v1.json"),
                    ("semantic", semantic_arms, fix / "truth.json")):
                    name = (f"zvec-candidates-{fx}-{cfg}.json" if lane == "cross"
                            else f"zvec-semantic-{fx}-{cfg}.json")
                    run([sys.executable, str(EVAL / "tools" / "collect_zvec.py"),
                         "--zg", zg, "--ast-grep", ast_grep,
                         "--fixture-root", str(fix),
                         "--manifest", str(fix / "manifest.json"),
                         "--arms", str(arms), "--truth", str(truth),
                         "--model-cache", model_cache,
                         *(["--frozen-root", str(frozen_root)] if frozen_root else []),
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

        # score.py reads fixtures/ and out/ relative to --eval-root; the
        # regenerated candidates live in this tempdir, so link fixtures in
        # and score from here
        if not (Path(tmp) / "fixtures").exists():
            (Path(tmp) / "fixtures").symlink_to(EVAL / "fixtures")
        if args.out_dir and not (Path(tmp) / "out").exists():
            # score.py resolves {eval-root}/out — with a persistent
            # --out-dir, link it so scoring reads the real outputs
            (Path(tmp) / "out").symlink_to(out_dir)
        # combine per-fixture pools into the single committed baseline
        pools_combined = {}
        for fx in args.fixtures:
            pools_combined[fx] = json.loads(
                (out_dir / f"pool-{fx}.json").read_text())
        (out_dir / "pools.json").write_text(
            json.dumps(pools_combined, indent=2) + "\n")
        for fx in args.fixtures:
            (out_dir / f"pool-{fx}.json").unlink()
        run([sys.executable, str(EVAL / "tools" / "score.py"),
             "--fixtures", *args.fixtures,
             "--eval-root", str(tmp), "--lanes-root", str(EVAL.parent / "quality-lanes"),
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
                if is_baseline(p.name) and p.name not in regenerated:
                    failures.append(f"out/{p.name}: baseline committed but not "
                                    f"regenerated by the lane (orphaned)")

    if failures:
        print("LANE DRIFT (inputs changed or artifacts not regenerated):")
        for f in failures:
            print(f"  {f}")
        sys.exit(1)
    print("CROSS-TOOL LANE OK (report-only; pins verified, artifacts reproducible)")


if __name__ == "__main__":
    main()
