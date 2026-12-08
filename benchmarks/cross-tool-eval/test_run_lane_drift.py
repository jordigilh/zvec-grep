#!/usr/bin/env python3
"""Tests for the cross-tool lane drift check (issue #134).

Business behavior verified, tied to the change-integrity objectives
the drift check exists for (SOC 2 CC7/CC8 monitoring and change
management; FedRAMP CM baseline integrity — the check is the
tamper-evidence control for the committed out/ benchmark artifacts):

- reference scope: byte-exact regeneration passes; any real artifact
  change fails; platform-dependent provenance is excluded without
  narrowing coverage elsewhere (same-named keys outside the
  provenance block are still compared);
- ci scope, issue #134 regression: the observed ubuntu drift
  signature (default-arm per-query mrr 0.3333 vs 0.5, summary
  0.5513 vs 0.5721, model2vec/rollup deltas) passes for EVERY zvec
  model config, not only best-per-language;
- ci scope stays a gate: ast-grep rows, row meta, per-query set
  metrics and match counts beyond tolerance, summaries/rollups
  beyond tolerance, and unclassified/new fields all FAIL — a
  difference is never silently skipped;
- pools.json: ast-grep arms byte-exact, zvec arm membership
  re-embedding-dependent, every other per-query key byte-exact.

Run: python3 -m unittest discover -s benchmarks/cross-tool-eval -p 'test_*.py'
"""
from __future__ import annotations

import copy
import json
import pathlib
import subprocess
import sys
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE / "tools"))

from run_lane import (  # noqa: E402
    AGGREGATE_TOLERATED_METRICS,
    RANK_METRICS,
    _ci_pools_diffs,
    _ci_score_diffs,
    ci_drift_check,
    drift_check,
    strip_volatile,
)

FX = "typescript-inventory-audit-v1"


def score_report() -> dict:
    """Minimal score-report shape covering rows/summary/rollup."""
    return {
        "fixtures": {
            FX: {
                "rows": {
                    "c": [
                        {
                            "query": "q1",
                            "ast_grep": {"match_count": 3, "set_recall": 0.5},
                            "zvec": {
                                "default": {
                                    "mrr": 0.3333, "ndcg@10": 0.41, "p@10": 0.2,
                                    "r@10": 0.25, "set_precision": 0.5,
                                    "set_recall": 0.5, "match_count": 4,
                                    "ranked_units": ["u1", "u2", "u3"],
                                },
                                "model2vec": {
                                    "mrr": 0.25, "set_precision": 0.4,
                                    "set_recall": 0.4, "match_count": 3,
                                    "ranked_units": ["u2", "u1"],
                                },
                                "best-per-language": {
                                    "mrr": 0.5, "set_precision": 0.6,
                                    "set_recall": 0.6, "match_count": 5,
                                    "ranked_units": ["u3", "u1"],
                                },
                            },
                        },
                    ],
                },
                "summary": {
                    "c": {
                        "ast-grep": {"set_recall": 0.5},
                        "zvec": {
                            "default": {"mrr": 0.5513, "ndcg@10": 0.6,
                                        "set_recall": 0.5},
                            "model2vec": {"mrr": 0.3},
                            "best-per-language": {"mrr": 0.7},
                        },
                    },
                },
                "lane_gaps": [],
            },
        },
        "rollup": {
            "c": {
                "ast-grep": {"set_recall": 0.5},
                "zvec": {
                    "default": {"mrr": 0.5},
                    "model2vec": {"mrr": 0.3},
                    "best-per-language": {"mrr": 0.6},
                },
            },
        },
    }


def pools() -> dict:
    return {
        FX: {
            "queries": {
                "q1": {
                    "query_text": "find workflows",
                    "pool_size": 9,
                    "pool": ["u1", "u2"],
                    "arms": {
                        "ast-grep": {"units": ["u1", "u4"]},
                        "zvec-default": {"units": ["u2", "u3"]},
                    },
                },
            },
        },
    }


def diffs(fn, a, b) -> list[str]:
    return list(fn(copy.deepcopy(a), copy.deepcopy(b)))


class ReferenceScopeTests(unittest.TestCase):
    def test_byte_exact_regeneration_passes(self) -> None:
        a = score_report()
        self.assertEqual(strip_volatile(a), strip_volatile(copy.deepcopy(a)))

    def test_any_metric_change_fails_reference_scope(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["mrr"] = 0.5
        with tempfile.TemporaryDirectory() as tmp:
            out = pathlib.Path(tmp)
            committed = out / "committed"
            committed.mkdir()
            (committed / "out").mkdir()
            (committed / "out" / "score-report.json").write_text(json.dumps(a))
            (out / "score-report.json").write_text(json.dumps(b))
            failures: list[str] = []
            drift_check(out / "score-report.json", committed, failures)
        self.assertEqual(len(failures), 1)
        self.assertIn("drift vs committed", failures[0])

    def test_volatile_provenance_excluded_only_in_provenance_block(self) -> None:
        a = {"provenance": {"host": "mac", "zg_sha256": "x", "keep": 1},
             "host": "unit-field-named-host"}
        b = {"provenance": {"host": "ubuntu", "zg_sha256": "y", "keep": 1},
             "host": "unit-field-named-host"}
        self.assertEqual(strip_volatile(a), strip_volatile(b))
        c = copy.deepcopy(b)
        c["host"] = "changed"
        self.assertNotEqual(strip_volatile(a), strip_volatile(c))


class CiScopeIssue134RegressionTests(unittest.TestCase):
    """The exact ubuntu drift signature from issue #134 (and the same
    shape for model2vec/bpl) must pass the ci scope for every config."""

    def test_observed_default_arm_drift_passes(self) -> None:
        a, b = score_report(), score_report()
        row_a = a["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]
        row_b = b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]
        row_b["mrr"] = 0.5
        row_b["ndcg@10"] = 0.47
        row_b["ranked_units"] = ["u2", "u1", "u3"]
        b["fixtures"][FX]["summary"]["c"]["zvec"]["default"]["mrr"] = 0.5721
        b["fixtures"][FX]["summary"]["c"]["zvec"]["model2vec"]["mrr"] = 0.31
        b["rollup"]["c"]["zvec"]["model2vec"]["mrr"] = 0.32
        self.assertEqual(diffs(_ci_score_diffs, a, b), [])

    def test_reference_scope_still_catches_the_same_drift(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["mrr"] = 0.5
        self.assertNotEqual(strip_volatile(a), strip_volatile(b))


class CiScopeStillGatesTests(unittest.TestCase):
    def test_ast_grep_row_change_fails(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["rows"]["c"][0]["ast_grep"]["match_count"] = 4
        self.assertTrue(diffs(_ci_score_diffs, a, b))

    def test_row_meta_change_fails(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["rows"]["c"][0]["query"] = "q2"
        self.assertTrue(diffs(_ci_score_diffs, a, b))

    def test_row_shape_mismatch_fails(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["rows"]["c"].append(
            copy.deepcopy(b["fixtures"][FX]["rows"]["c"][0]))
        self.assertTrue(diffs(_ci_score_diffs, a, b))

    def test_set_metric_beyond_tolerance_fails_for_every_config(self) -> None:
        for cfg in ("default", "model2vec", "best-per-language"):
            a, b = score_report(), score_report()
            b["fixtures"][FX]["rows"]["c"][0]["zvec"][cfg]["set_recall"] = 0.7
            ds = diffs(_ci_score_diffs, a, b)
            self.assertTrue(ds, cfg)
            self.assertIn(f"zvec/{cfg}/set_recall", ds[0])

    def test_identical_null_set_metrics_pass_but_mismatch_fails(self) -> None:
        # empty graded sets score null set metrics on both sides —
        # identical nulls are not drift; null-vs-numeric is
        a, b = score_report(), score_report()
        for report in (a, b):
            report["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"][
                "set_precision"] = None
            report["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"][
                "set_recall"] = None
        self.assertEqual(diffs(_ci_score_diffs, a, b), [])
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["set_recall"] = 0.5
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("zvec/default/set_recall", ds[0])

    def test_match_count_within_and_beyond_tolerance(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["match_count"] = 5
        self.assertEqual(diffs(_ci_score_diffs, a, b), [])
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["match_count"] = 7
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("zvec/default/match_count", ds[0])

    def test_raw_match_count_within_and_beyond_tolerance(self) -> None:
        # raw_match_count is the pre-collapse candidate count of the
        # same re-embedding output (score.py copies it from the
        # collector entry): a threshold-boundary candidate appearing
        # cross-platform moves it by 1 — same ±1 mechanism rule
        a, b = score_report(), score_report()
        for report in (a, b):
            report["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"][
                "raw_match_count"] = 15
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["raw_match_count"] = 16
        self.assertEqual(diffs(_ci_score_diffs, a, b), [])
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["raw_match_count"] = 18
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("zvec/default/raw_match_count", ds[0])

    def test_bool_never_passes_numeric_tolerance(self) -> None:
        # bool is an int subclass: True vs 2 differs by 1 and would
        # pass the ±1 count rule if _num accepted bools — a boolean
        # artifact value is a shape change and must fail
        a, b = score_report(), score_report()
        for report in (a, b):
            report["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"][
                "match_count"] = 2
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["match_count"] = True
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("zvec/default/match_count", ds[0])

    def test_set_metric_boundary_is_conservative_under_float_arithmetic(self) -> None:
        # within tolerance passes; a nominal 0.01 delta fails because
        # 0.5 -> 0.51 is 0.010000000000000009 in float arithmetic —
        # the gate errs closed, which is the documented direction
        a, b = score_report(), score_report()
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["set_recall"] = 0.505
        self.assertEqual(diffs(_ci_score_diffs, a, b), [])
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["set_recall"] = 0.51
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("zvec/default/set_recall", ds[0])

    def test_summary_tolerance_boundary(self) -> None:
        # exactly-at-tolerance passes (0.5 -> 0.7 is 0.1999... <= 0.2);
        # one notch beyond fails
        a, b = score_report(), score_report()
        for report in (a, b):
            report["fixtures"][FX]["summary"]["c"]["zvec"]["default"]["mrr"] = 0.5
        b["fixtures"][FX]["summary"]["c"]["zvec"]["default"]["mrr"] = 0.7
        self.assertEqual(diffs(_ci_score_diffs, a, b), [])
        b["fixtures"][FX]["summary"]["c"]["zvec"]["default"]["mrr"] = 0.71
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("summary/c/zvec/default", ds[0])

    def test_rg_mode_null_vs_float_mrr_fails_closed(self) -> None:
        # a mode flip across the two sides (one run rg, the other
        # hybrid for the same query) must fail: either-side-null
        # classifies rg_mode, and the byte-exact branch has no
        # tolerance for None vs float
        a, b = score_report(), score_report()
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["mrr"] = None
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("zvec/default/mrr", ds[0])

    def test_rg_mode_rows_are_fully_byte_exact(self) -> None:
        # text/regex queries: rank metrics are null by construction
        # (score.py), the values are ripgrep-derived and deterministic —
        # no tolerance applies, not even scan order
        def rg_row():
            return {"p@10": None, "r@10": None, "mrr": None, "ndcg@10": None,
                    "set_precision": 0.5, "set_recall": 0.5,
                    "match_count": 11, "unmatched_count": 1,
                    "raw_match_count": 15,
                    "ranked_units": ["u1", "u2", "u3"]}
        mutations = {
            "match_count": lambda r: r.__setitem__("match_count", 10),
            "unmatched_count": lambda r: r.__setitem__("unmatched_count", 2),
            "set_recall": lambda r: r.__setitem__("set_recall", 0.51),
            "ranked_units": lambda r: r.__setitem__("ranked_units",
                                                    ["u2", "u1", "u3"]),
        }
        for field, mutate in mutations.items():
            a, b = score_report(), score_report()
            for report in (a, b):
                report["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"] = rg_row()
            mutate(b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"])
            ds = diffs(_ci_score_diffs, a, b)
            self.assertTrue(ds, field)
            self.assertIn(f"zvec/default/{field}", ds[0])

    def test_rg_mode_classification_is_fail_closed(self) -> None:
        # a future row shape that loses the rank-metric floats on both
        # sides is classified rg-mode and compared byte-exact — a
        # within-tolerance count change must still fail, proving the
        # discriminator (not the tolerance table) gated the row
        a, b = score_report(), score_report()
        for report in (a, b):
            cell = report["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]
            cell.pop("mrr")
            cell["match_count"] = 4
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["match_count"] = 5
        ds = diffs(_ci_score_diffs, a, b)
        self.assertEqual(ds, ["fixtures/%s/rows/c[0]/zvec/default/match_count: "
                              "4 vs 5" % FX])

    def test_unmatched_count_within_and_beyond_tolerance(self) -> None:
        # routing counts share the re-embedding mechanism: a near-tie
        # flip moves one unit between ranked and unmatched
        a, b = score_report(), score_report()
        for report in (a, b):
            report["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"][
                "unmatched_count"] = 2
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["unmatched_count"] = 3
        self.assertEqual(diffs(_ci_score_diffs, a, b), [])
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["unmatched_count"] = 5
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("zvec/default/unmatched_count", ds[0])

    def test_summary_beyond_tolerance_fails_for_every_config(self) -> None:
        for cfg in ("default", "model2vec", "best-per-language"):
            a, b = score_report(), score_report()
            b["fixtures"][FX]["summary"]["c"]["zvec"][cfg]["mrr"] = 0.9
            ds = diffs(_ci_score_diffs, a, b)
            self.assertTrue(ds, cfg)
            self.assertIn(f"summary/c/zvec/{cfg}", ds[0])

    def test_summary_unclassified_numeric_key_is_byte_exact(self) -> None:
        # a future numeric field in a metric cell must not silently
        # inherit the aggregate tolerance — only the six classified
        # metrics are toleranced
        a, b = score_report(), score_report()
        for report in (a, b):
            report["fixtures"][FX]["summary"]["c"]["zvec"]["default"]["queries"] = 8
        b["fixtures"][FX]["summary"]["c"]["zvec"]["default"]["queries"] = 9
        ds = diffs(_ci_score_diffs, a, b)
        self.assertEqual(ds, ["fixtures/%s/summary/c/zvec/default/queries: "
                              "8 vs 9 (tolerance 0.2)" % FX])

    def test_rollup_beyond_tolerance_fails(self) -> None:
        a, b = score_report(), score_report()
        b["rollup"]["c"]["zvec"]["default"]["mrr"] = 0.8
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("rollup/c/zvec/default", ds[0])

    def test_ast_grep_summary_and_rollup_byte_exact(self) -> None:
        for mutate in (
            lambda b: b["fixtures"][FX]["summary"]["c"]["ast-grep"].__setitem__(
                "set_recall", 0.6),
            lambda b: b["rollup"]["c"]["ast-grep"].__setitem__("set_recall", 0.6),
        ):
            a, b = score_report(), score_report()
            mutate(b)
            self.assertTrue(diffs(_ci_score_diffs, a, b))

    def test_unclassified_new_row_field_fails_closed(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["new_metric"] = 1.0
        ds = diffs(_ci_score_diffs, a, b)
        self.assertEqual(ds, ["fixtures/%s/rows/c[0]/zvec/default/new_metric: "
                              "present on only one side" % FX])

    def test_unclassified_row_field_value_change_fails_closed(self) -> None:
        a, b = score_report(), score_report()
        for report in (a, b):
            report["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["collapse"] = True
        b["fixtures"][FX]["rows"]["c"][0]["zvec"]["default"]["collapse"] = False
        ds = diffs(_ci_score_diffs, a, b)
        self.assertEqual(ds, ["fixtures/%s/rows/c[0]/zvec/default/collapse: "
                              "True vs False" % FX])

    def test_row_level_key_present_on_one_side_fails(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["rows"]["c"][0].pop("ast_grep")
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("rows/c[0]/ast_grep: present on only one side", ds[0])

    def test_summary_cell_metric_key_present_on_one_side_fails(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["summary"]["c"]["zvec"]["default"]["map"] = 0.5
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("summary/c/zvec/default/map: present on only one side", ds[0])

    def test_summary_category_present_on_one_side_fails(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["summary"]["b"] = copy.deepcopy(b["fixtures"][FX]["summary"]["c"])
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("summary/b: present on only one side", ds[0])

    def test_new_summary_config_fails_closed(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["summary"]["c"]["zvec"]["new-config"] = {"mrr": 0.5}
        ds = diffs(_ci_score_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("zvec/new-config", ds[0])

    def test_lane_gaps_section_byte_exact(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["lane_gaps"] = [{"gap": "x"}]
        self.assertTrue(diffs(_ci_score_diffs, a, b))

    def test_shape_changes_fail_closed_everywhere(self) -> None:
        # fixture / section / category / tool / config present on only
        # one side — in rows, summary and rollup — is always a failure
        mutations = (
            lambda a, b: b["fixtures"].pop(FX),
            lambda a, b: b["fixtures"][FX].pop("summary"),
            lambda a, b: b["fixtures"][FX]["summary"]["c"].pop("ast-grep"),
            lambda a, b: b["fixtures"][FX]["rows"]["c"][0]["zvec"].pop(
                "best-per-language"),
            lambda a, b: b["rollup"]["c"].pop("ast-grep"),
            lambda a, b: b["rollup"]["c"]["zvec"].pop("model2vec"),
            lambda a, b: b["rollup"].pop("c"),
        )
        for i, mutate in enumerate(mutations):
            a, b = score_report(), score_report()
            mutate(a, b)
            ds = diffs(_ci_score_diffs, a, b)
            self.assertTrue(ds, f"mutation {i}")
            self.assertIn("present on only one side", ds[0])


class CiScopePoolsTests(unittest.TestCase):
    def test_zvec_arm_membership_and_order_ignored(self) -> None:
        a, b = pools(), pools()
        b[FX]["queries"]["q1"]["arms"]["zvec-default"]["units"] = ["u3", "u2"]
        b[FX]["queries"]["q1"]["pool"] = ["u1"]
        b[FX]["queries"]["q1"]["pool_size"] = 8
        self.assertEqual(diffs(_ci_pools_diffs, a, b), [])

    def test_ast_grep_arm_change_fails(self) -> None:
        a, b = pools(), pools()
        b[FX]["queries"]["q1"]["arms"]["ast-grep"]["units"] = ["u1"]
        self.assertTrue(diffs(_ci_pools_diffs, a, b))

    def test_other_per_query_keys_byte_exact(self) -> None:
        a, b = pools(), pools()
        b[FX]["queries"]["q1"]["query_text"] = "changed"
        self.assertTrue(diffs(_ci_pools_diffs, a, b))

    def test_new_per_query_key_fails_closed(self) -> None:
        a, b = pools(), pools()
        b[FX]["queries"]["q1"]["new_key"] = 1
        ds = diffs(_ci_pools_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("new_key", ds[0])

    def test_fixture_present_on_one_side_fails(self) -> None:
        a, b = pools(), pools()
        b["other-fixture"] = copy.deepcopy(b[FX])
        ds = diffs(_ci_pools_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("present on only one side", ds[0])

    def test_missing_committed_baseline_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = pathlib.Path(tmp)
            committed = out / "committed"
            committed.mkdir()  # no out/ baseline at all
            (out / "pools.json").write_text(json.dumps(pools()))
            failures: list[str] = []
            ci_drift_check(out / "pools.json", committed, failures)
        self.assertEqual(len(failures), 1)
        self.assertIn("baseline missing", failures[0])

    def test_non_baseline_files_are_not_compared(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = pathlib.Path(tmp)
            committed = out / "committed"
            committed.mkdir()
            (out / "zvec-candidates-x.json").write_text("{}")
            failures: list[str] = []
            ci_drift_check(out / "zvec-candidates-x.json", committed, failures)
            drift_check(out / "zvec-candidates-x.json", committed, failures)
        self.assertEqual(failures, [])

    def test_reference_scope_missing_baseline_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = pathlib.Path(tmp)
            committed = out / "committed"
            committed.mkdir()
            (out / "score-report.json").write_text(json.dumps(score_report()))
            failures: list[str] = []
            drift_check(out / "score-report.json", committed, failures)
        self.assertEqual(len(failures), 1)
        self.assertIn("baseline missing", failures[0])

    def test_ci_drift_check_routes_score_report(self) -> None:
        a, b = score_report(), score_report()
        b["fixtures"][FX]["rows"]["c"][0]["ast_grep"]["match_count"] = 4
        with tempfile.TemporaryDirectory() as tmp:
            out = pathlib.Path(tmp)
            committed = out / "committed"
            committed.mkdir()
            (committed / "out").mkdir()
            (committed / "out" / "score-report.json").write_text(json.dumps(a))
            (out / "score-report.json").write_text(json.dumps(b))
            failures: list[str] = []
            ci_drift_check(out / "score-report.json", committed, failures)
        self.assertEqual(len(failures), 1)
        self.assertIn("rows/c[0]/ast_grep", failures[0])

    def test_query_present_on_one_side_fails(self) -> None:
        a, b = pools(), pools()
        b[FX]["queries"]["q2"] = copy.deepcopy(b[FX]["queries"]["q1"])
        ds = diffs(_ci_pools_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("queries/q2: present on only one side", ds[0])

    def test_arm_present_on_one_side_fails(self) -> None:
        a, b = pools(), pools()
        b[FX]["queries"]["q1"]["arms"]["zvec-model2vec"] = {"units": ["u5"]}
        ds = diffs(_ci_pools_diffs, a, b)
        self.assertEqual(ds, [f"{FX}/queries/q1/arms/zvec-model2vec: "
                              "present on only one side"])

    def test_top_level_fixture_key_differs_fails(self) -> None:
        a, b = pools(), pools()
        b[FX]["manifest_sha"] = "other"
        ds = diffs(_ci_pools_diffs, a, b)
        self.assertTrue(ds)
        self.assertIn("manifest_sha", ds[0])

    def test_ci_drift_check_routes_pools_and_score(self) -> None:
        a, b = pools(), pools()
        b[FX]["queries"]["q1"]["arms"]["ast-grep"]["units"] = ["u1"]
        with tempfile.TemporaryDirectory() as tmp:
            out = pathlib.Path(tmp)
            committed = out / "committed"
            committed.mkdir()
            (committed / "out").mkdir()
            (committed / "out" / "pools.json").write_text(json.dumps(a))
            (out / "pools.json").write_text(json.dumps(b))
            failures: list[str] = []
            ci_drift_check(out / "pools.json", committed, failures)
        self.assertEqual(len(failures), 1)
        self.assertIn("arms/ast-grep", failures[0])


class CommittedArtifactShapeTests(unittest.TestCase):
    """Pin the ci-scope classification assumptions to the REAL
    committed out/score-report.json (reference-platform artifact).

    The synthetic fixtures above exercise the branches; these tests
    fail when a future artifact or scorer change invalidates the
    assumptions the classification rests on, so the author must
    re-classify consciously instead of drifting into a wrong gate."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.report = json.loads(
            (HERE / "out" / "score-report.json").read_text())

    def test_rg_mode_discriminator_holds_on_real_rows(self) -> None:
        # every category-a (text/regex) zvec row must carry null rank
        # metrics on every config (rg_mode), every category-b/c row
        # must carry floats — the either-side-null discriminator is
        # sound only while this holds
        checked = 0
        for fx, data in self.report["fixtures"].items():
            for cat, rows in data["rows"].items():
                for row in rows:
                    for cfg, cell in row.get("zvec", {}).items():
                        if cat == "a":
                            for m in RANK_METRICS:
                                self.assertIsNone(
                                    cell.get(m),
                                    f"{fx}/rows/{cat}/{row.get('query_id')}/"
                                    f"zvec/{cfg}/{m}: category-a row must be "
                                    f"rg-mode (null rank metrics)")
                        else:
                            for m in RANK_METRICS:
                                self.assertIsInstance(
                                    cell.get(m), float,
                                    f"{fx}/rows/{cat}/{row.get('query_id')}/"
                                    f"zvec/{cfg}/{m}: category-{cat} row must "
                                    f"be re-embedded (float rank metrics)")
                        checked += 1
        self.assertGreater(checked, 0, "no zvec rows found to pin")

    def test_aggregate_cells_only_carry_classified_metrics(self) -> None:
        # every summary/rollup zvec cell key must be one of the six
        # classified metrics — a new key is unclassified (byte-exact
        # in the code) and must be pinned here so the tolerance
        # coverage claim stays true of the real artifact
        for fx, data in self.report["fixtures"].items():
            for cat, tools in data.get("summary", {}).items():
                for cfg, cell in tools.get("zvec", {}).items():
                    for k in cell:
                        self.assertIn(k, AGGREGATE_TOLERATED_METRICS,
                                      f"{fx}/summary/{cat}/zvec/{cfg}/{k}: "
                                      f"unclassified key in a real cell")
        for cat, tools in self.report.get("rollup", {}).items():
            for cfg, cell in tools.get("zvec", {}).items():
                for k in cell:
                    self.assertIn(k, AGGREGATE_TOLERATED_METRICS,
                                  f"rollup/{cat}/zvec/{cfg}/{k}: "
                                  f"unclassified key in a real cell")


class OutDirGuardTests(unittest.TestCase):
    def test_out_dir_equal_to_committed_out_is_rejected(self) -> None:
        # Safety behavior of main(): refreshing the baselines into the
        # committed out/ itself would make the drift check compare each
        # file against itself — the lane must refuse before collecting.
        proc = subprocess.run(
            [sys.executable, str(HERE / "tools" / "run_lane.py"),
             "--out-dir", str(HERE / "out")],
            capture_output=True, text=True)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("must not be the committed out/ baseline directory",
                      proc.stderr)


if __name__ == "__main__":
    unittest.main()
