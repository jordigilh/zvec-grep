#!/usr/bin/env python3
"""OCI artifacts for frozen fixture indexes (issue #116 follow-up).

Builds the zvec index for each fixture x model config and pushes it as an
OCI artifact, so CI can pull a frozen index instead of re-embedding —
making per-model/per-language degradation checks byte-exact across
platforms (the existing lanes tolerate 2e-3 nDCG drift because every
runner re-embeds; a frozen index removes that).

Contract notes:
- A pulled index measures the QUERY path (ranking/fusion/retrieval).
  Ingestion changes are caught by the rebuild-based lane; both together
  cover the full pipeline.
- Engine storage-format changes will make a pulled index unreadable —
  that failure is meaningful (format migration) and is reported loudly.
- Artifacts are addressed by fixture id + model config; the tag records
  the zg source pin so a pulled index is always traceable to the build.

Usage:
  oci_indexes.py push  [--registry ghcr.io/jordigilh/zvec-eval] [--fixtures ...]
  oci_indexes.py pull  --dest <dir> [--registry ...] [--fixtures ...] [--tag ...]
  oci_indexes.py list  [--registry ...]
"""

import argparse
import hashlib
import json
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from collect_zvec import verify_zg_pin  # noqa: E402

EVAL = Path(__file__).resolve().parent.parent
REPO = EVAL.parent.parent
FIXTURES = EVAL.parent / "quality-lanes" / "fixtures"

ALL = ["go-workflow-discovery-v1", "java-workflow-discovery-v1",
       "python-workflow-discovery-v1", "rust-workflow-discovery-v1",
       "typescript-workflow-discovery-v1", "go-inventory-audit-v1",
       "java-inventory-audit-v1", "python-inventory-audit-v1",
       "rust-inventory-audit-v1", "typescript-inventory-audit-v1"]

DEFAULT_REGISTRY = "ghcr.io/jordigilh/zvec-eval"


def repo_for(registry, fx, cfg):
    # completely flat name (no slashes anywhere): the GitHub packages
    # REST API cannot address names containing slashes for visibility
    # changes, so the registry prefix is baked into the repo name
    return f"{registry}-{fx}-{cfg}"


def tag_for():
    combined = json.loads((EVAL / "arms" / "zvec.json").read_text())
    return combined["zg_commit"].split()[0][:12]


def run(cmd, **kw):
    proc = subprocess.run(cmd, capture_output=True, text=True, **kw)
    if proc.returncode != 0:
        sys.exit(f"FAILED: {' '.join(map(str, cmd))}\n{proc.stdout}\n{proc.stderr}")
    return proc.stdout


def copy_sources(fixture_root, manifest, work_root):
    from fnmatch import fnmatch
    import shutil
    include = manifest["source"]["include"]
    exclude = manifest["source"]["exclude"]
    for src in fixture_root.rglob("*"):
        if not src.is_file():
            continue
        rel = str(src.relative_to(fixture_root))
        if not any(fnmatch(rel, p) for p in include):
            continue
        if any(fnmatch(rel, p) for p in exclude):
            continue
        dst = work_root / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)


def build_index(zg, fixture, cfg_name, cfg, model_cache, work_root, ws_name):
    manifest = json.loads((FIXTURES / fixture / "manifest.json").read_text())
    copy_sources(FIXTURES / fixture, manifest, work_root)
    run([zg, "--index", "--name", ws_name,
         "--embedding", cfg["model"], "--model-cache", model_cache,
         "--device", cfg["device"], "--mode", "direct"], cwd=work_root)
    return work_root / ".zvec-grep"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("action", choices=["push", "pull", "list"])
    ap.add_argument("--registry", default=DEFAULT_REGISTRY)
    ap.add_argument("--fixtures", nargs="+", default=ALL)
    ap.add_argument("--configs", nargs="+",
                    default=["default", "model2vec", "best-per-language"])
    ap.add_argument("--zg", default=str(REPO / "rust" / "target" / "release" / "zg"))
    ap.add_argument("--model-cache", default="~/.zvec-grep/models")
    ap.add_argument("--oras", default="oras")
    ap.add_argument("--dest", help="pull destination root")
    ap.add_argument("--tag", help="override the zg-pin tag")
    ap.add_argument("--zg-source-build", action="store_true",
                    help="cross-platform push: verify source pin instead of "
                         "the reference-platform binary sha")
    args = ap.parse_args()

    zg = str(Path(args.zg).resolve())
    model_cache = str(Path(args.model_cache).expanduser().resolve())
    tag = args.tag or tag_for()

    if args.action == "list":
        for fx in args.fixtures:
            for cfg in args.configs:
                repo = repo_for(args.registry, fx, cfg)
                out = subprocess.run([args.oras, "repo", "tags", repo],
                                     capture_output=True, text=True)
                tags = out.stdout.split() if out.returncode == 0 else []
                print(f"{fx}-{cfg}: {tags or '(none)'}")
        return

    if args.action == "push":
        # verify the build before any push (pushed artifacts are externally
        # visible); fail closed on pin mismatch
        combined_for_verify = json.loads((EVAL / "arms" / "zvec.json").read_text())
        verify_arm = {k: v for k, v in combined_for_verify.items() if k != "fixtures"}
        verify_arm.update(combined_for_verify["fixtures"][args.fixtures[0]])
        verify_zg_pin(verify_arm, args.zg, source_build=args.zg_source_build)
        # merge into the existing manifest (preserving untouched entries)
        manifest_file = EVAL / "records" / "oci-index-manifest.json"
        if manifest_file.exists():
            existing = json.loads(manifest_file.read_text()).get("artifacts", {})
        else:
            existing = {}
        manifest = dict(existing)
        combined = json.loads((EVAL / "arms" / "zvec.json").read_text())
        pushed_unrecorded = []
        try:
            for fx in args.fixtures:
                arms = {k: v for k, v in combined.items() if k != "fixtures"}
                arms.update(combined["fixtures"][fx])
                for cfg_name in args.configs:
                    cfg = arms["model_configs"][cfg_name]
                    with tempfile.TemporaryDirectory(prefix="oci-idx-") as tmp:
                        work = Path(tmp) / "w"
                        work.mkdir()
                        ws_name = f"oci-{fx[:12]}-{cfg_name}-{Path(tmp).name}"
                        try:
                            idx = build_index(zg, fx, cfg_name, cfg, model_cache, work,
                                              ws_name)
                            tar = Path(tmp) / "index.tar"
                            run(["tar", "-cf", str(tar), "-C", str(work), ".zvec-grep"])
                            sha = hashlib.sha256(tar.read_bytes()).hexdigest()
                            anno = json.dumps({"fixture": fx, "model_config": cfg_name,
                                               "model": cfg["model"],
                                               "zg_commit": tag,
                                               "index_sha256": sha})
                            repo = repo_for(args.registry, fx, cfg_name)
                            # oras validates relative layer paths against its cwd
                            run([args.oras, "push", f"{repo}:{tag}", "index.tar",
                                 "--annotation",
                                 f"org.opencontainers.image.description={anno}"],
                                cwd=tmp)
                            manifest[f"{fx}-{cfg_name}"] = {"repo": repo, "tag": tag,
                                                             "index_sha256": sha}
                            pushed_unrecorded.append(f"{fx}-{cfg_name}")
                            print(f"pushed {repo}:{tag} ({sha[:12]})")
                        finally:
                            # never leak a workspace registration for a temp root
                            subprocess.run([zg, "--index", "--drop", "--yes", "--mode", "direct"],
                                           cwd=work, capture_output=True)
            (EVAL / "records" / "oci-index-manifest.json").write_text(
                json.dumps({"registry": args.registry, "tag": tag,
                            "artifacts": manifest}, indent=2) + "\n")
            print(f"wrote records/oci-index-manifest.json ({len(manifest)} artifacts)")
            pushed_unrecorded.clear()  # manifest written; all recorded
        except SystemExit:
            if pushed_unrecorded:
                print(f"\nWARNING: {len(pushed_unrecorded)} artifacts were pushed "
                      f"but NOT recorded in the manifest (push failed mid-run):",
                      file=sys.stderr)
                for name in pushed_unrecorded:
                    print(f"  {name}", file=sys.stderr)
                print("Re-run push to record them, or manually verify the registry.",
                      file=sys.stderr)
            raise
        return

    if args.action == "pull":
        if not args.dest:
            sys.exit("--dest is required for pull")
        # the manifest records an index_sha256 per artifact; ghcr tags are
        # mutable, so the recorded hash is the pin (pull-by-digest in
        # effect). Missing manifest or missing entry FAILS CLOSED.
        manifest_file = EVAL / "records" / "oci-index-manifest.json"
        if not manifest_file.exists():
            sys.exit("frozen-index pull requires records/oci-index-manifest.json "
                     "(fail closed); run push first or restore the manifest")
        recorded = json.loads(manifest_file.read_text())["artifacts"]
        dest = Path(args.dest).resolve()
        dest.mkdir(parents=True, exist_ok=True)
        for fx in args.fixtures:
            for cfg_name in args.configs:
                repo = repo_for(args.registry, fx, cfg_name)
                target = dest / f"{fx}-{cfg_name}"
                target.mkdir(parents=True, exist_ok=True)
                run([args.oras, "pull", f"{repo}:{tag}", "-o", str(target)],
                    cwd=target)
                tar = target / "index.tar"
                if not tar.exists():
                    sys.exit(f"pulled artifact for {fx}-{cfg_name} has no index.tar")
                import hashlib as _h
                import tarfile
                actual = _h.sha256(tar.read_bytes()).hexdigest()
                expected = recorded.get(f"{fx}-{cfg_name}", {}).get("index_sha256")
                if not expected:
                    sys.exit(f"frozen-index pin missing for {fx}-{cfg_name} in "
                             f"records/oci-index-manifest.json (fail closed)")
                if actual != expected:
                    sys.exit(f"frozen-index pin mismatch for {fx}-{cfg_name}: "
                             f"records/oci-index-manifest.json pins {expected}, "
                             f"pulled artifact hashes to {actual} "
                             f"(tag {tag} was re-pushed?)")
                # traversal guard: sha is verified, but reject path-absolute
                # or parent-escaping members regardless
                with tarfile.open(tar) as tf:
                    for m in tf.getmembers():
                        if m.name.startswith(("/", "..")) or "/../" in m.name:
                            sys.exit(f"frozen-index tar for {fx}-{cfg_name} has "
                                     f"unsafe member {m.name!r}")
                        if (m.issym() or m.islnk()) and (
                                m.linkname.startswith(("/", ".."))
                                or "/../" in m.linkname):
                            sys.exit(f"frozen-index tar for {fx}-{cfg_name} has "
                                     f"unsafe link member {m.name!r} -> {m.linkname!r}")
                run(["tar", "-xf", str(tar), "-C", str(target)])
                tar.unlink()
                idx = target / ".zvec-grep"
                if not idx.is_dir():
                    sys.exit(f"pulled artifact for {fx}-{cfg_name} has no .zvec-grep")
                print(f"pulled {fx}-{cfg_name} -> {idx} (index sha verified)")


if __name__ == "__main__":
    main()
