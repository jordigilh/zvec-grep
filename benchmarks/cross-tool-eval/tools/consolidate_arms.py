#!/usr/bin/env python3
"""Consolidate per-fixture arm files into two combined arm files.

Usage (one-time migration, run from benchmarks/cross-tool-eval):
  python3 tools/consolidate_arms.py

Produces arms/astgrep.json and arms/zvec.json, each with shared pins at
the top level and per-fixture sections (language, expressions, limits).
The per-fixture files are then removed; the collectors load the combined
files with --fixture selecting the section.
"""

import json
import sys
from pathlib import Path

EVAL = Path(__file__).resolve().parent.parent

ASTGREP_SHARED = ["schema_version", "arm", "language", "description",
                  "ast_grep_version", "ast_grep_sha256", "ast_grep_source",
                  "ast_grep_release"]
ZVEC_SHARED = ["schema_version", "arm", "description",
               "zg_sha256", "zg_commit", "zg_sha256_platform", "zg_pin_policy"]


def main():
    astgrep = {"schema_version": 1, "arm": "ast-grep",
               "description": "ast-grep idiom expressions per fixture (combined)"}
    zvec = {"schema_version": 1, "arm": "zvec-grep",
            "description": "zvec-grep idiom expressions per fixture (combined)"}
    ast_fixtures, zvec_fixtures = {}, {}

    for p in sorted((EVAL / "arms").glob("astgrep-*-v1.json")):
        d = json.loads(p.read_text())
        fx = d["fixture_id"]
        # language is per-fixture; everything else in ASTGREP_SHARED is shared
        ast_fixtures.setdefault(fx, {})["language"] = d["language"]
        for k in ASTGREP_SHARED:
            if k in d and k not in ("schema_version", "arm", "language", "description"):
                cur = astgrep.get(k)
                if cur is not None and cur != d[k]:
                    sys.exit(f"shared key {k} differs across astgrep arms")
                astgrep[k] = d[k]
        ast_fixtures[fx]["expressions"] = d["expressions"]

    for p in sorted((EVAL / "arms").glob("zvec-*-v1.json")):
        d = json.loads(p.read_text())
        fx = d["fixture_id"]
        for k in ZVEC_SHARED:
            if k in d and k not in ("schema_version", "arm", "description",
                                    "set_comparison_limit"):
                cur = zvec.get(k)
                if cur is not None and cur != d[k]:
                    sys.exit(f"shared key {k} differs across zvec arms: {p.name}")
                zvec[k] = d[k]
        zvec_fixtures.setdefault(fx, {})["set_comparison_limit"] = d["set_comparison_limit"]
        zvec_fixtures[fx]["model_configs"] = d["model_configs"]
        zvec_fixtures[fx]["expressions"] = d["expressions"]

    astgrep["fixtures"] = ast_fixtures
    zvec["fixtures"] = zvec_fixtures
    (EVAL / "arms" / "astgrep.json").write_text(
        json.dumps(astgrep, indent=2, ensure_ascii=False) + "\n")
    (EVAL / "arms" / "zvec.json").write_text(
        json.dumps(zvec, indent=2, ensure_ascii=False) + "\n")
    print(f"astgrep: {len(ast_fixtures)} fixtures | zvec: {len(zvec_fixtures)} fixtures")


if __name__ == "__main__":
    main()
