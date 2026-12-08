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


# --------------------------------------------------------------------------
# CI drift scope
#
# The committed out/ baselines are reference-platform (macos-arm64)
# artifacts. CI runners re-embed every collection, and cross-platform
# inference differences make some fields unstable there. Measured
# ubuntu-vs-reference in PR #121 (best-per-language) and re-observed on
# default/model2vec in issue #134 (flaky since 2026-12-06: the same
# commit failed, then passed an identical re-run): per-query rank
# metrics of every re-embedded zvec model config (single-query MRR
# flips up to 0.875, default-arm 0.3333 vs 0.5 in #134), per-fixture
# summary deltas up to 0.175 (default-arm 0.0208 in #134), rollup up
# to 0.027, and candidate order everywhere (near-tie permutations with
# identical rounded metrics). Per-query set metrics (±0.01) and
# routing counts (±1) of re-embedded rows tolerate the same
# mechanism's smaller moves. Everything else — ast-grep rows,
# rg-mode (text/regex) zvec rows, which are ripgrep-derived and
# deterministic, non-metric sections — measured byte-identical
# cross-platform and is compared byte-exact.
#
# The instability is a property of cross-platform (and run-to-run, per
# #134's identical-input re-run flip) re-embedding, not of one model
# config: the #121 best-per-language classification eroded when the
# default arm (and smaller model2vec deltas) started drifting too.
#
# Consequence, stated plainly: per-query rank metrics and candidate
# order of every zvec model config have NO CI gate; the local
# reference-scope run (the default, byte-exact) is the only gate for
# them.
#
# Unclassified fields are compared byte-exact and reported — a
# difference is a drift failure, never a silent skip.
# --------------------------------------------------------------------------

RANK_METRICS = ("p@10", "r@10", "mrr", "ndcg@10")
CI_TOL_QUERY_SET = 0.01      # per-query set_precision/set_recall (observed max 0.004)
CI_TOL_QUERY_COUNT = 1       # per-query match/unmatched/raw_match_count (observed max 1)
CI_TOL_FIXTURE_SUMMARY = 0.2  # per-fixture summary metrics (observed max 0.175)
CI_TOL_ROLLUP = 0.05          # rollup metrics (observed max 0.027)


def _num(a, b):
    # bool is an int subclass; a bool must never pass a numeric
    # tolerance (True vs 2 would otherwise clear the ±1 count rule)
    return (not isinstance(a, bool) and not isinstance(b, bool)
            and isinstance(a, (int, float)) and isinstance(b, (int, float)))


def _ci_zvec_row_diffs(path, a, b, rg_mode):
    """Rules 2-3: per-query zvec rows.

    rg_mode rows (text/regex queries: rank metrics null by
    construction in score.py) are ripgrep-derived and deterministic —
    compared fully byte-exact, scan order included. Re-embedded
    (hybrid/semantic) rows get the documented re-embedding-instability
    rules. The discriminator is fail-closed: any future row shape that
    loses the rank-metric floats is classified rg-mode and compared
    byte-exact, never silently toleranced."""
    for k in sorted(set(a) | set(b)):
        here = f"{path}/{k}"
        if k not in a or k not in b:
            yield f"{here}: present on only one side"
        elif rg_mode:
            # deterministic ripgrep-derived row: nothing toleranced
            if a[k] != b[k]:
                yield f"{here}: {a[k]!r} vs {b[k]!r}"
        elif k == "ranked_units":
            continue  # candidate order is a same-platform signal (reference scope gates it)
        elif k in RANK_METRICS:
            continue  # documented: no CI gate for re-embedding rank metrics
        elif k in ("set_precision", "set_recall"):
            # equal values (including None==None for empty graded
            # sets) pass; a null-vs-numeric or beyond-tolerance
            # difference fails
            if a[k] != b[k] and not (
                    _num(a[k], b[k]) and abs(a[k] - b[k]) <= CI_TOL_QUERY_SET):
                yield f"{here}: {a[k]!r} vs {b[k]!r} (tolerance {CI_TOL_QUERY_SET})"
        elif k in ("match_count", "unmatched_count", "raw_match_count"):
            # routing counts: a near-tie flip moves one unit between
            # ranked and unmatched (same re-embedding mechanism as the
            # measured match_count drift; unmatched_count itself was
            # byte-stable in the #121 measurements, but #134 showed
            # classifications age — classify by mechanism, not by
            # which field happened to move first). raw_match_count is
            # the pre-collapse candidate count of the same
            # re-embedding output (score.py copies it from the
            # collector entry), so a threshold-boundary candidate
            # appearing cross-platform moves it by 1 too.
            if a[k] != b[k] and not (
                    _num(a[k], b[k]) and abs(a[k] - b[k]) <= CI_TOL_QUERY_COUNT):
                yield f"{here}: {a[k]!r} vs {b[k]!r} (tolerance {CI_TOL_QUERY_COUNT})"
        elif a[k] != b[k]:
            yield f"{here}: {a[k]!r} vs {b[k]!r}"


# metric names the aggregate tolerances were measured for; any other
# key in a summary/rollup cell is unclassified and compared byte-exact
AGGREGATE_TOLERATED_METRICS = RANK_METRICS + ("set_precision", "set_recall")


def _ci_metric_dict_diffs(path, a, b, tol):
    """A summary/rollup metric cell dict; tolerance applies only to
    the classified metrics (every model config, per the CI scope note
    above) — unclassified keys are compared byte-exact, so a future
    cell field can never silently inherit a tolerance."""
    for k in sorted(set(a) | set(b)):
        here = f"{path}/{k}"
        if k not in a or k not in b:
            yield f"{here}: present on only one side"
        elif a[k] == b[k]:
            continue
        elif (k in AGGREGATE_TOLERATED_METRICS and _num(a[k], b[k])
              and abs(a[k] - b[k]) <= tol):
            continue
        else:
            yield f"{here}: {a[k]!r} vs {b[k]!r} (tolerance {tol})"


def _ci_score_diffs(a, b):
    """Rules 1-5, 7 for score-report.json (already strip_volatile'd)."""
    for fx in sorted(set(a.get("fixtures", {})) | set(b.get("fixtures", {}))):
        if fx not in a.get("fixtures", {}) or fx not in b.get("fixtures", {}):
            yield f"fixtures/{fx}: present on only one side"
            continue
        fa, fb = a["fixtures"][fx], b["fixtures"][fx]
        for section in sorted(set(fa) | set(fb)):
            if section not in fa or section not in fb:
                yield f"fixtures/{fx}/{section}: present on only one side"
                continue
            sa, sb = fa[section], fb[section]
            if section == "rows":
                for cat in sorted(set(sa) | set(sb)):
                    if cat not in sa or cat not in sb or len(sa[cat]) != len(sb[cat]):
                        yield f"fixtures/{fx}/rows/{cat}: shape mismatch"
                        continue
                    for i, (ra, rb) in enumerate(zip(sa[cat], sb[cat])):
                        base = f"fixtures/{fx}/rows/{cat}[{i}]"
                        # row meta + ast_grep: byte-exact; "zvec" is handled
                        # by the per-config rules below
                        for k in sorted(set(ra) | set(rb)):
                            if k == "zvec":
                                continue
                            if k not in ra or k not in rb:
                                yield f"{base}/{k}: present on only one side"
                            elif ra[k] != rb[k]:
                                yield f"{base}/{k}: {ra[k]!r} vs {rb[k]!r}"
                        za = ra.get("zvec", {})
                        zb = rb.get("zvec", {})
                        for cfg in sorted(set(za) | set(zb)):
                            if cfg not in za or cfg not in zb:
                                yield f"{base}/zvec/{cfg}: present on only one side"
                            else:
                                # rg-mode rows (text/regex queries) carry
                                # null rank metrics by construction in
                                # score.py; hybrid/semantic rows carry
                                # floats. Either side null => rg_mode,
                                # so the byte-exact branch wins ties.
                                rg_mode = (za[cfg].get("mrr") is None
                                           or zb[cfg].get("mrr") is None)
                                yield from _ci_zvec_row_diffs(
                                    f"{base}/zvec/{cfg}", za[cfg], zb[cfg],
                                    rg_mode)
            elif section == "summary":
                for cat in sorted(set(sa) | set(sb)):
                    if cat not in sa or cat not in sb:
                        yield f"fixtures/{fx}/summary/{cat}: present on only one side"
                        continue
                    for tool in sorted(set(sa[cat]) | set(sb[cat])):
                        if tool not in sa[cat] or tool not in sb[cat]:
                            yield f"fixtures/{fx}/summary/{cat}/{tool}: present on only one side"
                            continue
                        ta, tb = sa[cat][tool], sb[cat][tool]
                        if tool == "zvec":
                            for cfg in sorted(set(ta) | set(tb)):
                                if cfg not in ta or cfg not in tb:
                                    yield f"fixtures/{fx}/summary/{cat}/zvec/{cfg}: present on only one side"
                                else:
                                    yield from _ci_metric_dict_diffs(
                                        f"fixtures/{fx}/summary/{cat}/zvec/{cfg}",
                                        ta[cfg], tb[cfg], CI_TOL_FIXTURE_SUMMARY)
                        elif ta != tb:
                            yield f"fixtures/{fx}/summary/{cat}/{tool}: {ta!r} vs {tb!r}"
            else:
                # lane_gaps, adjudication, row meta catch-alls: byte-exact
                if sa != sb:
                    yield f"fixtures/{fx}/{section}: differs"
    ra, rb = a.get("rollup", {}), b.get("rollup", {})
    for cat in sorted(set(ra) | set(rb)):
        if cat not in ra or cat not in rb:
            yield f"rollup/{cat}: present on only one side"
            continue
        for tool in sorted(set(ra[cat]) | set(rb[cat])):
            if tool not in ra[cat] or tool not in rb[cat]:
                yield f"rollup/{cat}/{tool}: present on only one side"
                continue
            ta, tb = ra[cat][tool], rb[cat][tool]
            if tool == "zvec":
                for cfg in sorted(set(ta) | set(tb)):
                    if cfg not in ta or cfg not in tb:
                        yield f"rollup/{cat}/zvec/{cfg}: present on only one side"
                    else:
                        yield from _ci_metric_dict_diffs(
                            f"rollup/{cat}/zvec/{cfg}", ta[cfg], tb[cfg], CI_TOL_ROLLUP)
            elif ta != tb:
                yield f"rollup/{cat}/{tool}: {ta!r} vs {tb!r}"


def _ci_pools_diffs(a, b):
    """Rule 6 for pools.json: ast-grep arms byte-exact; zvec-derived
    pool membership excluded (re-embedding-dependent cross-platform)."""
    for fx in sorted(set(a) | set(b)):
        if fx not in a or fx not in b:
            yield f"fixtures/{fx}: present on only one side"
            continue
        fa, fb = a[fx], b[fx]
        for k in sorted(set(fa) | set(fb)):
            if k == "queries":
                qa, qb = fa.get("queries", {}), fb.get("queries", {})
                for qid in sorted(set(qa) | set(qb)):
                    if qid not in qa or qid not in qb:
                        yield f"{fx}/queries/{qid}: present on only one side"
                        continue
                    # every per-query key outside the excluded set is
                    # compared byte-exact — future merge_pool additions
                    # fail closed, never silently skip
                    excluded = {"arms", "pool", "pool_size",
                                "candidate_pool_complete"}
                    for qk in sorted(set(qa[qid]) | set(qb[qid])):
                        if qk in excluded:
                            continue
                        if qk not in qa[qid] or qk not in qb[qid]:
                            yield f"{fx}/queries/{qid}/{qk}: present on only one side"
                        elif qa[qid][qk] != qb[qid][qk]:
                            yield f"{fx}/queries/{qid}/{qk}: differs"
                    ha, hb = qa[qid].get("arms", {}), qb[qid].get("arms", {})
                    for arm in sorted(set(ha) | set(hb)):
                        if arm not in ha or arm not in hb:
                            yield f"{fx}/queries/{qid}/arms/{arm}: present on only one side"
                        elif arm == "ast-grep":
                            if ha[arm] != hb[arm]:
                                yield f"{fx}/queries/{qid}/arms/ast-grep: differs"
                        # zvec arms: structural presence only (membership +
                        # order are re-embedding-dependent cross-platform;
                        # the score-report set metrics gate the collapses)
            elif fa.get(k) != fb.get(k):
                yield f"{fx}/{k}: differs"


def ci_drift_check(path: Path, committed_root: Path, failures: list):
    if not is_baseline(path.name):
        return
    committed = committed_root / "out" / path.name
    if not committed.exists():
        failures.append(f"out/{path.name}: baseline missing from the committed tree")
        return
    a = strip_volatile(json.loads(committed.read_text()))
    b = strip_volatile(json.loads(path.read_text()))
    if path.name == "pools.json":
        diffs = _ci_pools_diffs(a, b)
    else:
        diffs = _ci_score_diffs(a, b)
    for d in diffs:
        failures.append(f"out/{path.name}: {d}")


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
    ap.add_argument("--drift-scope", choices=["reference", "ci"], default="reference",
                    help="drift comparison scope: 'reference' (default) is the "
                         "byte-exact same-platform regeneration gate; 'ci' "
                         "compares cross-platform-stable fields byte-exact "
                         "and applies measured tolerances only where "
                         "cross-platform re-embedding instability is "
                         "documented (per-query rank metrics and candidate "
                         "order of every zvec model config). Unclassified "
                         "fields stay byte-exact — differences fail, never "
                         "skip")
    args = ap.parse_args()

    # 0. refuse a self-comparing drift check before any work (and
    # before the pin check, so a stale pin cannot mask the refusal)
    if args.out_dir and Path(args.out_dir).resolve() == (EVAL / "out").resolve():
        sys.exit("--out-dir must not be the committed out/ baseline "
                 "directory (the drift check would compare each "
                 "file against itself)")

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
        # Scope: 'reference' (default) is the byte-exact same-platform
        # gate; 'ci' applies the cross-platform rule table above.
        if not args.skip_drift:
            checker = ci_drift_check if args.drift_scope == "ci" else drift_check
            regenerated = {p.name for p in out_dir.glob("*.json")}
            for p in sorted(out_dir.glob("*.json")):
                checker(p, EVAL, failures)
            for p in sorted((EVAL / "out").glob("*.json")):
                if is_baseline(p.name) and p.name not in regenerated:
                    failures.append(f"out/{p.name}: baseline committed but not "
                                    f"regenerated by the lane (orphaned)")

    if failures:
        print("LANE DRIFT (inputs changed or artifacts not regenerated):")
        for f in failures:
            print(f"  {f}")
        sys.exit(1)
    scope_note = ("cross-platform scope" if args.drift_scope == "ci"
                  else "reference scope (byte-exact)")
    print(f"CROSS-TOOL LANE OK (report-only; pins verified, {scope_note})")


if __name__ == "__main__":
    main()
