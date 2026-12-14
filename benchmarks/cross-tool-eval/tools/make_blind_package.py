#!/usr/bin/env python3
"""Generate a blind adjudication package for one fixture.

Extracts query texts (id, category, intent, query) and the manifest unit
list WITHOUT any draft judgments — the grader never sees the labels.
The grader reads the fixture sources directly and grades every unit for
every query from source alone.
"""

import argparse
import json
from pathlib import Path


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--fixture-root", required=True)
    ap.add_argument("--truth", required=True,
                    help="draft truth file (queries extracted, judgments stripped)")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    fixture_root = Path(args.fixture_root).resolve()
    manifest = json.loads((fixture_root / "manifest.json").read_text())
    truth = json.loads(Path(args.truth).read_text())

    queries = [{
        "id": q["id"],
        "category": q["category"],
        "category_label": q["category_label"],
        "intent": q["intent"],
        "query": q["query"],
    } for q in truth["queries"]]

    package = {
        "fixture_id": manifest["fixture_id"],
        "language": manifest.get("language"),
        "source_root": str(fixture_root),
        "grading_scale": {
            "0": "not relevant to the query",
            "1": "marginally related (incidental text occurrence, qualifier-only reference, or adjacent concept)",
            "2": "relevant (defines or exercises the queried concept; same-file defining usage)",
            "3": "core answer (the declaration, sole site, or primary implementation of the queried behavior)",
        },
        "queries": queries,
        "units": manifest["units"],
        "output_format": {
            "fixture_id": "<fixture id>",
            "grader": "<grader name>",
            "grades": {
                "<query_id>": [
                    {"unit_id": "<unit id>", "grade": 0, "rationale": "..."}
                ]
            },
            "note": "Grade EVERY unit for EVERY query from source alone. Rationale is required for every grade >= 1. Units outside the query's concern get grade 0 with an empty rationale.",
        },
    }
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(package, indent=2) + "\n")
    print(f"wrote {args.out}: {len(queries)} queries, {len(manifest['units'])} units")


if __name__ == "__main__":
    main()
