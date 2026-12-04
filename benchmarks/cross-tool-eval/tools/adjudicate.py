#!/usr/bin/env python3
"""Compare blind grades against the draft truth for one fixture.

Computes, per fixture:
  - threshold agreement: units graded >= 2 by both graders (the relevance
    threshold the qrels scorer uses)
  - exact-grade agreement
  - quadratic weighted kappa over the 0-3 scale
  - the disagreement list (draft vs blind, with rationales) for
    reconciliation

Judged set: the union of units graded (or judged) by either side plus the
manifest universe — because pools are full-universe, the blind grader
grades every unit, and unjudged draft units count as draft grade 0.
"""

import argparse
import json
from pathlib import Path


def quadratic_weighted_kappa(pairs):
    """Cohen's quadratic weighted kappa for ordinal grades 0..3."""
    n = 4
    # confusion matrix
    o = [[0] * n for _ in range(n)]
    for a, b in pairs:
        o[a][b] += 1
    total = sum(sum(r) for r in o)
    if total == 0:
        return 0.0
    row = [sum(o[i]) for i in range(n)]
    col = [sum(o[j]) for j in range(n)]
    e = [[row[i] * col[j] / total for j in range(n)] for i in range(n)]
    num = sum((i - j) ** 2 * o[i][j] for i in range(n) for j in range(n))
    den = sum((i - j) ** 2 * e[i][j] for i in range(n) for j in range(n))
    if den == 0:
        return 1.0 if num == 0 else 0.0
    return 1.0 - num / den


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--truth", required=True)
    ap.add_argument("--blind", required=True,
                    help="combined blind/grades.json (fixture-keyed) or a "
                         "single-fixture grades file")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    truth = json.loads(Path(args.truth).read_text())
    blind_all = json.loads(Path(args.blind).read_text())
    blind = (blind_all[truth["fixture_id"]]
             if truth["fixture_id"] in blind_all else blind_all)

    draft = {}
    for q in truth["queries"]:
        draft[q["id"]] = {j["unit_id"]: j["grade"] for j in q["judgments"]}
    # blind grades: {query_id: [{unit_id, grade, rationale}, ...]}
    grades = {}
    for qid, entries in blind["grades"].items():
        grades[qid] = {e["unit_id"]: e["grade"] for e in entries}

    report = {"fixture_id": truth["fixture_id"], "grader": blind.get("grader"),
              "queries": {}}
    all_pairs = []
    threshold_agree = threshold_total = exact_agree = exact_total = 0
    disagreements = []

    for q in truth["queries"]:
        qid = q["id"]
        d, b = draft.get(qid, {}), grades.get(qid, {})
        units = set(d) | set(b)
        q_pairs = []
        for u in sorted(units):
            dg, bg = d.get(u, 0), b.get(u, 0)
            q_pairs.append((dg, bg))
            if dg >= 2 or bg >= 2:
                threshold_total += 1
                if (dg >= 2) == (bg >= 2):
                    threshold_agree += 1
                else:
                    disagreements.append({
                        "query_id": qid, "unit_id": u,
                        "draft": dg, "blind": bg,
                        "draft_rationale": next((j["rationale"] for j in q["judgments"]
                                                 if j["unit_id"] == u), ""),
                        "blind_rationale": next((j["rationale"] for j in b.get("_meta", [])
                                                 if False), "") or _blind_rationale(blind, qid, u),
                    })
            exact_total += 1
            if dg == bg:
                exact_agree += 1
        all_pairs.extend(q_pairs)
        report["queries"][qid] = {
            "judged_units": len(units),
            "threshold_agreement": _pct(q_pairs),
            "kappa": round(quadratic_weighted_kappa(q_pairs), 3),
        }

    report["overall"] = {
        "threshold_agreement": round(100.0 * threshold_agree / threshold_total, 1) if threshold_total else None,
        "exact_agreement": round(100.0 * exact_agree / exact_total, 1) if exact_total else None,
        "quadratic_weighted_kappa": round(quadratic_weighted_kappa(all_pairs), 3),
        "threshold_disagreements": len(disagreements),
    }
    report["disagreements"] = disagreements
    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
    print(f"{truth['fixture_id']}: threshold {report['overall']['threshold_agreement']}% "
          f"exact {report['overall']['exact_agreement']}% "
          f"kappa {report['overall']['quadratic_weighted_kappa']} "
          f"({len(disagreements)} threshold disagreements)")


def _pct(pairs):
    rel = [(a, b) for a, b in pairs if a >= 2 or b >= 2]
    if not rel:
        return None
    agree = sum(1 for a, b in rel if (a >= 2) == (b >= 2))
    return round(100.0 * agree / len(rel), 1)


def _blind_rationale(blind, qid, unit_id):
    for g in blind["grades"].get(qid, []):
        if isinstance(g, dict) and g.get("unit_id") == unit_id:
            return g.get("rationale", "")
    return ""

if __name__ == "__main__":
    main()
