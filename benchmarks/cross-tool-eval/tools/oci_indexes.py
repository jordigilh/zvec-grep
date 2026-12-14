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
- Artifacts are addressed by fixture id + model config; each reference is
  content-addressed, and the manifest plus annotation record the verified
  zg_commit so a pulled index is always traceable to its build.

Usage:
  oci_indexes.py push  [--registry ghcr.io/jordigilh/zvec-eval] [--fixtures ...]
  oci_indexes.py pull  --dest <dir> [--fixtures ...] [--configs ...]
  oci_indexes.py list  [--registry ...]

Reference model:
- Each pushed artifact is addressed by a content-unique tag
  `<tag-prefix>-<index_sha256[:12]>` (tag prefix: the verified
  zg_commit by default, or a push-only --tag override), so a refresh
  never overwrites the bytes a committed manifest pin points at: a
  failed refresh leaves every previously published pin resolvable
  (immutable-in-effect references). Archives are built reproducibly
  (normalized_tar), so identical index bytes reuse the same reference.
- pull fetches the reference recorded in the manifest entry (never a
  freshly computed tag) and verifies index_sha256 after extraction.
- The manifest records zg_commit ONLY from the verified arm pin; a
  user-supplied --tag is recorded as the registry tag, never as a
  source commit.
"""

import argparse
import hashlib
import json
import shutil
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


def run(cmd, **kw):
    proc = subprocess.run(cmd, capture_output=True, text=True, **kw)
    if proc.returncode != 0:
        sys.exit(f"FAILED: {' '.join(map(str, cmd))}\n{proc.stdout}\n{proc.stderr}")
    return proc.stdout


def copy_sources(fixture_root, manifest, work_root):
    from fnmatch import fnmatch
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


def normalized_tar(base: Path, src: Path, tar_path: Path):
    """Byte-reproducible archive of src under base.

    Sorted members, zeroed mtime/owner, normalized modes, USTAR format:
    identical index bytes always produce the identical archive, so the
    content-addressed reference (index_sha256) is stable across rebuilds.
    """
    import os
    import tarfile
    members = sorted([src] + list(src.rglob("*")),
                     key=lambda p: p.relative_to(base).as_posix())
    with tarfile.open(tar_path, "w", format=tarfile.USTAR_FORMAT) as tf:
        for p in members:
            rel = p.relative_to(base).as_posix()
            if p.is_symlink():
                ti = tarfile.TarInfo(rel)
                ti.type = tarfile.SYMTYPE
                ti.linkname = os.readlink(p)
            elif p.is_dir():
                ti = tarfile.TarInfo(rel + "/")
                ti.type = tarfile.DIRTYPE
                ti.mode = 0o755
            else:
                ti = tarfile.TarInfo(rel)
                ti.size = p.stat().st_size
                # normalized (not preserved): umask differences across
                # rebuild environments must not change the archive bytes
                ti.mode = 0o755 if (p.stat().st_mode & 0o111) else 0o644
            ti.mtime = 0
            ti.uid = 0
            ti.gid = 0
            ti.uname = ""
            ti.gname = ""
            if p.is_symlink() or p.is_dir():
                try:
                    tf.addfile(ti)
                except ValueError as e:
                    sys.exit(f"normalized_tar: member {rel!r} cannot be stored "
                             f"in USTAR format ({e}); engine storage layout "
                             f"changed — extend the archive format reviewed")
            else:
                with p.open("rb") as f:
                    try:
                        tf.addfile(ti, f)
                    except ValueError as e:
                        sys.exit(f"normalized_tar: member {rel!r} cannot be "
                                 f"stored in USTAR format ({e}); engine "
                                 f"storage layout changed — extend the archive "
                                 f"format reviewed")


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
    ap.add_argument("--tag", help="push only: override the registry tag prefix "
                                  "(recorded as a tag, never as a source commit)")
    ap.add_argument("--zg-source-build", action="store_true",
                    help="cross-platform push: verify source pin instead of "
                         "the reference-platform binary sha, and rebuild zg "
                         "from the verified tree in this run")
    args = ap.parse_args()

    zg = str(Path(args.zg).resolve())
    model_cache = str(Path(args.model_cache).expanduser().resolve())

    if args.action == "list":
        # listing needs no tag selection at all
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
        # zg_commit comes ONLY from the verified arm pin; a user-supplied
        # --tag is a registry tag and is never recorded as a source commit
        zg_commit = verify_arm["zg_commit"].split()[0]
        if args.zg_source_build:
            # bind the binary to the verified tree: the pin check below
            # verifies the tree (and, on the reference platform, the binary
            # sha), but not that a pre-existing --zg binary was built from
            # it. Rebuild zg in this run from that tree, then verify the
            # result; a user-supplied --zg override is refused in this
            # mode (fail closed).
            default_zg = (REPO / "rust" / "target" / "release" / "zg")
            if Path(args.zg).resolve() != default_zg.resolve():
                sys.exit("source-build mode builds zg from the verified tree; "
                         "--zg overrides are not accepted in this mode")
            if not shutil.which("cargo"):
                sys.exit("source-build mode requires cargo on PATH to rebuild "
                         "zg from the verified tree (fail closed)")
            # remove any pre-existing binary so cargo cannot skip the build
            # (a stale-fresh binary would otherwise be measured and pushed
            # without ever being rebuilt from the verified tree)
            if default_zg.exists():
                default_zg.unlink()
            # exact CI build command (quality-lanes.yml): --locked so the
            # binary provably corresponds to the verified tree's Cargo.lock;
            # explicit --target-dir so an exported CARGO_TARGET_DIR cannot
            # divert the build away from the verified path
            run(["cargo", "build", "--release", "--locked", "-p", "zg",
                 "--target-dir", str(REPO / "rust" / "target")],
                cwd=REPO / "rust")
            if not default_zg.exists():
                sys.exit("source-build mode: cargo build did not produce "
                         f"{default_zg} (fail closed)")
        # verify AFTER any rebuild, so the recorded binary_sha/pin_mode
        # describe the bytes actually pushed (on the reference platform
        # the sha check then covers the freshly built binary)
        binary_sha, pin_mode = verify_zg_pin(verify_arm, args.zg,
                                             source_build=args.zg_source_build)
        tag = args.tag or zg_commit[:12]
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
                        # stable workspace name: identical index bytes must
                        # produce an identical archive (content-addressed
                        # reference). A name is rejected only while its old
                        # root still exists; temp roots vanish between runs,
                        # so a stale registration fails closed, never
                        # silently collides.
                        ws_name = f"oci-{fx}-{cfg_name}"
                        try:
                            idx = build_index(zg, fx, cfg_name, cfg, model_cache, work,
                                              ws_name)
                            tar = Path(tmp) / "index.tar"
                            normalized_tar(work, work / ".zvec-grep", tar)
                            sha = hashlib.sha256(tar.read_bytes()).hexdigest()
                            # content-unique reference: a refresh never
                            # overwrites the bytes a committed pin points at
                            ref_tag = f"{tag}-{sha[:12]}"
                            anno = json.dumps({"fixture": fx, "model_config": cfg_name,
                                               "model": cfg["model"],
                                               "zg_commit": zg_commit,
                                               "tag": tag,
                                               "pin_mode": pin_mode,
                                               "binary_sha256": binary_sha,
                                               "index_sha256": sha})
                            repo = repo_for(args.registry, fx, cfg_name)
                            # oras validates relative layer paths against its cwd
                            run([args.oras, "push", f"{repo}:{ref_tag}", "index.tar",
                                 "--annotation",
                                 f"org.opencontainers.image.description={anno}"],
                                cwd=tmp)
                            manifest[f"{fx}-{cfg_name}"] = {
                                "repo": repo, "tag": ref_tag,
                                "zg_commit": zg_commit,
                                "pin_mode": pin_mode,
                                "binary_sha256": binary_sha,
                                "index_sha256": sha}
                            pushed_unrecorded.append(f"{fx}-{cfg_name}")
                            print(f"pushed {repo}:{ref_tag} ({sha[:12]})")
                        finally:
                            # never leak a workspace registration for a temp root
                            subprocess.run([zg, "--index", "--drop", "--yes", "--mode", "direct"],
                                           cwd=work, capture_output=True)
            (EVAL / "records" / "oci-index-manifest.json").write_text(
                json.dumps({"registry": args.registry,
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
        # the manifest records the reference (repo:tag) and index_sha256 per
        # artifact; pull always fetches the recorded reference — never a
        # freshly computed tag — and the recorded hash is the pin. Missing
        # manifest or missing entry FAILS CLOSED.
        manifest_file = EVAL / "records" / "oci-index-manifest.json"
        if not manifest_file.exists():
            sys.exit("frozen-index pull requires records/oci-index-manifest.json "
                     "(fail closed); run push first or restore the manifest")
        recorded = json.loads(manifest_file.read_text())["artifacts"]
        dest = Path(args.dest).resolve()
        dest.mkdir(parents=True, exist_ok=True)
        for fx in args.fixtures:
            for cfg_name in args.configs:
                key = f"{fx}-{cfg_name}"
                entry = recorded.get(key)
                if not entry:
                    sys.exit(f"frozen-index pin missing for {key} in "
                             f"records/oci-index-manifest.json (fail closed)")
                target = dest / key
                target.mkdir(parents=True, exist_ok=True)
                run([args.oras, "pull", f"{entry['repo']}:{entry['tag']}",
                     "-o", str(target)], cwd=target)
                tar = target / "index.tar"
                if not tar.exists():
                    sys.exit(f"pulled artifact for {key} has no index.tar")
                import hashlib as _h
                import tarfile
                actual = _h.sha256(tar.read_bytes()).hexdigest()
                expected = entry["index_sha256"]
                if actual != expected:
                    sys.exit(f"frozen-index pin mismatch for {key}: "
                             f"records/oci-index-manifest.json pins {expected}, "
                             f"pulled artifact hashes to {actual} "
                             f"(reference {entry['repo']}:{entry['tag']})")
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
