#!/usr/bin/env python3
"""Build-identity assertions shared by both retrieval quality gates.

The gates pin metric values, but values are only evidence when the artifact
that produced them is the artifact the pin names (issue #127): a rebuilt
binary at the same commit can drift Java nDCG@10 by 6.8e-2 with no retrieval
code change, an order of magnitude past the 2e-3 cross-platform tolerance.
This module therefore answers one question before any metric is compared:
is the run's binary one of the pinned build identities?

A pin lives in the baselines file:

    "provenance": {
      "binary_identities": [
        {
          "label": "macos-native-release",
          "binary_sha256": "<64 hex>",
          "commit": "...",          # optional, provenance only
          "model": "auto",          # optional; enforced when present
          "model_backend": "...",   # optional; enforced when present
          "device": "cpu"           # optional; enforced when present
        }
      ]
    }

The check fails closed: a baselines file without pins, or a results payload
without a recorded binary_sha256, is an identity failure — never a silent
pass. Failures are reported distinctly from metric regressions (the caller
prints a BUILD IDENTITY MISMATCH header and exits 3) so an artifact swap can
never be absorbed by a metric tolerance.

Per-fixture pins (``FIXTURE_PIN_KEYS``: ``resolved_model``,
``model_backend``, ``model_dtype``, ``model_artifacts_sha256``) live in
each fixture's own baselines entry, not in the shared identity list: one
binary serves fixtures whose backends, dtypes and model files all differ,
so those keys can never be pinned per binary. ``model_backend`` embeds
the ONNX Runtime version/linkage via the engine's ``zg-ort-version``
path; ``model_artifacts_sha256`` is the model file digest from
``model_cache_identity`` — together with ``binary_sha256`` they name the
full artifact closure a pin asserts.
"""
from __future__ import annotations

import hashlib
import json
import os
import string
import sys
from pathlib import Path

_HEX_DIGITS = frozenset(string.hexdigits.lower())

# Keys compared between a matched pin entry and the run's recorded
# provenance. Each is enforced only when the pin provides it, so a pin names
# exactly the closure it asserts.
ENFORCED_KEYS = ("model", "model_backend", "model_dtype", "device")


def is_sha256(value: object) -> bool:
    return (
        isinstance(value, str)
        and len(value) == 64
        and set(value.lower()) <= _HEX_DIGITS
    )


def _pinned_summary(entries: list[dict]) -> str:
    return ", ".join(
        f"{entry.get('label', 'unlabelled')}={entry['binary_sha256'][:12]}..."
        for entry in entries
    )


def identity_problems(
    pinned: object, recorded: object, context: str
) -> list[str]:
    """Returns a list of build-identity problems; empty means the run's
    binary is a pinned artifact (and any pinned model/backend fields match).

    ``pinned`` is the baselines file's ``provenance`` object;
    ``recorded`` is the results payload's ``provenance`` object;
    ``context`` names the lane in messages (e.g. the fixture id).
    """
    problems: list[str] = []

    if not isinstance(pinned, dict):
        return [
            f"{context}: baselines record no provenance block, so no build "
            "identity is pinned; add provenance.binary_identities in a "
            "reviewed change"
        ]

    raw_identities = pinned.get("binary_identities")
    if not isinstance(raw_identities, list) or not raw_identities:
        return [
            f"{context}: baselines pin no build identity "
            "(provenance.binary_identities is missing or empty); the metric "
            "floors name no artifact"
        ]

    entries: list[dict] = []
    for index, entry in enumerate(raw_identities):
        if not isinstance(entry, dict):
            problems.append(
                f"{context}: pinned identity [{index}] is not an object"
            )
            continue
        if not is_sha256(entry.get("binary_sha256")):
            problems.append(
                f"{context}: pinned identity "
                f"{entry.get('label', f'[{index}]')!r} has no valid "
                "binary_sha256"
            )
            continue
        entries.append(entry)
    if not entries:
        return problems

    if not isinstance(recorded, dict):
        return problems + [
            f"{context}: results record no provenance block, so the binary "
            "that produced them is unknown (produced by a runner older than "
            "the build-identity gate?)"
        ]

    measured = recorded.get("binary_sha256")
    if not is_sha256(measured):
        return problems + [
            f"{context}: results record no binary_sha256 (got "
            f"{measured!r}); metrics from an unknown artifact are not "
            "evidence against the pinned floors"
        ]

    matched = [entry for entry in entries if entry["binary_sha256"] == measured]
    if not matched:
        problems.append(
            f"{context}: binary sha256 {measured} is not a pinned build "
            f"identity (pinned: {_pinned_summary(entries)})"
        )
        return problems

    # Allowlist semantics: each entry names its own artifact closure, so a run
    # passes when ONE same-hash entry has every field it pins matching. A
    # sibling entry's different device/model pin must not reject the run.
    # ``problems`` already holds malformed-pin findings (reported above), so
    # this is a pass only when that list is empty — a broken baselines file
    # still fails closed.
    def complete_match(entry: dict) -> bool:
        return all(
            entry.get(key) is None or recorded.get(key) == entry.get(key)
            for key in ENFORCED_KEYS
        )

    if any(complete_match(entry) for entry in matched):
        return problems

    for entry in matched:
        label = entry.get("label", "unlabelled")
        for key in ENFORCED_KEYS:
            expected = entry.get(key)
            if expected is None:
                continue
            actual = recorded.get(key)
            if actual != expected:
                problems.append(
                    f"{context}: pinned identity {label!r} records {key} "
                    f"{expected!r}, but the run recorded {actual!r}"
                )
    return problems


def recorded_model_identity(manifest_path) -> dict:
    """The model identity recorded in a workspace index manifest.

    Issue #127: a run's provenance must name the artifact closure that
    produced the metrics — the resolved model (the engine auto-selects when
    no explicit model is requested) plus the backend identity (e.g.
    ``onnx-cpu/ort-1.22.0``, which embeds the ONNX Runtime version reported
    via the ``zg-ort-version`` FFI path) and dtype the engine recorded for
    the built index. The engine serializes ``backend``/``dtype`` as siblings
    of ``model`` in ``embeddings[0]`` (workspace/manifest.rs round-trip
    test); reading them from the ``model`` sub-dict is why earlier runs
    recorded ``model_backend: None``. Absent fields stay absent; the gates
    only enforce what a pin provides. ``manifest_path`` is the
    ``.zvec-grep/manifest.json`` file.
    """
    try:
        payload = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    embeddings = payload.get("embeddings")
    first = embeddings[0] if isinstance(embeddings, list) and embeddings else {}
    if not isinstance(first, dict):
        return {}
    identity: dict = {}
    model = first.get("model")
    if isinstance(model, dict):
        name = model.get("name")
        provider = model.get("provider")
        if name:
            identity["resolved_model"] = f"{provider}/{name}" if provider else name
    for key in ("backend", "dtype"):
        if first.get(key) is not None:
            identity[f"model_{key}"] = first[key]
    return identity


def _sha256_file(path: Path) -> str:
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def model_cache_identity(cache_dir, resolved_model: str | None) -> dict:
    """The model artifact closure of a run, from its model cache.

    Issue #127 item 3: a pin must name the model *files*, not only the model
    name. The runner knows the model cache directory and the resolved model
    (``provider/name``); the engine's cache layout is
    ``<cache>/<owner>/<repo>/<revision>/`` for the download-based backends
    (transformers, mlx, model2vec with dashed repos) and a flat
    cache-root file for llama_cpp (``hf_Qwen_...gguf``). A **model-root
    candidate** is any descendant directory at any depth whose own basename
    contains the bare model name case-insensitively, plus any non-hidden
    regular file whose filename contains it; a candidate's digest is the
    union of all non-hidden files beneath it (the transformers ``onnx/``
    subdirectory folds into its model root). Auxiliary state (completion
    markers, lock directories, owner files) is dot-prefixed and never
    hashed.

    Exactly one candidate → ``model_artifacts_sha256`` (its digest) plus the
    per-file ``model_artifacts`` list. Zero or multiple candidates (a dev
    cache holding two MiniLM repos, or HF plus ModelScope fallback dirs for
    one model) → the key stays absent and ``model_artifacts_candidates``
    records what was found, so the miss is visible instead of guessed. The
    gates only enforce what a pin provides.

    Not covered: backends whose cache path does not contain the bare model
    name (bekko's ``hotchpotch/bekko-static-embedding-v1``); no CI lane
    resolves them.
    """
    identity: dict = {}
    cache = Path(cache_dir)
    if not resolved_model or not cache.is_dir():
        return identity
    bare_name = resolved_model.split("/", 1)[-1].lower()
    if not bare_name:
        return identity

    candidate_dirs: list[Path] = []
    candidate_files: list[Path] = []
    for directory, dirnames, filenames in os.walk(cache):
        dirnames[:] = [name for name in dirnames if not name.startswith(".")]
        for name in dirnames:
            if bare_name in name.lower():
                candidate_dirs.append(Path(directory) / name)
        for name in filenames:
            if name.startswith("."):
                continue
            if bare_name in name.lower():
                candidate_files.append(Path(directory) / name)

    # A directory candidate subsumes any file candidate beneath it (the
    # transformers layout: the repo directory contains every artifact).
    file_candidates = [
        path for path in candidate_files
        if not any(directory == path or directory in path.parents
                   for directory in candidate_dirs)
    ]
    candidates = sorted(
        [(str(path.relative_to(cache)), "dir") for path in candidate_dirs]
        + [(str(path.relative_to(cache)), "file") for path in file_candidates]
    )
    identity["model_artifacts_candidates"] = [
        {"path": path, "kind": kind} for path, kind in candidates
    ]
    if len(candidates) != 1:
        return identity

    root = cache / candidates[0][0]
    if candidates[0][1] == "dir":
        # Files beneath a dot-prefixed directory component are auxiliary
        # state (lock staging, markers), wherever they sit — exclude any
        # relative path with a dot-prefixed part, not just the basename.
        def visible(path: Path) -> bool:
            return path.is_file() and not any(
                part.startswith(".") for part in path.relative_to(root).parts
            )

        files = sorted(path for path in root.rglob("*") if visible(path))
        artifacts = [
            {
                "path": str(path.relative_to(root)),
                "sha256": _sha256_file(path),
                "bytes": path.stat().st_size,
            }
            for path in files
        ]
    else:
        # A flat cache-root file (llama_cpp layout): it is its own artifact.
        # A broken symlink whose name matches must not crash the runner —
        # it is a provenance miss, not a lane failure.
        if not root.is_file():
            return identity
        artifacts = [
            {
                "path": root.name,
                "sha256": _sha256_file(root),
                "bytes": root.stat().st_size,
            }
        ]
    combined = hashlib.sha256(
        json.dumps(artifacts, sort_keys=True, separators=(",", ":")).encode("utf-8")
    ).hexdigest()
    identity["model_artifacts_sha256"] = combined
    identity["model_artifacts"] = artifacts
    return identity


# Per-fixture provenance keys a fixture entry may pin. Each is enforced only
# when the fixture entry provides it, mirroring the historical
# ``resolved_model`` pin: these keys vary per fixture under one binary (the
# multilanguage lane resolves onnx-cpu and llama-cpp backends, q4 and q8
# dtypes, four different model file sets from one ubuntu binary), so they
# cannot live in the shared per-binary ``binary_identities`` allowlist.
FIXTURE_PIN_KEYS = ("resolved_model", "model_backend", "model_dtype",
                    "model_artifacts_sha256")


def fixture_pin_problems(entry: object, recorded: object, context: str) -> list[str]:
    """Identity problems for the per-fixture pins of one lane result.

    ``entry`` is the fixture's block in the baselines file; ``recorded`` is
    the results payload's ``provenance`` object. Every key the entry pins
    must match the run's recorded value; a mismatch is an identity failure
    (the caller exits 3), never a metric regression. Keys the entry does not
    pin are provenance only.
    """
    problems: list[str] = []
    if not isinstance(entry, dict):
        return problems
    for key in FIXTURE_PIN_KEYS:
        expected = entry.get(key)
        if expected is None:
            continue
        actual = recorded.get(key) if isinstance(recorded, dict) else None
        if actual != expected:
            problems.append(
                f"{context}: pinned {key} {expected!r}, but the run "
                f"recorded {actual!r}"
            )
    return problems


def print_identity_failure(problems: list[str], fixture: str) -> None:
    """Prints the distinct BUILD IDENTITY MISMATCH report (exit code 3)."""
    print(f"BUILD IDENTITY MISMATCH on {fixture}:", file=sys.stderr)
    for problem in problems:
        print(f"  {problem}", file=sys.stderr)
    print(
        "The metric comparison was skipped: numbers from an unpinned build "
        "artifact are not evidence against these floors, and the nDCG "
        "tolerance must never absorb an artifact swap. Re-baseline via a "
        "reviewed PR that adds the measured binary_sha256 to "
        "provenance.binary_identities (and re-measures the floors if they "
        "drifted).",
        file=sys.stderr,
    )
