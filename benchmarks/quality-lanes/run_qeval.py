#!/usr/bin/env python3
"""Retrieval quality lane: run the zg CLI hybrid search over a locked fixture
and score it against the fixture's adjudicated qrels.

Adapted from the engram upstream-sync Tier-1 qeval runner (2026-11-18) with
repo-relative imports: the scorer and normalization are vendored beside this
script so the fork is self-contained.

The runner copies a fixture's source files into a fresh work root, builds the
index once (refresh=wait warmup), then runs the measured pass with refresh=off
so every query sees the same frozen index. Compact CLI output is normalized to
manifest unit IDs and scored with the frozen evaluate_semantic_search scorer.

Usage:
  python3 run_qeval.py --fixture <fixture-dir> --binary <zg> \
      --work-root <dir> --output <dir> --model-cache <dir>
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from build_identity import (  # noqa: E402
    model_cache_identity,
    recorded_model_identity,
)
from evaluate_semantic_search import evaluate  # noqa: E402
from replay_normalization import (  # noqa: E402
    _unit_spans,
    _zvec_results,
    copy_fixture_sources,
)


def recorded_model_name(root: Path) -> str | None:
    """The model name recorded in the workspace index manifest, if any.

    Bare name without provider: compared against the ``--model`` reference's
    final path segment, matching the historical behavior.
    """
    manifest = root / ".zvec-grep" / "manifest.json"
    try:
        payload = json.loads(manifest.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    embeddings = payload.get("embeddings") or []
    model = embeddings[0].get("model", {}) if embeddings else {}
    return model.get("name")


def run_queries(
    binary: Path, root: Path, queries: list[dict], refresh: str, model_cache: Path,
    device: str = "cpu",
) -> list[dict]:
    rows = []
    for query in queries:
        command = [
            str(binary),
            "--mode", "direct",
            "--refresh", refresh,
            "--limit", "10",
            "--compact",
            "--preview", "full",
            "--model-cache", str(model_cache),
            "--device", device,
            "--hybrid", query["query"],
        ]
        completed = subprocess.run(
            command, cwd=root, capture_output=True, text=True, check=False
        )
        if completed.returncode:
            raise SystemExit(
                f"zg failed for {query['id']}: {completed.stderr.strip()[:2000]}"
            )
        rows.append({
            "id": query["id"],
            "query": query["query"],
            "response": {"stdout": completed.stdout, "stderr": completed.stderr},
        })
    return rows


def _git(cwd: Path, *args: str) -> str | None:
    completed = subprocess.run(
        ["git", "-C", str(cwd), *args], capture_output=True, text=True, check=False
    )
    if completed.returncode:
        return None
    return completed.stdout.strip() or None


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--work-root", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--model-cache",
        type=Path,
        default=Path(os.environ.get("ZVEC_GREP_MODEL_CACHE",
                                    str(Path.home() / ".engram/zvec-grep/model"))),
    )
    # Issue #103: explicit model and device so an opt-in backend (e.g.
    # local/all-minilm-l6-v2-mlx on metal) can be measured on the same
    # fixtures as the CPU rows. Defaults keep the historical behavior.
    parser.add_argument(
        "--model", default=None,
        help="embedding reference to index with (default: engine auto-select)",
    )
    parser.add_argument("--device", default="cpu", help="zg --device value")
    args = parser.parse_args()

    fixture = args.fixture.resolve()
    binary = args.binary.resolve()
    model_cache = args.model_cache.resolve()
    output = args.output
    if output.exists():
        raise SystemExit(f"output directory already exists: {output}")

    manifest = json.loads((fixture / "manifest.json").read_text(encoding="utf-8"))
    truth = json.loads((fixture / "truth.json").read_text(encoding="utf-8"))
    qrels = json.loads((fixture / "qrels.json").read_text(encoding="utf-8"))
    queries = truth["queries"]
    units = _unit_spans(fixture, manifest)

    root = args.work_root.resolve()
    copy_fixture_sources(fixture, manifest, root)

    # Explicit index build when a model is requested: newer binaries require
    # `zg --index --embedding <model>` before any query (mirrors
    # run_qeval_multilanguage.py). A failed build is tolerated only for older
    # binaries; the recorded index identity is verified after the warmup so a
    # tolerated failure cannot silently measure the engine's default model.
    build_stderr = ""
    if args.model:
        build = subprocess.run(
            [
                str(binary),
                "--index",
                "--model-cache", str(model_cache),
                "--device", args.device,
                "--mode", "direct",
                "--embedding", args.model,
            ],
            cwd=root, capture_output=True, text=True, check=False,
        )
        build_stderr = build.stderr.strip()[:2000]

    # Build the index once (refresh wait), then run the measured pass with
    # refresh off so every query sees the same frozen index. If the warmup
    # itself fails after a tolerated build failure, the saved build stderr
    # rides along so the initiating error is not lost.
    try:
        run_queries(binary, root, queries[:1], "wait", model_cache, args.device)
    except SystemExit as warmup_error:
        if build_stderr:
            raise SystemExit(f"{warmup_error}; build stderr: {build_stderr}") from warmup_error
        raise
    if args.model:
        expected_name = args.model.split("/", 1)[-1]
        recorded = recorded_model_name(root)
        if recorded != expected_name:
            detail = f"; build stderr: {build_stderr}" if build_stderr else ""
            raise SystemExit(
                f"index was built with {recorded!r} instead of {args.model!r}{detail}"
            )
    rows = run_queries(binary, root, queries, "off", model_cache, args.device)

    with binary.open("rb") as binary_file:
        binary_sha256 = hashlib.file_digest(binary_file, "sha256").hexdigest()

    normalized_queries = [
        {"id": row["id"], "results": _zvec_results(units, row["response"])}
        for row in rows
    ]
    runs = {
        "schema_version": 1,
        "suite_id": truth["suite_id"],
        "fixture_id": manifest["fixture_id"],
        "source": qrels["source"],
        "result_limit": 10,
        # The requested model and device are recorded so later comparisons do
        # not depend on directory names: the same binary and fixture can
        # produce different rows per selection. The device is the requested
        # one, not a verified execution placement.
        "model": args.model,
        "requested_device": args.device,
        "runs": [{"backend": "zvec-cli-hybrid", "queries": normalized_queries}],
    }
    metrics = evaluate(qrels, runs, cutoff=10)
    # Issue #127: the metrics payload itself carries the run's provenance so
    # the gate can assert build identity. The binary does not embed its build
    # commit, so the checkout that ran the lane is recorded separately and
    # deliberately NOT called the binary's commit.
    checkout = Path(__file__).resolve().parent
    manifest_identity = recorded_model_identity(
        root / ".zvec-grep" / "manifest.json"
    )
    # Issue #127 item 3: the full artifact closure — binary hash, resolved
    # model, ORT backend/version, dtype, and the model files' digest from
    # the run's model cache — so a pin can name everything that produced
    # the metrics.
    model_identity = model_cache_identity(
        model_cache, manifest_identity.get("resolved_model")
    )
    provenance = {
        "binary": str(binary),
        "binary_sha256": binary_sha256,
        "checkout_commit": _git(checkout, "rev-parse", "HEAD"),
        "checkout_branch": _git(checkout, "rev-parse", "--abbrev-ref", "HEAD"),
        "model": args.model or "auto",
        "device": args.device,
        **manifest_identity,
        **model_identity,
    }
    metrics["provenance"] = provenance

    output.mkdir(parents=True)
    (output / "raw-runs.json").write_text(json.dumps({
        "binary_sha256": binary_sha256,
        "root": str(root),
        "model": args.model,
        "requested_device": args.device,
        "queries": rows,
    }, indent=2) + "\n", encoding="utf-8")
    (output / "normalized-runs.json").write_text(json.dumps(runs, indent=2) + "\n", encoding="utf-8")
    (output / "metrics-k10.json").write_text(json.dumps(metrics, indent=2) + "\n", encoding="utf-8")
    overall = metrics["runs"][0]["overall"]
    print(json.dumps({
        "fixture_id": manifest["fixture_id"],
        "binary_sha256": binary_sha256,
        "model": args.model,
        "requested_device": args.device,
        "ndcg@10": overall["ndcg@10"],
        "mrr@10": overall["mrr@10"],
        "recall@10": overall["recall@10"],
        "precision@10": overall["precision@10"],
    }))


if __name__ == "__main__":
    main()
