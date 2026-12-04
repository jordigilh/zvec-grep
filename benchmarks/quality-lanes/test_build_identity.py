#!/usr/bin/env python3
"""Tests for the build-identity gate (issue #127).

Business behavior verified, tied to the change-control and integrity
objectives the gate exists for:

- a run from a pinned binary passes exactly as the value-only gate did
  (normal path unchanged);
- a run from ANY other artifact fails with a distinct BUILD IDENTITY
  MISMATCH (exit 3), never as a metric regression (exit 1), and never
  absorbed by the nDCG tolerance — including when the unpinned artifact's
  metrics land inside the tolerance or improve on every floor;
- missing pins or missing recorded identity fail closed;
- the graph lane (byte-reproducible, no binary pin) is unaffected.

Run: python3 -m unittest discover -s benchmarks/quality-lanes -p 'test_*.py'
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
sys.path.insert(0, str(HERE))

from build_identity import (  # noqa: E402
    identity_problems,
    is_sha256,
    recorded_model_identity,
)

FIXTURE = "demo-workflow-discovery-v1"
SNAPSHOT = "a" * 64
PINNED_SHA = "b" * 64
OTHER_SHA = "c" * 64
OVERALL = {
    "ndcg@10": 0.5,
    "mrr@10": 0.5,
    "recall@10": 0.5,
    "precision@10": 0.5,
}


def multilanguage_baselines(**provenance_overrides) -> dict:
    provenance = {
        "binary_identities": [
            {
                "label": "pinned-build",
                "binary_sha256": PINNED_SHA,
                "model": "auto",
                "device": "cpu",
            }
        ]
    }
    provenance.update(provenance_overrides)
    return {
        "schema": "quality-lanes-baselines-multilanguage-v1",
        "provenance": provenance,
        "fixtures": {
            FIXTURE: {
                "role": "tuning",
                "retrieval": dict(OVERALL),
                "fixture_snapshot_sha256": SNAPSHOT,
            }
        },
    }


def multilanguage_results(
    binary_sha256: str | None = PINNED_SHA, overall: dict | None = None
) -> dict:
    provenance = {}
    if binary_sha256 is not None:
        provenance["binary_sha256"] = binary_sha256
        provenance["model"] = "auto"
        provenance["device"] = "cpu"
    return {
        "fixture_id": FIXTURE,
        "fixture": {"snapshot_sha256": SNAPSHOT},
        "provenance": provenance,
        "overall": dict(overall or OVERALL),
    }


def go_baselines(**provenance_overrides) -> dict:
    provenance = {"binary_identities": [{"label": "ci", "binary_sha256": PINNED_SHA}]}
    provenance.update(provenance_overrides)
    return {
        "schema": "quality-lanes-baselines-v1",
        "provenance": provenance,
        "fixtures": {
            FIXTURE: {"role": "tuning", "retrieval": dict(OVERALL)},
        },
    }


def go_results(binary_sha256: str | None = PINNED_SHA) -> dict:
    results = {
        "runs": [{"overall": dict(OVERALL)}],
    }
    if binary_sha256 is not None:
        results["provenance"] = {"binary_sha256": binary_sha256}
    return results


class GateCase(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def write(self, name: str, document: dict) -> pathlib.Path:
        path = self.root / name
        path.write_text(json.dumps(document), encoding="utf-8")
        return path

    def run_gate(self, script: str, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(HERE / script), *args],
            capture_output=True,
            text=True,
            check=False,
        )


class MultilanguageIdentityTest(GateCase):
    def gate(self, baselines: dict, results: dict):
        return self.run_gate(
            "check_baselines_multilanguage.py",
            "--baselines", str(self.write("b.json", baselines)),
            "--fixture", FIXTURE,
            "--results", str(self.write("r.json", results)),
        )

    def test_pinned_binary_passes_unchanged(self) -> None:
        completed = self.gate(
            multilanguage_baselines(), multilanguage_results()
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertEqual(
            completed.stdout.strip(),
            f"OK: {FIXTURE} meets or beats all four pinned floors",
        )

    def test_unknown_binary_fails_as_identity_not_regression(self) -> None:
        completed = self.gate(
            multilanguage_baselines(),
            multilanguage_results(binary_sha256=OTHER_SHA),
        )
        self.assertEqual(completed.returncode, 3)
        self.assertIn("BUILD IDENTITY MISMATCH", completed.stderr)
        self.assertNotIn("REGRESSION", completed.stderr)

    def test_unknown_binary_inside_tolerance_still_fails_identity(self) -> None:
        # The artifact swap the 2e-3 nDCG tolerance must never absorb: the
        # unpinned binary's metrics sit well inside the tolerance window.
        drifted = dict(OVERALL)
        drifted["ndcg@10"] = OVERALL["ndcg@10"] + 1e-3
        completed = self.gate(
            multilanguage_baselines(),
            multilanguage_results(binary_sha256=OTHER_SHA, overall=drifted),
        )
        self.assertEqual(completed.returncode, 3)
        self.assertIn("BUILD IDENTITY MISMATCH", completed.stderr)

    def test_unknown_binary_improving_every_floor_still_fails_identity(self) -> None:
        better = {metric: value + 0.1 for metric, value in OVERALL.items()}
        completed = self.gate(
            multilanguage_baselines(),
            multilanguage_results(binary_sha256=OTHER_SHA, overall=better),
        )
        self.assertEqual(completed.returncode, 3)
        self.assertIn("BUILD IDENTITY MISMATCH", completed.stderr)

    def test_results_without_recorded_identity_fail_closed(self) -> None:
        completed = self.gate(
            multilanguage_baselines(), multilanguage_results(binary_sha256=None)
        )
        self.assertEqual(completed.returncode, 3)
        self.assertIn("no binary_sha256", completed.stderr)

    def test_baselines_without_pins_fail_closed(self) -> None:
        completed = self.gate(
            multilanguage_baselines(binary_identities=[]),
            multilanguage_results(),
        )
        self.assertEqual(completed.returncode, 3)
        self.assertIn("pin no build identity", completed.stderr)

    def test_baselines_without_provenance_fail_closed(self) -> None:
        baselines = multilanguage_baselines()
        del baselines["provenance"]
        completed = self.gate(baselines, multilanguage_results())
        self.assertEqual(completed.returncode, 3)
        self.assertIn("no provenance block", completed.stderr)

    def test_pinned_model_mismatch_fails_identity(self) -> None:
        results = multilanguage_results()
        results["provenance"]["model"] = "local/something-else"
        completed = self.gate(multilanguage_baselines(), results)
        self.assertEqual(completed.returncode, 3)
        self.assertIn("model", completed.stderr)

    def test_per_fixture_resolved_model_pin_is_enforced(self) -> None:
        baselines = multilanguage_baselines()
        baselines["fixtures"][FIXTURE]["resolved_model"] = "local/gte-x"
        results = multilanguage_results()
        results["provenance"]["resolved_model"] = "local/gte-y"
        completed = self.gate(baselines, results)
        self.assertEqual(completed.returncode, 3)
        self.assertIn("resolved_model", completed.stderr)

    def test_matching_hash_with_unpinned_model_fields_passes(self) -> None:
        # Pins name only the closure they assert: no model pinned on the
        # identity entry and no per-fixture resolved_model pin means the
        # recorded model fields are provenance, not enforcement.
        results = multilanguage_results()
        results["provenance"]["resolved_model"] = "local/anything"
        completed = self.gate(multilanguage_baselines(), results)
        self.assertEqual(completed.returncode, 0, completed.stderr)


class GoLaneIdentityTest(GateCase):
    def gate(self, baselines: dict, results: dict):
        return self.run_gate(
            "check_baselines.py",
            "--baselines", str(self.write("b.json", baselines)),
            "--lane", "retrieval",
            "--fixture", FIXTURE,
            "--results", str(self.write("r.json", results)),
        )

    def test_pinned_binary_passes_unchanged(self) -> None:
        completed = self.gate(go_baselines(), go_results())
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertIn("OK:", completed.stdout)

    def test_unknown_binary_fails_as_identity(self) -> None:
        completed = self.gate(go_baselines(), go_results(binary_sha256=OTHER_SHA))
        self.assertEqual(completed.returncode, 3)
        self.assertIn("BUILD IDENTITY MISMATCH", completed.stderr)
        self.assertNotIn("QUALITY REGRESSION", completed.stderr)

    def test_missing_pins_fail_closed(self) -> None:
        completed = self.gate(go_baselines(binary_identities=[]), go_results())
        self.assertEqual(completed.returncode, 3)
        self.assertIn("pin no build identity", completed.stderr)

    def test_graph_lane_ignores_identity(self) -> None:
        # The graph lane is byte-reproducible and carries no binary pin, so
        # results without any provenance block must behave exactly as today.
        baselines = go_baselines()
        baselines["fixtures"][FIXTURE]["graph"] = {
            "edge_count": 1,
            "verdicts": {"CONFIRMED": 1},
            "failure_modes": {},
            "direction_flips": 0,
            "compiler_truth_pairs": 1,
            "compiler_pairs_present": 1,
            "compiler_pairs_missed": [],
            "resolved_pending_split": {"pending": 0, "resolved": 1},
            "confirmed_pairs": [[["a.go", "A"], ["a.go", "B"]]],
            "refuted_pairs": [],
            "pending_externals": [],
        }
        results = {
            "edge_count": 1,
            "verdicts": {"CONFIRMED": 1},
            "failure_modes": {},
            "direction_flips": 0,
            "compiler_truth_pairs": 1,
            "compiler_pairs_present": 1,
            "compiler_pairs_missed": [],
            "resolved_pending_split": {"pending": 0, "resolved": 1},
            "confirmed_pairs": [[["a.go", "A"], ["a.go", "B"]]],
            "refuted_pairs": [],
            "pending_externals": [],
        }
        completed = self.run_gate(
            "check_baselines.py",
            "--baselines", str(self.write("b.json", baselines)),
            "--lane", "graph",
            "--fixture", FIXTURE,
            "--results", str(self.write("r.json", results)),
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertIn("graph lane matches baselines.json exactly", completed.stdout)


class IdentityProblemsUnitTest(unittest.TestCase):
    def test_is_sha256(self) -> None:
        self.assertTrue(is_sha256("a" * 64))
        self.assertTrue(is_sha256("A" * 64))
        self.assertFalse(is_sha256("a" * 63))
        self.assertFalse(is_sha256("z" * 64))
        self.assertFalse(is_sha256(None))
        self.assertFalse(is_sha256(123))

    def test_malformed_pin_entries_are_reported(self) -> None:
        pinned = {
            "binary_identities": [
                {"label": "no-hash"},
                "not-an-object",
                {"label": "ok", "binary_sha256": PINNED_SHA},
            ]
        }
        problems = identity_problems(
            pinned, {"binary_sha256": PINNED_SHA}, "ctx"
        )
        self.assertEqual(len(problems), 2)
        self.assertTrue(all("binary_sha256" in p or "not an object" in p for p in problems))

    def test_all_pins_malformed_fails_without_run_check(self) -> None:
        pinned = {"binary_identities": [{"label": "no-hash"}]}
        problems = identity_problems(pinned, {"binary_sha256": PINNED_SHA}, "ctx")
        self.assertEqual(len(problems), 1)

    def test_device_mismatch_on_matching_hash(self) -> None:
        pinned = {
            "binary_identities": [
                {"label": "cpu-pin", "binary_sha256": PINNED_SHA, "device": "cpu"}
            ]
        }
        problems = identity_problems(
            pinned, {"binary_sha256": PINNED_SHA, "device": "metal"}, "ctx"
        )
        self.assertEqual(len(problems), 1)
        self.assertIn("device", problems[0])

    def test_duplicate_matching_entries_all_enforced(self) -> None:
        pinned = {
            "binary_identities": [
                {"label": "a", "binary_sha256": PINNED_SHA, "device": "cpu"},
                {"label": "b", "binary_sha256": PINNED_SHA, "device": "cpu"},
            ]
        }
        self.assertEqual(
            identity_problems(
                pinned, {"binary_sha256": PINNED_SHA, "device": "cpu"}, "ctx"
            ),
            [],
        )

    def test_same_hash_sibling_entries_do_not_require_both_devices(self) -> None:
        # Allowlist semantics: one entry fully matching is enough. A cpu run
        # must not be rejected by a metal sibling pin for the same binary.
        pinned = {
            "binary_identities": [
                {"label": "cpu", "binary_sha256": PINNED_SHA, "device": "cpu"},
                {"label": "metal", "binary_sha256": PINNED_SHA, "device": "metal"},
            ]
        }
        self.assertEqual(
            identity_problems(
                pinned, {"binary_sha256": PINNED_SHA, "device": "cpu"}, "ctx"
            ),
            [],
        )

    def test_no_same_hash_entry_fully_matches_reports_every_entry(self) -> None:
        pinned = {
            "binary_identities": [
                {"label": "cpu", "binary_sha256": PINNED_SHA, "device": "cpu"},
                {"label": "metal", "binary_sha256": PINNED_SHA, "device": "metal"},
            ]
        }
        problems = identity_problems(
            pinned, {"binary_sha256": PINNED_SHA, "device": "webgpu"}, "ctx"
        )
        self.assertEqual(len(problems), 2)
        self.assertTrue(any("'cpu'" in p for p in problems))
        self.assertTrue(any("'metal'" in p for p in problems))

    def test_malformed_sibling_pin_still_fails_closed(self) -> None:
        # A fully matching entry does not excuse a malformed pin in the same
        # file: a broken baselines file stays an identity failure (exit 3).
        pinned = {
            "binary_identities": [
                {"label": "broken"},
                {"label": "ok", "binary_sha256": PINNED_SHA, "device": "cpu"},
            ]
        }
        problems = identity_problems(
            pinned, {"binary_sha256": PINNED_SHA, "device": "cpu"}, "ctx"
        )
        self.assertEqual(len(problems), 1)
        self.assertIn("binary_sha256", problems[0])


class RecordedModelIdentityTest(unittest.TestCase):
    def write_manifest(self, model: object) -> pathlib.Path:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        manifest = pathlib.Path(tmp.name) / "manifest.json"
        manifest.write_text(
            json.dumps({"embeddings": [{"model": model}]}), encoding="utf-8"
        )
        return manifest

    def test_full_identity_is_recorded(self) -> None:
        manifest = self.write_manifest(
            {
                "provider": "local",
                "name": "gte-modernbert-base",
                "backend": "onnx-cpu/ort-1.22.0",
                "dtype": "q8",
            }
        )
        self.assertEqual(
            recorded_model_identity(manifest),
            {
                "resolved_model": "local/gte-modernbert-base",
                "model_backend": "onnx-cpu/ort-1.22.0",
                "model_dtype": "q8",
            },
        )

    def test_name_without_provider(self) -> None:
        manifest = self.write_manifest({"name": "solo"})
        self.assertEqual(
            recorded_model_identity(manifest), {"resolved_model": "solo"}
        )

    def test_missing_manifest_returns_empty(self) -> None:
        missing = pathlib.Path("/nonexistent/manifest.json")
        self.assertEqual(recorded_model_identity(missing), {})

    def test_malformed_embeddings_do_not_crash(self) -> None:
        for model in (None, "a-string", 42):
            self.assertEqual(
                recorded_model_identity(self.write_manifest(model)), {}
            )

    def test_runners_record_the_keys_pins_can_enforce(self) -> None:
        # Parse the provenance dicts the two runners actually assemble from
        # their sources, so a runner regression (e.g. recording
        # requested_device again, or dropping the manifest identity spread)
        # fails here instead of first failing a pinned CI lane.
        import re

        go = (HERE / "run_qeval.py").read_text(encoding="utf-8")
        go_block = re.search(r"provenance = \{(.*?)\n    \}", go, re.DOTALL)
        self.assertIsNotNone(go_block)
        self.assertIn('"model": args.model or "auto"', go_block.group(1))
        self.assertIn('"device": args.device', go_block.group(1))
        self.assertIn("**recorded_model_identity(", go_block.group(1))

        multi = (HERE / "run_qeval_multilanguage.py").read_text(encoding="utf-8")
        multi_block = re.search(r'"provenance": \{(.*?)\n        \}', multi, re.DOTALL)
        self.assertIsNotNone(multi_block)
        self.assertIn('"model": args.model', multi_block.group(1))
        self.assertIn('"resolved_model": resolved_model(root)', multi_block.group(1))
        self.assertIn('"device": "cpu"', multi_block.group(1))
        self.assertIn("**model_identity,", multi_block.group(1))


class CompareRankedSetsTest(GateCase):
    def payload(self, rankings: dict, sha: str = "d" * 64) -> dict:
        return {
            "fixture_id": FIXTURE,
            "provenance": {"binary_sha256": sha, "resolved_model": "local/m"},
            "per_query": [
                {"id": query_id, "results": [{"unit_id": unit} for unit in units]}
                for query_id, units in rankings.items()
            ],
        }

    def compare(self, left: dict, right: dict):
        return self.run_gate(
            "compare_ranked_sets.py",
            str(self.write("left.json", left)),
            str(self.write("right.json", right)),
        )

    def test_identical_rankings_pass(self) -> None:
        rankings = {"q1": ["a.py::A", "a.py::B"], "q2": ["a.py::B"]}
        completed = self.compare(self.payload(rankings), self.payload(rankings, "e" * 64))
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertIn("identical", completed.stdout)

    def test_reordered_query_fails_and_names_the_swap(self) -> None:
        completed = self.compare(
            self.payload({"q1": ["a.py::A", "a.py::B"]}),
            self.payload({"q1": ["a.py::B", "a.py::A"]}),
        )
        self.assertEqual(completed.returncode, 1)
        self.assertIn("REORDERED", completed.stdout)
        self.assertIn("swapped: a.py::A <-> a.py::B", completed.stdout)
        self.assertIn("top-1 flip", completed.stdout)

    def test_missing_query_fails(self) -> None:
        completed = self.compare(
            self.payload({"q1": ["a.py::A"], "q2": ["a.py::B"]}),
            self.payload({"q1": ["a.py::A"]}),
        )
        self.assertEqual(completed.returncode, 1)
        self.assertIn("query sets differ", completed.stderr)

    def test_fixture_mismatch_is_an_input_error(self) -> None:
        other = self.payload({"q1": ["a.py::A"]})
        other["fixture_id"] = "other-fixture"
        completed = self.compare(self.payload({"q1": ["a.py::A"]}), other)
        self.assertEqual(completed.returncode, 2)

    def test_runs_query_payload_path_is_supported(self) -> None:
        # run_qeval.py writes normalized-runs.json with runs[0].queries; the
        # runs path is a documented input and must compare correctly.
        def runs_payload(rankings: dict) -> dict:
            return {
                "fixture_id": FIXTURE,
                "runs": [{
                    "queries": [
                        {
                            "id": query_id,
                            "results": [{"unit_id": unit} for unit in units],
                        }
                        for query_id, units in rankings.items()
                    ]
                }],
            }

        identical = self.compare(
            runs_payload({"q1": ["a.py::A", "a.py::B"]}),
            runs_payload({"q1": ["a.py::A", "a.py::B"]}),
        )
        self.assertEqual(identical.returncode, 0, identical.stderr)

        reordered = self.compare(
            runs_payload({"q1": ["a.py::A", "a.py::B"]}),
            runs_payload({"q1": ["a.py::B", "a.py::A"]}),
        )
        self.assertEqual(reordered.returncode, 1)
        self.assertIn("REORDERED", reordered.stdout)

    def test_unreadable_or_non_object_payload_exits_2(self) -> None:
        invalid = self.root / "invalid.json"
        invalid.write_text("{not json", encoding="utf-8")
        completed = self.run_gate(
            "compare_ranked_sets.py",
            str(invalid),
            str(self.write("right.json", self.payload({"q1": ["a.py::A"]}))),
        )
        self.assertEqual(completed.returncode, 2)
        self.assertIn("INPUT ERROR", completed.stderr)

        not_object = self.write("array.json", [])
        completed = self.run_gate(
            "compare_ranked_sets.py",
            str(not_object),
            str(self.write("right.json", self.payload({"q1": ["a.py::A"]}))),
        )
        self.assertEqual(completed.returncode, 2)

    def test_malformed_payload_shapes_exit_2(self) -> None:
        good = self.payload({"q1": ["a.py::A"]})
        shapes = {
            "missing queries": {"fixture_id": FIXTURE, "runs": [{}]},
            "empty runs": {"fixture_id": FIXTURE, "runs": []},
            "non-object run": {"fixture_id": FIXTURE, "runs": [42]},
            "per_query not a list": {"fixture_id": FIXTURE, "per_query": "x"},
            "row not an object": {"fixture_id": FIXTURE, "per_query": [42]},
            "row missing id": {
                "fixture_id": FIXTURE,
                "per_query": [{"results": []}],
            },
            "row missing results": {
                "fixture_id": FIXTURE,
                "per_query": [{"id": "q1"}],
            },
            "missing fixture_id on one side": {"per_query": []},
            "duplicate query id": {
                "fixture_id": FIXTURE,
                "per_query": [
                    {"id": "q1", "results": []},
                    {"id": "q1", "results": []},
                ],
            },
            "malformed hit": {
                "fixture_id": FIXTURE,
                "per_query": [{"id": "q1", "results": ["a.py::A"]}],
            },
            "hit without unit_id": {
                "fixture_id": FIXTURE,
                "per_query": [{"id": "q1", "results": [{"rank": 1}]}],
            },
        }
        for name, bad in shapes.items():
            with self.subTest(name=name):
                completed = self.compare(bad, good)
                self.assertEqual(completed.returncode, 2, completed.stderr)
                self.assertIn("INPUT ERROR", completed.stderr)

    def test_both_payloads_missing_fixture_id_exit_2(self) -> None:
        # The bug this guards: two payloads that BOTH omit fixture_id used to
        # compare as parity (None == None) and could report identical.
        no_fixture = {
            "per_query": [{"id": "q1", "results": [{"unit_id": "a.py::A"}]}]
        }
        completed = self.compare(no_fixture, no_fixture)
        self.assertEqual(completed.returncode, 2)
        self.assertIn("fixture_id", completed.stderr)

    def test_empty_query_sets_exit_2(self) -> None:
        empty = self.payload({})
        both_empty = self.compare(empty, self.payload({}, "e" * 64))
        self.assertEqual(both_empty.returncode, 2)
        self.assertIn("no queries to compare", both_empty.stderr)

        one_side = self.compare(empty, self.payload({"q1": ["a.py::A"]}))
        self.assertEqual(one_side.returncode, 2)
        self.assertIn("one side has no queries", one_side.stderr)


if __name__ == "__main__":
    unittest.main()
