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
import run_qeval_multilanguage as qeval  # noqa: E402
import normalize_astgrep  # noqa: E402

DECL_PATTERNS = normalize_astgrep.DECL_PATTERNS


def verify_zg_pin(arms, zg_arg):
    which = shutil.which(zg_arg)
    if not which:
        sys.exit(f"zg binary {zg_arg!r} not found on PATH")
    computed = hashlib.sha256(Path(which).resolve().read_bytes()).hexdigest()
    pinned = arms.get("zg_sha256")
    if not pinned:
        sys.exit(f"arms file must pin zg_sha256 (fail closed); "
                 f"found binary {which} hashes to {computed}")
    if computed != pinned:
        sys.exit(f"zg binary sha mismatch: arms file pins {pinned}, "
                 f"but {which} hashes to {computed}")
    return computed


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
    """(path, start_line, end_line, unit_id) for every indexed declaration."""
    units_by_path = {}
    for unit in manifest["units"]:
        units_by_path.setdefault(unit["path"], {})[unit["symbol"]] = unit["unit_id"]
    index = []
    for kind, pattern in DECL_PATTERNS:
        for m in normalize_astgrep.run_astgrep(ast_grep, work_root, pattern, lang):
            path = str(Path(m["file"]).resolve().relative_to(work_root))
            symbol = normalize_astgrep.symbol_for(kind, m)
            if symbol is None:
                continue
            unit_id = units_by_path.get(path, {}).get(symbol)
            if unit_id is None:
                continue
            r = m["range"]
            # ast-grep range lines are 0-based; rg output lines are 1-based.
            index.append((path, r["start"]["line"] + 1, r["end"]["line"] + 1, unit_id))
    return index


def map_line(index, path, line):
    best = None
    for (dpath, dstart, dend, unit_id) in index:
        if dpath == path and dstart <= line <= dend:
            if best is None or (dend - dstart) < (best[2] - best[1]):
                best = (dpath, dstart, dend, unit_id)
    return best[3] if best else None


RG_PATH = re.compile(r"^(?P<path>\S+)$")
RG_MATCH = re.compile(r"^\s+(?P<line>\d+):(?P<text>.*)$")


def run_zg(zg, work_root, args_list, direct=True):
    prefix = ["--mode", "direct", "--refresh", "off"] if direct else []
    cmd = [str(zg), *prefix, *args_list]
    proc = subprocess.run(cmd, cwd=work_root, capture_output=True, text=True)
    if proc.returncode != 0:
        sys.exit(f"zg failed ({args_list}): {proc.stderr.strip()[:2000]}")
    return proc.stdout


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
    ap.add_argument("--lang", default="go")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    fixture_root = Path(args.fixture_root).resolve()
    manifest = json.loads(Path(args.manifest).read_text())
    arms = json.loads(Path(args.arms).read_text())
    truth = json.loads(Path(args.truth).read_text())
    model_cache = Path(args.model_cache).expanduser().resolve()

    zg_sha = verify_zg_pin(arms, args.zg)
    config = arms["model_configs"].get(args.model_config)
    if config is None:
        sys.exit(f"unknown model config {args.model_config!r}; "
                 f"arms file defines: {sorted(arms['model_configs'])}")

    limit = arms["set_comparison_limit"]
    exprs = {e["query_id"]: e for e in arms["expressions"]}

    fixture_id = manifest.get("fixture_id", "fixture")
    drop_failed = None
    with tempfile.TemporaryDirectory(prefix="zvec-arm-") as tmp:
        # Run-unique workspace name (tempdir suffix) so concurrent runs and
        # crashed prior runs cannot collide on the registered name.
        run_name = f"{fixture_id}-{args.model_config}-{Path(tmp).name}"
        work_root = (Path(tmp) / run_name).resolve()
        work_root.mkdir()
        copy_sources(fixture_root, manifest, work_root)

        try:
            # Build the index with the pinned model configuration. The
            # workspace is registered under the run-unique name and dropped
            # afterwards so the registry does not accumulate temp entries.
            idx = subprocess.run(
                [args.zg, "--index", "--name", run_name,
                 "--embedding", config["model"],
                 "--model-cache", str(model_cache), "--device", config["device"],
                 "--mode", "direct"],
                cwd=work_root, capture_output=True, text=True)
            if idx.returncode != 0:
                sys.exit(f"zg index build failed for config {args.model_config!r}: "
                         f"{idx.stderr.strip()[:2000]}")
            line_index = build_line_index(args.ast_grep, work_root, manifest, args.lang)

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
                            unit_id = map_line(line_index, cur_path, lineno)
                            if unit_id is None:
                                unmatched_lines.append(
                                    {"path": cur_path, "line": lineno,
                                     "text": mm["text"][:120]})
                            elif unit_id not in seen:
                                seen.add(unit_id)
                                units.append(unit_id)
                    out[qid] = {
                        "units": sorted(units),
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
            drop = subprocess.run(
                [args.zg, "--index", "--drop", "--yes"],
                cwd=work_root, capture_output=True, text=True)
            if drop.returncode != 0:
                drop_failed = drop.stderr.strip()[:500]
                print(f"warning: workspace drop failed for {run_name}: "
                      f"{drop_failed}", file=sys.stderr)
    provenance = {
        "zg_sha256": zg_sha,
        "zg_commit": arms.get("zg_commit"),
        "model_config": args.model_config,
        "model": config["model"],
        "device": config["device"],
        "set_comparison_limit": limit,
        "line_mapping_oracle": "ast-grep declaration index (mapping only)",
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
