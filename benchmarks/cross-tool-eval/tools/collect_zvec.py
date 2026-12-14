#!/usr/bin/env python3
"""Collect zvec-grep candidate units per query for one fixture.

Mirrors collect_astgrep.py: verifies the arm pin fail-closed (zg binary sha
against the arms file) BEFORE any work, then:

  1. copies the fixture sources (manifest include/exclude) into a temp work
     root and builds the index with the pinned model configuration
     (model + device are part of the arm pin);
  2. runs each query in its arm mode:
       hybrid -> `zg --hybrid <q> --limit <set-comparison limit> --preview full`
                 (output normalized via run_qeval_multilanguage.parse_preview:
                 symbol lines -> manifest unit IDs, span fallback, unmatched
                 counted and reported)
       text   -> `zg --rg -F -- <q>` (exact text, exhaustive)
       regex  -> `zg --rg <q>` (regex, exhaustive)
     rg-route hits are line matches; they map to manifest unit IDs via a
     declaration line-span index built with the pinned ast-grep binary used
     strictly as a structure oracle (documented in provenance; it cannot bias
     ranking, only mapping, and unmapped lines are counted and reported).
  3. writes {provenance, queries} with the same schema as the ast-grep
     collector.

Lane-gap queries (expressible=false) are recorded, never omitted.
"""

import argparse
import contextlib
import hashlib
import json
import re
import shutil
import subprocess
import sys
import tempfile
from fnmatch import fnmatch
from pathlib import Path

QUALITY_LANES = Path(__file__).resolve().parent.parent.parent / "quality-lanes"
sys.path.insert(0, str(QUALITY_LANES))
sys.path.insert(0, str(Path(__file__).parent))
import platform

import run_qeval_multilanguage as qeval  # noqa: E402
import normalize_astgrep  # noqa: E402


def current_platform_tag():
    s = platform.system().lower()
    m = platform.machine().lower()
    return f"{'macos' if s == 'darwin' else s}-{m}"


def verify_zg_pin(arms, zg_arg, source_build=False):
    """Fail-closed arm-pin verification.

    On the arm's reference platform (zg_sha256_platform), the binary sha
    is verified strictly. On other platforms the binary is built from
    source and cargo builds are not byte-reproducible across
    environments, so the sha check cannot apply; instead source_build
    must be explicitly requested (run_lane does so only after verifying
    the repo contains the pinned zg_commit) and the pin mode is recorded
    in provenance. Anything else fails closed.
    """
    which = shutil.which(zg_arg)
    if not which:
        sys.exit(f"zg binary {zg_arg!r} not found on PATH")
    computed = hashlib.sha256(Path(which).resolve().read_bytes()).hexdigest()
    pinned = arms.get("zg_sha256")
    pinned_platform = arms.get("zg_sha256_platform", "macos-arm64")
    here = current_platform_tag()
    if here == pinned_platform:
        if not pinned:
            sys.exit(f"arms file must pin zg_sha256 (fail closed); "
                     f"found binary {which} hashes to {computed}")
        if computed != pinned:
            sys.exit(f"zg binary sha mismatch: arms file pins {pinned}, "
                     f"but {which} hashes to {computed}")
        return computed, "binary-sha"
    # off the reference platform: require the explicit source-build mode
    if not source_build:
        sys.exit(f"zg arm pins {pinned_platform} binary sha; this is {here}. "
                 f"Cross-platform collection requires --zg-source-build "
                 f"(source-commit pin; run_lane verifies zg_commit first).")
    commit = arms.get("zg_commit")
    if not commit:
        sys.exit("source-build mode requires the arm to pin zg_commit")
    # The source pin means: this commit exists in the repo AND the rust/
    # working tree matches it. A PR that changes rust/ must regenerate the
    # artifacts and re-pin in the same reviewed change.
    commit = commit.split()[0]
    repo = Path(__file__).resolve().parent.parent.parent.parent
    exists = subprocess.run(["git", "-C", str(repo), "cat-file", "-e",
                             f"{commit}^{{commit}}"], capture_output=True)
    if exists.returncode != 0:
        sys.exit(f"source-build pin: zg_commit {commit} not found in {repo}")
    diff = subprocess.run(["git", "-C", str(repo), "diff", "--quiet",
                           commit, "--", "rust/"], capture_output=True)
    if diff.returncode != 0:
        sys.exit(f"source-build pin: rust/ differs from the pinned zg_commit "
                 f"{commit}; regenerate the out/ artifacts and re-pin in the "
                 f"same reviewed change")
    untracked = subprocess.run(["git", "-C", str(repo), "status", "--porcelain",
                                "--", "rust/"], capture_output=True, text=True)
    if untracked.stdout.strip():
        sys.exit(f"source-build pin: untracked files under rust/ would be "
                 f"compiled into the measured binary:\n{untracked.stdout.strip()}")
    return computed, "source-build"


def copy_sources(fixture_root: Path, manifest: dict, work_root: Path) -> None:
    include = manifest["source"]["include"]
    exclude = manifest["source"]["exclude"]
    for src in fixture_root.rglob("*"):
        if not src.is_file():
            continue
        rel = str(src.relative_to(fixture_root))
        if not any(fnmatch(rel, pat) for pat in include):
            continue
        if any(fnmatch(rel, pat) for pat in exclude):
            continue
        dst = work_root / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)


def build_line_index(ast_grep, work_root: Path, manifest: dict, lang: str):
    """1-based declaration line spans via the shared normalizer index.

    Manifest spans are used when the manifest carries them (all multilanguage
    fixtures); otherwise ast-grep declaration patterns (Go fixtures).
    ast-grep is then a structure oracle only — it cannot bias ranking.
    """
    index, missing, source = normalize_astgrep.build_unit_index(
        ast_grep, work_root, manifest, lang)
    if missing:
        sys.exit(f"line index incomplete: {len(missing)} manifest units "
                 f"unindexed: {missing[:5]}")
    return index, source


def group_by_path(index):
    by_path = {}
    for (dpath, dstart, dend, unit_id) in index:
        by_path.setdefault(dpath, []).append((dstart, dend, unit_id))
    return by_path


RG_PATH = re.compile(r"^(?P<path>\S+)$")
RG_MATCH = re.compile(r"^\s+(?P<line>\d+):(?P<text>.*)$")


def run_zg(zg, work_root, args_list, direct=True):
    prefix = ["--mode", "direct", "--refresh", "off"] if direct else []
    cmd = [str(zg), *prefix, *args_list]
    proc = subprocess.run(cmd, cwd=work_root, capture_output=True, text=True)
    if proc.returncode != 0:
        sys.exit(f"zg failed ({args_list}): {proc.stderr.strip()[:2000]}")
    return proc.stdout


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
    ap.add_argument("--zg", default="rust/target/release/zg")
    ap.add_argument("--ast-grep", default="ast-grep",
                    help="structure oracle for rg-route line mapping")
    ap.add_argument("--fixture-root", required=True)
    ap.add_argument("--manifest", required=True)
    ap.add_argument("--arms", required=True)
    ap.add_argument("--truth", required=True, help="cross-tool query suite")
    ap.add_argument("--model-config", required=True,
                    help="key into the arms file's model_configs")
    ap.add_argument("--model-cache", default="~/.zvec-grep/models")
    ap.add_argument("--frozen-root",
                    help="use a pre-built index at this root (e.g. pulled from "
                         "the OCI artifacts) instead of building; the root must "
                         "contain the fixture sources and .zvec-grep/")
    ap.add_argument("--zg-source-build", action="store_true",
                    help="cross-platform mode: verify the source pin "
                         "(zg_commit) instead of the reference-platform "
                         "binary sha; run_lane verifies the commit first")
    ap.add_argument("--lang", default="go")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    fixture_root = Path(args.fixture_root).resolve()
    manifest = json.loads(Path(args.manifest).read_text())
    arms = load_arm(args.arms, manifest["fixture_id"])
    truth = json.loads(Path(args.truth).read_text())
    model_cache = Path(args.model_cache).expanduser().resolve()

    # resolve before any subprocess: index/queries/drop run from a temp cwd
    args.zg = str(Path(args.zg).resolve()) if Path(args.zg).exists() else args.zg
    zg_sha, zg_pin_mode = verify_zg_pin(arms, args.zg,
                                        source_build=args.zg_source_build)
    config = arms["model_configs"].get(args.model_config)
    if config is None:
        sys.exit(f"unknown model config {args.model_config!r}; "
                 f"arms file defines: {sorted(arms['model_configs'])}")

    limit = arms["set_comparison_limit"]
    exprs = {e["query_id"]: e for e in arms["expressions"]}

    fixture_id = manifest.get("fixture_id", "fixture")
    drop_failed = None
    frozen = Path(args.frozen_root).resolve() if args.frozen_root else None
    with (tempfile.TemporaryDirectory(prefix="zvec-arm-") if not frozen
          else contextlib.nullcontext(frozen)) as tmp:
        if frozen:
            run_name = f"{fixture_id}-{args.model_config}-frozen"
            work_root = frozen
        else:
            # Run-unique workspace name (tempdir suffix) so concurrent runs and
            # crashed prior runs cannot collide on the registered name.
            run_name = f"{fixture_id}-{args.model_config}-{Path(tmp).name}"
            work_root = (Path(tmp) / run_name).resolve()
            work_root.mkdir()
            copy_sources(fixture_root, manifest, work_root)

        try:
            # Build the index with the pinned model configuration, unless a
            # frozen (pulled) index root was given — then query it as-is.
            idx = None if frozen else subprocess.run(
                [args.zg, "--index", "--name", run_name,
                 "--embedding", config["model"],
                 "--model-cache", str(model_cache), "--device", config["device"],
                 "--mode", "direct"],
                cwd=work_root, capture_output=True, text=True)
            if idx is not None and idx.returncode != 0:
                sys.exit(f"zg index build failed for config {args.model_config!r}: "
                         f"{idx.stderr.strip()[:2000]}")
            line_index, index_source = build_line_index(
                args.ast_grep, work_root, manifest, args.lang)

            out = {}
            for q in truth["queries"]:
                qid = q["id"]
                expr = exprs.get(qid)
                if expr is None:
                    sys.exit(f"query {qid!r} has no zvec arm expression")
                if not expr.get("expressible"):
                    out[qid] = {"units": [], "lane_gap": True,
                                "reason": expr.get("reason", "")}
                    continue
                mode = expr["mode"]
                if mode == "hybrid":
                    stdout = run_zg(args.zg, work_root, [
                        "--hybrid", expr["query"], "--limit", str(limit),
                        "--preview", "full", "--model-cache", str(model_cache),
                        "--device", config["device"]])
                    ranked, unmatched, summary = qeval.parse_preview(
                        stdout, manifest["units"])
                    out[qid] = {
                        "mode": "hybrid",
                        "units": [r["unit_id"] for r in ranked],
                        "match_count": len(ranked),
                        "unmatched_count": len(unmatched),
                        "unmatched": unmatched,
                        "resolved_by": summary,
                    }
                elif mode in ("text", "regex"):
                    rg_args = ["--rg"]
                    if mode == "text":
                        rg_args += ["-F"]
                    rg_args += ["--", expr["query"]]
                    stdout = run_zg(args.zg, work_root, rg_args, direct=False)
                    units, unmatched_lines = [], []
                    seen = set()
                    raw_line_hits = 0
                    by_path = group_by_path(line_index)
                    cur_path = None
                    for line in stdout.splitlines():
                        pm = RG_PATH.match(line)
                        mm = RG_MATCH.match(line)
                        if pm and not line.startswith((" ", "\t")):
                            cur_path = pm["path"]
                            continue
                        if mm and cur_path is not None:
                            raw_line_hits += 1
                            lineno = int(mm["line"])
                            unit_id = normalize_astgrep.map_line(
                                by_path.get(cur_path, []), lineno, lineno)
                            if unit_id is None:
                                unmatched_lines.append(
                                    {"path": cur_path, "line": lineno,
                                     "text": mm["text"][:120]})
                            elif unit_id not in seen:
                                seen.add(unit_id)
                                units.append(unit_id)
                    out[qid] = {
                        "mode": "text" if expr["mode"] == "text" else "regex",
                        "units": units,
                        "match_count": len(seen),
                        "raw_match_count": raw_line_hits,
                        "unmatched_count": len(unmatched_lines),
                        "unmatched": unmatched_lines,
                    }
                else:
                    sys.exit(f"unknown mode {mode!r} for query {qid}")
        finally:
            # Drop runs from the workspace root (cwd identifies it); --name is
            # an indexing option and cannot combine with --drop. A failed
            # drop leaks a registry entry, so it fails the run (after the
            # output is written, with drop_failed recorded in provenance).
            # A frozen (pulled) index is never dropped here.
            drop = None if frozen else subprocess.run(
                [args.zg, "--index", "--drop", "--yes", "--mode", "direct"],
                cwd=work_root, capture_output=True, text=True)
            if drop is not None and drop.returncode != 0:
                drop_failed = drop.stderr.strip()[:500]
                print(f"warning: workspace drop failed for {run_name}: "
                      f"{drop_failed}", file=sys.stderr)
    provenance = {
        "zg_sha256": zg_sha,
        "zg_pin_mode": zg_pin_mode,
        "zg_commit": arms.get("zg_commit"),
        "model_config": args.model_config,
        "model": config["model"],
        "device": config["device"],
        "set_comparison_limit": limit,
        "line_mapping_oracle": "ast-grep declaration index (mapping only)"
        if index_source == "decl-patterns" else "manifest spans",
        "index_source": index_source,
        "drop_failed": drop_failed,
        "host": subprocess.run(["uname", "-sm"], capture_output=True,
                               text=True).stdout.strip(),
    }
    result = {"provenance": provenance, "queries": out}
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(result, indent=2) + "\n")
    print(f"wrote {args.out}: {len(out)} queries")
    if drop_failed:
        sys.exit(1)


if __name__ == "__main__":
    main()
