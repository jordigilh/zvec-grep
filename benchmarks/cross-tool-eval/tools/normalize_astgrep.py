#!/usr/bin/env python3
"""ast-grep match output -> manifest unit IDs (cross-tool evaluation standard).

Two passes with the SAME pinned ast-grep binary, so normalization is exactly
as reproducible as the arm itself:

  1. Declaration indexing: run ast-grep declaration patterns (func methods,
     plain funcs, type declarations) over the fixture sources and record each
     declaration's span. A declaration maps to a manifest unit via
     path + symbol (receiver-qualified for methods).
  2. Match mapping: for each raw query match (path + span), assign the unit
     whose declaration span CONTAINS the match span. Tie/partial-overlap
     policy: innermost (smallest) containing declaration wins; matches that
     overlap no declaration are counted and reported, never silently dropped
     (the run_qeval.py contract).

Output JSON on stdout:
  { units_indexed, matches_total, matches_mapped, unmatched: [...],
    unit_hits: {unit_id: {match_count, query_ids: [...]}} }
The unit-level set (dedup many-matches-to-one-unit) is unit_hits; pre-dedup
match counts are reported per unit alongside.
"""

import argparse
import json
import subprocess
import sys
from pathlib import Path

# Declaration patterns per Go construct. Order matters only for determinism;
# innermost-containment resolves overlaps.
DECL_PATTERNS = [
    ("method", "func ($RECV $RECVTYPE) $NAME($$$ARGS) $$$REST"),  # methods (value or pointer receiver matched via RECVTYPE including '*')
    ("func", "func $NAME($$$ARGS) $$$REST"),
    ("type", "type $NAME $$$REST"),
]


def run_astgrep(binary, root, pattern, lang):
    """Run `ast-grep run` with --json and return parsed matches."""
    proc = subprocess.run(
        [binary, "run", "--json", "--pattern", pattern, "--lang", lang, str(root)],
        capture_output=True, text=True,
    )
    if proc.returncode != 0:
        sys.exit(f"ast-grep failed (pattern {pattern!r}): {proc.stderr}")
    return json.loads(proc.stdout)


def run_astgrep_rule(binary, root, rule_yaml):
    """Run `ast-grep scan --inline-rules` with --json and return parsed matches.

    The rule YAML carries its own `language:`; the root is scanned as given.
    """
    proc = subprocess.run(
        [binary, "scan", "--json", "--inline-rules", rule_yaml, str(root)],
        capture_output=True, text=True,
    )
    if proc.returncode != 0:
        sys.exit(f"ast-grep failed (rule): {proc.stderr}")
    return json.loads(proc.stdout)


def span_of(match):
    r = match["range"]["byteOffset"]
    return (r["start"], r["end"])


def name_node(match, var):
    return match.get("metaVariables", {}).get("single", {}).get(var)


def symbol_for(kind, match):
    name = name_node(match, "NAME")
    if name is None:
        return None
    if kind == "method":
        recv = name_node(match, "RECVTYPE")
        if recv is None:
            return None
        return f"{recv['text'].lstrip('*')}.{name['text']}"
    return name["text"]


def build_unit_index(binary, root, manifest, lang):
    """Map (path, span) -> unit_id for every manifest unit found."""
    units_by_path = {}
    for unit in manifest["units"]:
        units_by_path.setdefault(unit["path"], {})[unit["symbol"]] = unit["unit_id"]

    index = []  # list of (path, start, end, unit_id)
    missing = []
    for kind, pattern in DECL_PATTERNS:
        for match in run_astgrep(binary, root, pattern, lang):
            path = str(Path(match["file"]).relative_to(root))
            symbol = symbol_for(kind, match)
            if symbol is None:
                continue
            unit_id = units_by_path.get(path, {}).get(symbol)
            if unit_id is None:
                # not a manifest unit (e.g., nested type); not an error
                continue
            start, end = span_of(match)
            index.append((path, start, end, unit_id))
    # resolve manifest units never indexed
    indexed_ids = {u for _, _, _, u in index}
    for unit in manifest["units"]:
        if unit["unit_id"] not in indexed_ids:
            missing.append(unit["unit_id"])
    return index, missing


def map_match(index_for_path, start, end):
    """Innermost containing declaration, or None."""
    best = None
    for (dstart, dend, unit_id) in index_for_path:
        if dstart <= start and end <= dend:
            if best is None or (dend - dstart) < (best[1] - best[0]):
                best = (dstart, dend, unit_id)
    return best[2] if best else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--ast-grep", default="ast-grep", help="pinned ast-grep binary")
    ap.add_argument("--fixture-root", required=True, help="directory with the fixture sources")
    ap.add_argument("--manifest", required=True)
    ap.add_argument("--matches", required=True, help="JSON file of raw ast-grep query matches (list)")
    ap.add_argument("--lang", default="go")
    args = ap.parse_args()

    root = Path(args.fixture_root).resolve()
    manifest = json.loads(Path(args.manifest).read_text())
    raw_matches = json.loads(Path(args.matches).read_text())

    index, missing_units = build_unit_index(args.ast_grep, root, manifest, args.lang)
    by_path = {}
    for (path, start, end, unit_id) in index:
        by_path.setdefault(path, []).append((start, end, unit_id))

    unit_hits = {}
    unmatched = []
    for m in raw_matches:
        f = Path(m["file"])
        if not f.is_absolute():
            f = Path.cwd() / f
        try:
            path = str(f.resolve().relative_to(root))
        except ValueError:
            sys.exit(f"match file {m['file']!r} resolves outside fixture root {root}; "
                     "was the matches file produced against this fixture?")
        start, end = span_of(m)
        unit_id = map_match(by_path.get(path, []), start, end)
        if unit_id is None:
            unmatched.append({"file": path, "start": start, "end": end, "text": m.get("text", "")[:120]})
            continue
        entry = unit_hits.setdefault(unit_id, {"match_count": 0, "query_ids": []})
        entry["match_count"] += 1
        qid = m.get("query_id", "<unknown>")
        if qid not in entry["query_ids"]:
            entry["query_ids"].append(qid)

    out = {
        "units_indexed": len({u for _, _, _, u in index}),
        "manifest_units_unindexed": missing_units,
        "matches_total": len(raw_matches),
        "matches_mapped": len(raw_matches) - len(unmatched),
        "unmatched": unmatched,
        "unit_hits": unit_hits,
    }
    json.dump(out, sys.stdout, indent=2)
    print()


if __name__ == "__main__":
    main()
