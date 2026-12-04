#!/usr/bin/env python3
"""Score the cross-tool evaluation per the standard (issue #116, M3).

Inputs per fixture:
  - the adjudicated cross-tool truth (categories a/b, grades 0-3)
  - the existing adjudicated qrels (category c, via the quality-lanes truth)
  - ast-grep candidates (unordered set)
  - zvec candidates per model config (ranked lists; order preserved)

Metrics (like-for-like, never mixed in one cell):
  - ast-grep: SetPrecision/SetRecall over its full match set
  - zvec per config: P@10/R@10 (ranked; P@10 divides by k even when the
    exhaustive list is shorter than k) AND SetPrecision/SetRecall.
    Ranked metrics are null for rg-mode (text/regex) queries: scan
    order is not a relevance ranking, per the standard's clause
    (set-comparison mode, exhaustive); MRR and nDCG@10 (binary gains)
    are zvec-only — recorded as a metric-level lane gap
  - grade>=2 is the relevance threshold; binary-gain nDCG (the 2-vs-3
    boundary showed adjudicator variance; recorded, not scored)

Lane gaps:
  - query-level: ast-grep on category (c) (natural-language queries it
    cannot express) and any expressible=false entries
  - metric-level: MRR/nDCG@10 undefined for ast-grep (unordered set)

Output: JSON report + markdown tables.
"""

import argparse
import json
import math
from pathlib import Path


def prf(cand: set, graded: set):
    if not graded:
        return None, None
    hits = len(cand & graded)
    precision = hits / len(cand) if cand else None
    recall = hits / len(graded)
    return precision, recall


def p_at_k(ranked: list, graded: set, k: int):
    if not graded:
        return None
    top = ranked[:k]
    hits = sum(1 for u in top if u in graded)
    return hits / k


def r_at_k(ranked: list, graded: set, k: int):
    if not graded:
        return None
    hits = sum(1 for u in ranked[:k] if u in graded)
    return hits / len(graded)


def mrr(ranked: list, graded: set):
    for i, u in enumerate(ranked, 1):
        if u in graded:
            return 1.0 / i
    return 0.0


def ndcg_binary(ranked: list, graded: set, k: int):
    if not graded:
        return None
    dcg = sum(1.0 / math.log2(i + 1) for i, u in enumerate(ranked[:k], 1)
              if u in graded)
    ideal = sum(1.0 / math.log2(i + 1) for i in range(1, min(len(graded), k) + 1))
    return dcg / ideal if ideal else 0.0


def avg(vals):
    vals = [v for v in vals if v is not None]
    return round(sum(vals) / len(vals), 4) if vals else None


def score_fixture(truth, qrels_c, ag_cand, zv_cands):
    """Returns per-category rows + lane gaps for one fixture."""
    rows = {"a": [], "b": [], "c": []}
    lane_gaps = []

    for q in truth["queries"]:
        qid = q["id"]
        cat = q["category"]
        graded = {j["unit_id"] for j in q["judgments"] if j["grade"] >= 2}

        ag = ag_cand.get(qid, {})
        if ag.get("lane_gap"):
            lane_gaps.append({"query_id": qid, "arm": "ast-grep",
                              "kind": "query-level", "reason": ag.get("reason", "")})
            ag_units = set()
        else:
            ag_units = set(ag.get("units", []))
        sp, sr = prf(ag_units, graded)
        rows[cat].append({"query_id": qid, "category": cat,
                          "graded": len(graded),
                          "ast_grep": {"set_precision": sp, "set_recall": sr,
                                       "candidates": len(ag_units),
                                       "match_count": ag.get("match_count"),
                                       "unmatched_count": ag.get("unmatched_count"),
                                       "raw_match_count": ag.get("raw_match_count")}})

        for cfg, cand in zv_cands.items():
            entry = cand.get(qid, {})
            if entry.get("lane_gap"):
                lane_gaps.append({"query_id": qid, "arm": f"zvec/{cfg}",
                                  "kind": "query-level",
                                  "reason": entry.get("reason", "")})
                continue
            ranked = entry.get("units", [])
            mode = entry.get("mode", "hybrid")
            setp, setr = prf(set(ranked), graded)
            if mode in ("text", "regex"):
                rows[cat][-1].setdefault("zvec", {})[cfg] = {
                    "p@10": None, "r@10": None,
                    "set_precision": setp, "set_recall": setr,
                    "mrr": None, "ndcg@10": None,
                    "match_count": entry.get("match_count"),
                    "unmatched_count": entry.get("unmatched_count"),
                    "raw_match_count": entry.get("raw_match_count"),
                    # original rg scan order (not a relevance ranking),
                    # so order-only changes are visible to the drift
                    # check even when the rounded metrics do not move
                    "ranked_units": ranked,
                }
            else:
                p10, r10 = p_at_k(ranked, graded, 10), r_at_k(ranked, graded, 10)
                rows[cat][-1].setdefault("zvec", {})[cfg] = {
                    "p@10": p10, "r@10": r10,
                    "set_precision": setp, "set_recall": setr,
                    "mrr": mrr(ranked, graded),
                    "ndcg@10": ndcg_binary(ranked, graded, 10),
                    "match_count": entry.get("match_count"),
                    "unmatched_count": entry.get("unmatched_count"),
                    "raw_match_count": entry.get("raw_match_count"),
                    # original ranking order, so a permutation that leaves
                    # the rounded metrics unchanged still shows as drift
                    "ranked_units": ranked,
                }

    # category (c): existing qrels; ast-grep is a per-query lane gap
    for qid, graded in qrels_c.items():
        rows["c"].append({"query_id": qid, "category": "c", "graded": len(graded),
                          "ast_grep": {"set_precision": None, "set_recall": None,
                                       "candidates": None,
                                       "match_count": None,
                                       "unmatched_count": None,
                                       "raw_match_count": None,
                                       "lane_gap": True}})
        lane_gaps.append({"query_id": qid, "arm": "ast-grep",
                          "kind": "query-level",
                          "reason": "natural-language query; ast-grep patterns must parse as code"})
        for cfg, cand in zv_cands.items():
            entry = cand.get(qid, {})
            if entry.get("lane_gap"):
                continue
            ranked = entry.get("units", [])
            p10, r10 = p_at_k(ranked, graded, 10), r_at_k(ranked, graded, 10)
            setp, setr = prf(set(ranked), graded)
            rows["c"][-1].setdefault("zvec", {})[cfg] = {
                "p@10": p10, "r@10": r10,
                "set_precision": setp, "set_recall": setr,
                "mrr": mrr(ranked, graded),
                "ndcg@10": ndcg_binary(ranked, graded, 10),
                "match_count": entry.get("match_count"),
                "unmatched_count": entry.get("unmatched_count"),
                "raw_match_count": entry.get("raw_match_count"),
                # original ranking order, so a permutation that leaves
                # the rounded metrics unchanged still shows as drift
                "ranked_units": ranked,
            }

    lane_gaps.append({"arm": "ast-grep", "kind": "metric-level",
                      "reason": "MRR and nDCG@10 are undefined for an unordered match set"})
    lane_gaps.append({"arm": "zvec-grep", "kind": "metric-level",
                      "reason": "Ranked metrics (P@10/R@10/MRR/nDCG@10) are null "
                              "for rg-mode (text/regex) queries: scan order "
                              "is not a relevance ranking"})
    return rows, lane_gaps


def qrels_from_truth(truth_c_path: Path):
    """Existing category-c truth: {query_id: graded>=2 unit set}."""
    t = json.loads(truth_c_path.read_text())
    return {q["id"]: {j["unit_id"] for j in q["judgments"] if j["grade"] >= 2}
            for q in t["queries"]}


def summarize(rows):
    out = {}
    for cat in ("a", "b", "c"):
        rs = rows[cat]
        if not rs:
            continue
        agg = {"queries": len(rs)}
        ag_sp = [r["ast_grep"]["set_precision"] for r in rs
                 if r["ast_grep"].get("set_precision") is not None]
        ag_sr = [r["ast_grep"]["set_recall"] for r in rs
                 if r["ast_grep"].get("set_recall") is not None]
        # lane gaps are explicit lane_gap records, not empty result sets
        explicit_gaps = sum(1 for r in rs if r["ast_grep"].get("lane_gap"))
        empty_results = len(rs) - len(ag_sp) - explicit_gaps
        agg["ast_grep"] = {"set_precision": avg(ag_sp), "set_recall": avg(ag_sr),
                           "scored": len(ag_sp), "lane_gaps": explicit_gaps,
                           "empty_result_sets": empty_results}
        agg["zvec"] = {}
        cfgs = set()
        for r in rs:
            cfgs.update(r.get("zvec", {}).keys())
        for cfg in sorted(cfgs):
            agg["zvec"][cfg] = {
                "p@10": avg([r["zvec"][cfg]["p@10"] for r in rs
                             if cfg in r.get("zvec", {})]),
                "r@10": avg([r["zvec"][cfg]["r@10"] for r in rs
                             if cfg in r.get("zvec", {})]),
                "set_precision": avg([r["zvec"][cfg]["set_precision"] for r in rs
                                      if cfg in r.get("zvec", {})]),
                "set_recall": avg([r["zvec"][cfg]["set_recall"] for r in rs
                                   if cfg in r.get("zvec", {})]),
                "mrr": avg([r["zvec"][cfg]["mrr"] for r in rs
                            if cfg in r.get("zvec", {})]),
                "ndcg@10": avg([r["zvec"][cfg]["ndcg@10"] for r in rs
                                if cfg in r.get("zvec", {})]),
            }
        out[cat] = agg
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--fixtures", nargs="+", required=True,
                    help="fixture ids (e.g. go-workflow-discovery-v1)")
    ap.add_argument("--eval-root", default=".", help="benchmarks/cross-tool-eval")
    ap.add_argument("--lanes-root", default="../quality-lanes",
                    help="benchmarks/quality-lanes")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    root = Path(args.eval_root)
    lanes = Path(args.lanes_root)
    report = {"fixtures": {}}

    for fx in args.fixtures:
        truth = json.loads((root / "fixtures" / fx / "truth-cross-tool-v1.json").read_text())
        qrels_c = qrels_from_truth(lanes / "fixtures" / fx / "truth.json")
        ag_cand = json.loads((root / f"out/astgrep-candidates-{fx}.json").read_text())["queries"]
        zv_cands = {}
        for cfg in ("default", "model2vec", "best-per-language"):
            p = root / f"out/zvec-candidates-{fx}-{cfg}.json"
            if p.exists():
                zv_cands[cfg] = json.loads(p.read_text())["queries"]
            ps = root / f"out/zvec-semantic-{fx}-{cfg}.json"
            if ps.exists():
                sem = json.loads(ps.read_text())["queries"]
                zv_cands.setdefault(cfg, {}).update(sem)
        rows, gaps = score_fixture(truth, qrels_c, ag_cand, zv_cands)
        report["fixtures"][fx] = {
            "adjudication": truth.get("adjudication"),
            "rows": rows,
            "summary": summarize(rows),
            "lane_gaps": gaps,
        }

    # cross-fixture rollup per category
    rollup = {}
    for cat in ("a", "b", "c"):
        per_cfg = {}
        ag_sp, ag_sr, n_scored, n_total = [], [], 0, 0
        for fx, data in report["fixtures"].items():
            s = data["summary"].get(cat)
            if not s:
                continue
            n_scored += s["ast_grep"]["scored"]
            n_total += s["queries"]
            if s["ast_grep"]["set_precision"] is not None:
                ag_sp.append(s["ast_grep"]["set_precision"])
            if s["ast_grep"]["set_recall"] is not None:
                ag_sr.append(s["ast_grep"]["set_recall"])
            for cfg, m in s["zvec"].items():
                per_cfg.setdefault(cfg, []).append(m)
        rollup[cat] = {
            "queries": n_total,
            "ast_grep": {"set_precision": avg(ag_sp), "set_recall": avg(ag_sr),
                         "scored_queries": n_scored},
            "zvec": {cfg: {k: avg([m[k] for m in ms]) for k in
                           ("p@10", "r@10", "set_precision", "set_recall", "mrr", "ndcg@10")}
                     for cfg, ms in per_cfg.items()},
        }
    report["rollup"] = rollup

    Path(args.out).parent.mkdir(parents=True, exist_ok=True)
    Path(args.out).write_text(json.dumps(report, indent=2) + "\n")
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
