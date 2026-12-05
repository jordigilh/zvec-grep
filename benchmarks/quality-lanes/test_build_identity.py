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
import hashlib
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
    model_cache_identity,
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
    def write_manifest(self, embedding: object) -> pathlib.Path:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        manifest = pathlib.Path(tmp.name) / "manifest.json"
        manifest.write_text(
            json.dumps({"embeddings": [embedding]}), encoding="utf-8"
        )
        return manifest

    def test_full_identity_is_recorded(self) -> None:
        # The real serialized shape: backend/dtype are siblings of model in
        # embeddings[0] (workspace/manifest.rs round-trip test). Reading
        # them from the model sub-dict is the bug that made ubuntu runs
        # record model_backend: None.
        manifest = self.write_manifest(
            {
                "model": {"provider": "local", "name": "gte-modernbert-base"},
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

    def test_backend_without_model_is_still_recorded(self) -> None:
        # backend/dtype are read independently of the model sub-dict: a
        # manifest missing the model block still names its runtime.
        manifest = self.write_manifest(
            {"backend": "llama-cpp-cpu", "dtype": "q8_0"}
        )
        self.assertEqual(
            recorded_model_identity(manifest),
            {"model_backend": "llama-cpp-cpu", "model_dtype": "q8_0"},
        )

    def test_legacy_shape_does_not_fabricate_backend(self) -> None:
        # backend inside the model sub-dict is a shape the engine never
        # writes; it must not be read (the round-1 review killed the
        # fictional-shape fallback).
        manifest = self.write_manifest(
            {
                "model": {
                    "provider": "local",
                    "name": "gte-modernbert-base",
                    "backend": "onnx-cpu/ort-1.22.0",
                }
            }
        )
        self.assertEqual(
            recorded_model_identity(manifest),
            {"resolved_model": "local/gte-modernbert-base"},
        )

    def test_name_without_provider(self) -> None:
        manifest = self.write_manifest(
            {"model": {"name": "solo"}}
        )
        self.assertEqual(
            recorded_model_identity(manifest), {"resolved_model": "solo"}
        )

    def test_missing_manifest_returns_empty(self) -> None:
        missing = pathlib.Path("/nonexistent/manifest.json")
        self.assertEqual(recorded_model_identity(missing), {})

    def test_malformed_embeddings_do_not_crash(self) -> None:
        for embedding in (None, "a-string", 42, [], {}):
            self.assertEqual(
                recorded_model_identity(self.write_manifest(embedding)), {}
            )

    def test_runners_record_the_keys_pins_can_enforce(self) -> None:
        # Parse the provenance dicts the two runners actually assemble from
        # their sources, so a runner regression (e.g. recording
        # requested_device again, dropping the manifest identity spread, or
        # losing the model-cache closure) fails here instead of first
        # failing a pinned CI lane.
        import re

        go = (HERE / "run_qeval.py").read_text(encoding="utf-8")
        go_block = re.search(r"provenance = \{(.*?)\n    \}", go, re.DOTALL)
        self.assertIsNotNone(go_block)
        self.assertIn('"model": args.model or "auto"', go_block.group(1))
        self.assertIn('"device": args.device', go_block.group(1))
        self.assertIn("**manifest_identity,", go_block.group(1))
        self.assertIn("**model_identity,", go_block.group(1))

        multi = (HERE / "run_qeval_multilanguage.py").read_text(encoding="utf-8")
        multi_block = re.search(r'"provenance": \{(.*?)\n        \}', multi, re.DOTALL)
        self.assertIsNotNone(multi_block)
        self.assertIn('"model": args.model', multi_block.group(1))
        self.assertIn('"resolved_model": resolved_model(root)', multi_block.group(1))
        self.assertIn('"device": "cpu"', multi_block.group(1))
        self.assertIn("**model_identity,", multi_block.group(1))
        self.assertIn("**cache_identity,", multi_block.group(1))


class ModelCacheIdentityTest(unittest.TestCase):
    """The model artifact closure (issue #127 item 3).

    Business behavior: a pin can name the exact model files that produced
    the floors. The matcher must find exactly one model-root candidate for
    every layout the CI lanes resolve, never hash auxiliary state, and stay
    absent (fail open, candidates recorded) when it cannot identify the
    model uniquely.
    """

    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.cache = pathlib.Path(self.tmp.name) / "model-cache"
        self.cache.mkdir()

    def write(self, relative: str, content: bytes = b"x") -> pathlib.Path:
        path = self.cache / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(content)
        return path

    def test_transformers_layout_unique_match(self) -> None:
        # The real transformers layout: <owner>/<repo>/<revision>/ with the
        # onnx weights in a subdirectory that folds into the root digest.
        self.write("Alibaba-NLP/gte-modernbert-base/e7f32e/config.json", b"c")
        self.write("Alibaba-NLP/gte-modernbert-base/e7f32e/tokenizer.json", b"t")
        self.write(
            "Alibaba-NLP/gte-modernbert-base/e7f32e/onnx/model_q4.onnx", b"m"
        )
        self.write(
            "Alibaba-NLP/gte-modernbert-base/e7f32e/.zvec-grep-artifacts-x.complete",
            b"marker",
        )
        identity = model_cache_identity(self.cache, "local/gte-modernbert-base")
        self.assertIn("model_artifacts_sha256", identity)
        # The onnx/ subdirectory is part of the root's union digest (under
        # the revision directory), and the dot-prefixed completion marker is
        # never hashed.
        self.assertEqual(
            [a["path"] for a in identity["model_artifacts"]],
            [
                "e7f32e/config.json",
                "e7f32e/onnx/model_q4.onnx",
                "e7f32e/tokenizer.json",
            ],
        )
        self.assertEqual(
            identity["model_artifacts_sha256"],
            hashlib.sha256(
                json.dumps(
                    identity["model_artifacts"],
                    sort_keys=True,
                    separators=(",", ":"),
                ).encode("utf-8")
            ).hexdigest(),
        )

    def test_flat_llama_cpp_file_matches_case_insensitively(self) -> None:
        self.write("hf_Qwen_Qwen3-Embedding-0.6B-Q8_0.gguf", b"gguf")
        identity = model_cache_identity(self.cache, "local/qwen3-embedding-0.6b")
        self.assertIn("model_artifacts_sha256", identity)
        self.assertEqual(len(identity["model_artifacts"]), 1)
        self.assertEqual(
            identity["model_artifacts"][0]["path"],
            "hf_Qwen_Qwen3-Embedding-0.6B-Q8_0.gguf",
        )

    def test_model2vec_dashed_repo_matches(self) -> None:
        self.write("model2vec/minishlab--potion-retrieval-32M/rev1/model.safetensors")
        identity = model_cache_identity(self.cache, "local/potion-retrieval-32m")
        self.assertIn("model_artifacts_sha256", identity)

    def test_accumulated_four_model_cache_is_unambiguous(self) -> None:
        # The CI multilanguage cache holds all four lane models; each bare
        # name must match exactly its own artifacts.
        self.write("Alibaba-NLP/gte-modernbert-base/rev/onnx/model_q4.onnx")
        self.write("Xenova/multilingual-e5-small/rev/onnx/model_quantized.onnx")
        self.write("jinaai/jina-embeddings-v2-base-code/rev/onnx/model.onnx")
        self.write("hf_Qwen_Qwen3-Embedding-0.6B-Q8_0.gguf")
        for name in (
            "local/gte-modernbert-base",
            "local/multilingual-e5-small",
            "local/jina-embeddings-v2-base-code",
            "local/qwen3-embedding-0.6b",
        ):
            with self.subTest(model=name):
                identity = model_cache_identity(self.cache, name)
                self.assertIn("model_artifacts_sha256", identity, identity)

    def test_zero_match_records_candidates_and_stays_absent(self) -> None:
        self.write("hotchpotch/bekko-static-embedding-v1/rev/onnx/model.onnx")
        identity = model_cache_identity(self.cache, "local/bekko-256-int8")
        self.assertNotIn("model_artifacts_sha256", identity)
        self.assertEqual(identity.get("model_artifacts_candidates"), [])

    def test_multiple_matches_stay_absent_with_candidates(self) -> None:
        # A dev cache holding both MiniLM repos (or HF plus a ModelScope
        # fallback for one model) is ambiguous: fail open, record why.
        self.write("onnx-community/all-MiniLM-L6-v2-ONNX/rev/onnx/model.onnx")
        self.write("sentence-transformers/all-MiniLM-L6-v2/rev/model.safetensors")
        identity = model_cache_identity(self.cache, "local/all-minilm-l6-v2")
        self.assertNotIn("model_artifacts_sha256", identity)
        self.assertEqual(len(identity["model_artifacts_candidates"]), 2)

    def test_modelscope_fallback_alone_matches(self) -> None:
        self.write("modelscope/iic--gte-modernbert-base/rev/onnx/model.onnx")
        identity = model_cache_identity(self.cache, "local/gte-modernbert-base")
        self.assertIn("model_artifacts_sha256", identity)

    def test_missing_cache_or_model_returns_empty(self) -> None:
        self.assertEqual(model_cache_identity(self.cache, None), {})
        # An existing but empty cache records that no candidate was found —
        # the miss is visible, not guessed.
        self.assertEqual(
            model_cache_identity(self.cache, "local/gte-modernbert-base"),
            {"model_artifacts_candidates": []},
        )
        missing = self.cache / "does-not-exist"
        self.assertEqual(model_cache_identity(missing, "local/x"), {})

    def test_dot_files_and_dirs_are_never_candidates_or_hashed(self) -> None:
        self.write(".zvec-grep-artifacts-abc.lock/.owner-1", b"owner")
        self.write("Alibaba-NLP/gte-modernbert-base/rev/config.json", b"c")
        self.write("Alibaba-NLP/gte-modernbert-base/rev/.hidden", b"h")
        identity = model_cache_identity(self.cache, "local/gte-modernbert-base")
        self.assertEqual(
            [a["path"] for a in identity["model_artifacts"]], ["rev/config.json"]
        )

    def test_files_under_dot_directories_are_not_hashed(self) -> None:
        # Auxiliary state can sit in a dot-prefixed directory anywhere
        # beneath the model root; only the basename filter would miss it.
        self.write("Alibaba-NLP/gte-modernbert-base/rev/onnx/model_q4.onnx", b"m")
        self.write("Alibaba-NLP/gte-modernbert-base/rev/.staging/model.onnx", b"s")
        identity = model_cache_identity(self.cache, "local/gte-modernbert-base")
        self.assertEqual(
            [a["path"] for a in identity["model_artifacts"]],
            ["rev/onnx/model_q4.onnx"],
        )

    def test_broken_symlink_matching_the_name_is_a_visible_miss(self) -> None:
        # A dangling symlink whose name matches the bare model name must be
        # a provenance miss, not an unhandled FileNotFoundError in the runner.
        dangling = self.cache / "hf_Qwen_Qwen3-Embedding-0.6B-Q8_0.gguf"
        dangling.symlink_to(self.cache / "nowhere")
        identity = model_cache_identity(self.cache, "local/qwen3-embedding-0.6b")
        self.assertNotIn("model_artifacts_sha256", identity)
        self.assertEqual(
            identity.get("model_artifacts_candidates"),
            [{"path": "hf_Qwen_Qwen3-Embedding-0.6B-Q8_0.gguf", "kind": "file"}],
        )

    def test_per_file_hash_is_content_addressed(self) -> None:
        self.write("Xenova/multilingual-e5-small/rev/tokenizer.json", b"payload")
        identity = model_cache_identity(self.cache, "local/multilingual-e5-small")
        artifact = identity["model_artifacts"][0]
        self.assertEqual(
            artifact["sha256"], hashlib.sha256(b"payload").hexdigest()
        )
        self.assertEqual(artifact["bytes"], 7)


class FixturePinTest(GateCase):
    """Per-fixture closure pins (issue #127 item 3, review rounds 1+2).

    model_backend, model_dtype and model_artifacts_sha256 vary per fixture
    under one binary, so they are pinned per fixture and fail as identity
    (exit 3), never as a metric regression.
    """

    def gate(self, baselines: dict, results: dict):
        return self.run_gate(
            "check_baselines_multilanguage.py",
            "--baselines", str(self.write("b.json", baselines)),
            "--fixture", FIXTURE,
            "--results", str(self.write("r.json", results)),
        )

    def pin(self, **pins) -> dict:
        baselines = multilanguage_baselines()
        baselines["fixtures"][FIXTURE].update(pins)
        return baselines

    def test_model_backend_pin_mismatch_fails_identity(self) -> None:
        results = multilanguage_results()
        results["provenance"]["model_backend"] = "llama-cpp-cpu"
        completed = self.gate(
            self.pin(model_backend="onnx-cpu/ort-1.28.0"), results
        )
        self.assertEqual(completed.returncode, 3)
        self.assertIn("BUILD IDENTITY MISMATCH", completed.stderr)
        self.assertIn("model_backend", completed.stderr)
        self.assertNotIn("REGRESSION", completed.stderr)

    def test_model_backend_pin_match_passes(self) -> None:
        results = multilanguage_results()
        results["provenance"]["model_backend"] = "onnx-cpu/ort-1.28.0"
        completed = self.gate(
            self.pin(model_backend="onnx-cpu/ort-1.28.0"), results
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)

    def test_model_dtype_pin_mismatch_fails_identity(self) -> None:
        results = multilanguage_results()
        results["provenance"]["model_dtype"] = "q4"
        completed = self.gate(self.pin(model_dtype="q8"), results)
        self.assertEqual(completed.returncode, 3)
        self.assertIn("model_dtype", completed.stderr)

    def test_model_artifacts_pin_mismatch_fails_identity(self) -> None:
        results = multilanguage_results()
        results["provenance"]["model_artifacts_sha256"] = "f" * 64
        completed = self.gate(self.pin(model_artifacts_sha256="a" * 64), results)
        self.assertEqual(completed.returncode, 3)
        self.assertIn("model_artifacts_sha256", completed.stderr)

    def test_model_artifacts_pin_match_passes(self) -> None:
        results = multilanguage_results()
        results["provenance"]["model_artifacts_sha256"] = "f" * 64
        completed = self.gate(self.pin(model_artifacts_sha256="f" * 64), results)
        self.assertEqual(completed.returncode, 0, completed.stderr)

    def test_pins_absent_on_fixture_are_provenance_only(self) -> None:
        # A run recording new keys against fixture entries that pin none of
        # them passes exactly as today (the normal path is unchanged).
        results = multilanguage_results()
        results["provenance"].update(
            {
                "model_backend": "onnx-cpu/ort-1.28.0",
                "model_dtype": "q4",
                "model_artifacts_sha256": "f" * 64,
                "model_artifacts": [{"path": "m.onnx", "sha256": "0" * 64}],
            }
        )
        completed = self.gate(multilanguage_baselines(), results)
        self.assertEqual(completed.returncode, 0, completed.stderr)

    def test_recorded_absence_fails_a_pin_that_expects_a_value(self) -> None:
        # Fail closed: a pinned closure key the runner could not record
        # (absent backend, unmatched model cache) is a mismatch, not a pass.
        results = multilanguage_results()
        completed = self.gate(self.pin(model_backend="onnx-cpu/ort-1.28.0"), results)
        self.assertEqual(completed.returncode, 3)
        self.assertIn("model_backend", completed.stderr)

    def test_go_lane_enforces_the_same_per_fixture_pins(self) -> None:
        baselines = go_baselines()
        baselines["fixtures"][FIXTURE]["model_artifacts_sha256"] = "a" * 64
        results = go_results()
        results["provenance"]["model_artifacts_sha256"] = "f" * 64
        completed = self.run_gate(
            "check_baselines.py",
            "--baselines", str(self.write("b.json", baselines)),
            "--lane", "retrieval",
            "--fixture", FIXTURE,
            "--results", str(self.write("r.json", results)),
        )
        self.assertEqual(completed.returncode, 3)
        self.assertIn("model_artifacts_sha256", completed.stderr)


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


class VerifyOrtLinkageTest(GateCase):
    """The parity job's honesty guard (issue #127 item 2).

    Business behavior: the job must never report a two-linkage-mode
    comparison when both builds are crate-static (or both dynamic, or the
    same file twice) — that would measure one mode against itself.
    """

    def setUp(self) -> None:
        super().setUp()
        self.static = self.root / "zg-static"
        self.static.write_bytes(b"static binary")
        self.dynamic = self.root / "zg-dynamic"
        self.dynamic.write_bytes(b"dynamic binary")

    def verify(self, *args: str):
        return self.run_gate("verify_ort_linkage.py", *args)

    def test_same_file_twice_is_rejected(self) -> None:
        completed = self.verify(str(self.static), str(self.static))
        self.assertEqual(completed.returncode, 1)
        self.assertIn("same binary", completed.stderr)

    def test_missing_binary_is_an_input_error(self) -> None:
        completed = self.verify(str(self.static), str(self.root / "nope"))
        self.assertEqual(completed.returncode, 2)

    def test_non_executable_files_never_report_linkage_ok(self) -> None:
        # Text files are not loadable images. otool tolerates them (empty
        # dependency list) and ldd errors — either way the guard must fail,
        # never report a confirmed linkage difference from garbage input.
        completed = self.verify(str(self.static), str(self.dynamic))
        self.assertNotEqual(completed.returncode, 0)
        self.assertTrue(
            "LINKAGE ERROR" in completed.stderr or "INPUT ERROR" in completed.stderr,
            completed.stderr,
        )

    def test_ldd_lines_detect_the_dynamic_link(self) -> None:
        from verify_ort_linkage import links_onnxruntime

        self.assertTrue(
            links_onnxruntime(
                [
                    "\tlinux-vdso.so.1 (0x00007ffd13c5b000)",
                    "\tlibonnxruntime.so.1 => /lib/x86_64-linux-gnu/libonnxruntime.so.1 (0x00007f...)",
                    "\tlibgcc_s.so.1 => /lib/x86_64-linux-gnu/libgcc_s.so.1 (0x00007f...)",
                ]
            )
        )
        self.assertFalse(
            links_onnxruntime(
                [
                    "\tlinux-vdso.so.1 (0x00007ffd13c5b000)",
                    "\tlibgcc_s.so.1 => /lib/x86_64-linux-gnu/libgcc_s.so.1 (0x00007f...)",
                ]
            )
        )

    def test_otool_lines_detect_the_dynamic_link(self) -> None:
        from verify_ort_linkage import links_onnxruntime

        self.assertTrue(
            links_onnxruntime(
                [
                    "/path/to/zg:",
                    "\t@rpath/libonnxruntime.1.dylib (compatibility version 1.0.0, current version 1.28.0)",
                    "\t/usr/lib/libc++.1.dylib (compatibility version 1.0.0)",
                ]
            )
        )
        self.assertFalse(
            links_onnxruntime(
                [
                    "/path/to/zg:",
                    "\t/usr/lib/libc++.1.dylib (compatibility version 1.0.0)",
                ]
            )
        )

    def test_matching_is_case_insensitive(self) -> None:
        from verify_ort_linkage import links_onnxruntime

        self.assertTrue(links_onnxruntime(["\tlibONNXRuntime.so.1 => /lib (0x0)"]))

    def test_inspected_binary_header_cannot_false_positive(self) -> None:
        # otool's first line names the inspected binary; a binary whose own
        # path contains "libonnxruntime" must not count as a dependency.
        from verify_ort_linkage import links_onnxruntime

        self.assertFalse(
            links_onnxruntime(
                [
                    "/tmp/libonnxruntime-check/zg:",
                    "\t/usr/lib/libc++.1.dylib (compatibility version 1.0.0)",
                ]
            )
        )
        self.assertTrue(
            links_onnxruntime(
                [
                    "/tmp/libonnxruntime-check/zg:",
                    "\t@rpath/libonnxruntime.1.dylib (current version 1.28.0)",
                ]
            )
        )


if __name__ == "__main__":
    unittest.main()
