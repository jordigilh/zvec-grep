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
"""
from __future__ import annotations

import json
import string
import sys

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
    ``onnx-cpu/ort-1.22.0``) and dtype the engine recorded for the built
    index. Absent fields stay absent; the gates only enforce what a pin
    provides. ``manifest_path`` is the ``.zvec-grep/manifest.json`` file.
    """
    try:
        payload = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    embeddings = payload.get("embeddings")
    first = embeddings[0] if isinstance(embeddings, list) and embeddings else {}
    if not isinstance(first, dict):
        return {}
    model = first.get("model")
    if not isinstance(model, dict):
        return {}
    identity: dict = {}
    name = model.get("name")
    provider = model.get("provider")
    if name:
        identity["resolved_model"] = f"{provider}/{name}" if provider else name
    for key in ("backend", "dtype"):
        if model.get(key) is not None:
            identity[f"model_{key}"] = model[key]
    return identity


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
