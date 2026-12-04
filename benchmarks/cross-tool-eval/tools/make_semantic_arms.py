#!/usr/bin/env python3
"""Generate zvec semantic-lane (category c) arm files from existing truths.

The category-(c) queries are the existing adjudicated semantic suite in
benchmarks/quality-lanes/fixtures/<fx>/truth.json. Each query runs in
hybrid mode; the query text is taken verbatim. ast-grep cannot express
natural-language queries — the semantic lane is a zvec-only lane with
ast-grep lane gaps, per the standard.
"""

import argparse
import json
from pathlib import Path


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--fixture-root", required=True)
    ap.add_argument("--zvec-arm", required=True,
                    help="existing cross-tool zvec arm file (pins copied)")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    fixture_root = Path(args.fixture_root).resolve()
    base_all = json.loads(Path(args.zvec_arm).read_text())
    fixture_id = json.loads((fixture_root / "manifest.json").read_text())["fixture_id"]
    fx_section = base_all["fixtures"][fixture_id]
    base = {k: v for k, v in base_all.items() if k != "fixtures"}
    base.update(fx_section)
    truth = json.loads((fixture_root / "truth.json").read_text())

    expressions = []
    for q in truth["queries"]:
        expressions.append({
            "query_id": q["id"],
            "expressible": True,
            "mode": "hybrid",
            "query": q["query"],
        })

    arm = {
        "schema_version": 1,
        "arm": "zvec-grep",
        "fixture_id": base["fixture_id"],
        "description": ("zvec-grep semantic-lane (category c) expressions, "
                        "generated from the existing adjudicated truth.json. "
                        "ast-grep cannot express these natural-language "
                        "queries: the semantic lane is zvec-only with "
                        "ast-grep lane gaps."),
        "set_comparison_limit": base["set_comparison_limit"],
        "zg_sha256": base["zg_sha256"],
        "zg_commit": base["zg_commit"],
        "model_configs": base["model_configs"],
        "expressions": expressions,
    }
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(arm, indent=2, ensure_ascii=False) + "\n")
    print(f"wrote {args.out}: {len(expressions)} semantic queries")


if __name__ == "__main__":
    main()
