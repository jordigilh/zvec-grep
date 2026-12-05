#!/usr/bin/env python3
"""Verify that two zg builds really differ in ONNX Runtime linkage.

Issue #127 item 2: the rebuild-parity job compares one retrieval lane run
from a crate-static ORT build and one from a dynamically linked ORT build
(same commit, same pinned ort crate — the dynamic linkage comes from
building with ``ORT_LIB_PATH`` + ``ORT_PREFER_DYNAMIC_LINK=1``, which makes
ort-sys link ``-lonnxruntime`` from the provided directory instead of the
downloaded static archive). This tool is the job's honesty guard: it fails
loudly when the two builds do NOT differ in linkage, so the job can never
report a "two linkage modes" comparison that actually measured one mode
twice.

Checks:
  1. the two binaries' sha256 differ (same file twice is not a comparison);
  2. exactly one of the two binaries dynamically links onnxruntime
     (parsed from ``ldd`` on Linux, ``otool -L`` on macOS).

Exit codes: 0 when the linkage difference is confirmed; 1 when it is not
(both static, both dynamic, or identical binaries); 2 on usage or tool
errors (missing binary, ldd/otool failure).

Usage:
  python3 verify_ort_linkage.py <static-zg> <dynamic-zg>
"""
from __future__ import annotations

import argparse
import hashlib
import subprocess
import sys
from pathlib import Path


def binary_sha256(path: Path) -> str:
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def dynamic_dependencies(binary: Path) -> list[str]:
    """The binary's dynamic library dependencies, via ldd (Linux) or
    otool -L (macOS). Raises RuntimeError on tool failure (exit 2)."""
    if sys.platform == "darwin":
        command = ["otool", "-L", str(binary)]
    else:
        command = ["ldd", str(binary)]
    completed = subprocess.run(
        command, capture_output=True, text=True, check=False
    )
    if completed.returncode:
        raise RuntimeError(
            f"{command[0]} failed on {binary}: {completed.stderr.strip()[:500]}"
        )
    return completed.stdout.splitlines()


def links_onnxruntime(dependency_lines: list[str]) -> bool:
    """True when the dependency list names an onnxruntime shared library.

    ldd prints ``libonnxruntime.so.1 => ...``; otool prints install-name
    lines like ``@rpath/libonnxruntime.1.dylib`` and its first line names
    the inspected binary itself (ending in ``:``). The match is on the
    dependency's **basename** — the first whitespace-delimited token of a
    non-header line — so a binary whose own path contains
    ``libonnxruntime`` cannot false-positive via the header, and both
    tool formats share one rule.
    """
    for line in dependency_lines:
        stripped = line.strip()
        if not stripped or stripped.endswith(":"):
            continue  # empty or the inspected-binary header
        token = stripped.split()[0]
        if "libonnxruntime" in Path(token).name.lower():
            return True
    return False


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("static_binary", type=Path, help="crate-static zg build")
    parser.add_argument("dynamic_binary", type=Path, help="dynamic-ORT zg build")
    args = parser.parse_args()

    for path in (args.static_binary, args.dynamic_binary):
        if not path.is_file():
            print(f"INPUT ERROR: {path} is not a file", file=sys.stderr)
            return 2

    static_sha = binary_sha256(args.static_binary)
    dynamic_sha = binary_sha256(args.dynamic_binary)
    if static_sha == dynamic_sha:
        print(
            "LINKAGE ERROR: the two builds are the same binary "
            f"({static_sha}); there is no comparison to make",
            file=sys.stderr,
        )
        return 1

    try:
        static_links = links_onnxruntime(
            dynamic_dependencies(args.static_binary)
        )
        dynamic_links = links_onnxruntime(
            dynamic_dependencies(args.dynamic_binary)
        )
    except RuntimeError as error:
        print(f"INPUT ERROR: {error}", file=sys.stderr)
        return 2

    print(f"static build {args.static_binary}: sha256 {static_sha}, "
          f"dynamic onnxruntime link: {static_links}")
    print(f"dynamic build {args.dynamic_binary}: sha256 {dynamic_sha}, "
          f"dynamic onnxruntime link: {dynamic_links}")

    if static_links and dynamic_links:
        print(
            "LINKAGE ERROR: both builds dynamically link onnxruntime; the "
            "parity job would compare one linkage mode against itself",
            file=sys.stderr,
        )
        return 1
    if not static_links and not dynamic_links:
        print(
            "LINKAGE ERROR: neither build dynamically links onnxruntime "
            "(both crate-static); the parity job would compare one linkage "
            "mode against itself — check that the dynamic build ran with "
            "ORT_LIB_PATH and ORT_PREFER_DYNAMIC_LINK=1",
            file=sys.stderr,
        )
        return 1
    if static_links:
        print(
            "LINKAGE ERROR: the 'static' build dynamically links "
            "onnxruntime and the 'dynamic' build does not — the arguments "
            "are swapped or the builds are mislabelled",
            file=sys.stderr,
        )
        return 1

    print(
        "LINKAGE OK: exactly one build dynamically links onnxruntime; the "
        "parity comparison measures two ORT linkage modes"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
