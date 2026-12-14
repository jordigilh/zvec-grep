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
    ("const", "const $NAME = $VALUE"),  # braceless file-level consts
]


def run_astgrep(binary, root, pattern, lang):
    """Run `ast-grep run` with --json and return parsed matches.

    Exit-code semantics in 0.51.3 are inconsistent: a populated root with
    no matches usually exits 0 with [], but some no-match patterns (e.g.
    a const pattern on a fixture with no consts) exit 1 with [] and
    empty stderr; empty or all-unreadable roots also exit 1, sometimes
    with no stderr signal; genuine errors exit 1+ or 2 with an ERROR
    line on stderr. Therefore: the root must exist, rc must be 0 or 1,
    and an ERROR line on stderr fails. The rc-1-with-empty-stderr
    ambiguity (no-match vs nothing-scannable) is a documented
    limitation: in this harness roots are populated fixture trees, the
    decl-pattern index fails closed on unindexed manifest units, and
    per-query unmatched hits are reported. Do NOT tighten rc==1 to an
    error — it breaks legitimate no-match patterns on populated roots.
    """
    root_path = Path(root)
    if not root_path.is_dir():
        sys.exit(f"ast-grep scan root {root!r} is not a directory")
    proc = subprocess.run(
        [binary, "run", "--json", "--pattern", pattern, "--lang", lang, str(root)],
        capture_output=True, text=True,
    )
    has_error = any(l.startswith("ERROR") for l in proc.stderr.splitlines())
    if proc.returncode not in (0, 1) or has_error:
        sys.exit(f"ast-grep failed (pattern {pattern!r}): {proc.stderr}")
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError:
        sys.exit(f"ast-grep produced invalid JSON (pattern {pattern!r}): "
                 f"{proc.stdout[:500]}")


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
    """Build a 1-based line index: (path, start_line, end_line, unit_id).

    Two sources, in order of preference:
    - manifest spans: units carrying start_line/end_line (all multilanguage
      fixtures) are used directly — no parsing, no ast-grep dependency;
    - declaration patterns (Go fixtures, whose manifests carry no spans):
      ast-grep declaration patterns resolve each manifest symbol to its
      declaration line span. ast-grep range lines are 0-based, so +1.

    Returns (index, missing_units, source).
    """
    units = manifest["units"]
    spanned = [u for u in units if "start_line" in u]
    index = []
    if spanned:
        for unit in spanned:
            index.append((unit["path"], unit["start_line"], unit["end_line"],
                          unit["unit_id"]))
        missing = [u["unit_id"] for u in units if "start_line" not in u]
        return index, missing, "manifest-spans"

    units_by_path = {}
    for unit in units:
        units_by_path.setdefault(unit["path"], {})[unit["symbol"]] = unit["unit_id"]

    for kind, pattern in DECL_PATTERNS:
        for match in run_astgrep(binary, root, pattern, lang):
            path = str(Path(match["file"]).resolve().relative_to(root))
            symbol = symbol_for(kind, match)
            if symbol is None:
                continue
            unit_id = units_by_path.get(path, {}).get(symbol)
            if unit_id is None:
                # not a manifest unit (e.g., nested type); not an error
                continue
            r = match["range"]
            index.append((path, r["start"]["line"] + 1, r["end"]["line"] + 1,
                          unit_id))
    indexed_ids = {u for _, _, _, u in index}
    missing = [u["unit_id"] for u in units if u["unit_id"] not in indexed_ids]
    return index, missing, "decl-patterns"


def map_line(index_for_path, start_line, end_line):
    """Innermost declaration whose line span contains the match, or None.

    Tie policy: when two spans have identical size and both contain the
    match, the first in index order wins (manifest order for span-based
    indexes, pattern order for decl-pattern indexes). No current fixture
    has equal-size overlapping spans; if one appears, this policy is the
    documented behavior.
    """
    best = None
    for (dstart, dend, unit_id) in index_for_path:
        if dstart <= start_line and end_line <= dend:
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

    index, missing_units, index_source = build_unit_index(
        args.ast_grep, root, manifest, args.lang)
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
        r = m["range"]
        # ast-grep range lines are 0-based; the index is 1-based.
        start_line, end_line = r["start"]["line"] + 1, r["end"]["line"] + 1
        unit_id = map_line(by_path.get(path, []), start_line, end_line)
        if unit_id is None:
            unmatched.append({"file": path, "line": start_line,
                              "text": m.get("text", "")[:120]})
            continue
        entry = unit_hits.setdefault(unit_id, {"match_count": 0, "query_ids": []})
        entry["match_count"] += 1
        qid = m.get("query_id", "<unknown>")
        if qid not in entry["query_ids"]:
            entry["query_ids"].append(qid)

    out = {
        "index_source": index_source,
        "units_indexed": len({u for _, _, _, u in index}),
        "manifest_units_unindexed": missing_units,
        "matches_total": len(raw_matches),
        "matches_mapped": len(raw_matches) - len(unmatched),
        # ast-grep's multithreaded scan returns matches in nondeterministic
        # file order under load; sort unmatched for byte-stable output.
        "unmatched": sorted(unmatched, key=lambda u: (u.get("file", ""),
                                                      u.get("line", 0))),
        "unit_hits": unit_hits,
    }
    json.dump(out, sys.stdout, indent=2)
    print()


if __name__ == "__main__":
    main()
