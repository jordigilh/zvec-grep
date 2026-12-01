#!/usr/bin/env python3
"""MLX GPU spike for zvec-grep issue #103 (see README.md in this dir).

Implements the standard BERT forward pass (absolute position embeddings,
scaled dot-product attention with an additive mask, post-norm residuals,
erf-GELU FFN) in MLX from the all-MiniLM-L6-v2 safetensors weights, validates
numerics against the fp32 ONNX reference, and measures throughput against ORT
CPU q4 (the production CPU artifact) on identical batches.

Prerequisites (same as jina_mlx_spike.py):

    python3 -m venv .venv && .venv/bin/pip install mlx numpy safetensors \
        tokenizers onnxruntime huggingface_hub

Usage:

    .venv/bin/python minilm_mlx_spike.py --corpus <repo>/rust/crates/zg-engine/src
    .venv/bin/python minilm_mlx_spike.py --dump-fixtures fixtures

Weights and tokenizer come from the pinned sentence-transformers revision in
zg's model cache (the catalog entry's repo); the fp32 ONNX reference and the
q4 production artifact come from the pinned onnx-community mirror the CPU
entry uses. Anything missing is fetched from the same pinned revisions.
"""
import argparse
import glob
import json
import os
import sys
import time

import mlx.core as mx
import numpy as np
from safetensors import safe_open
from tokenizers import Tokenizer

REPO = "sentence-transformers/all-MiniLM-L6-v2"
REVISION = "1110a243fdf4706b3f48f1d95db1a4f5529b4d41"
ONNX_REPO = "onnx-community/all-MiniLM-L6-v2-ONNX"
ONNX_REVISION = "aff7a1dc4e8a1ea593e6ea21e95c22ef0a25966f"
H, L, HEADS = 384, 6, 12
EPS = 1e-12
# sqrt(head_size) with head_size = 384 / 12 = 32. Attention scores run in
# fp32 (measured policy from the #74 spike).
SCALE = float(np.sqrt(H // HEADS))


def zg_cache():
    return (os.environ.get("ZVEC_GREP_MODEL_CACHE")
            or os.path.join(os.environ.get("ZVEC_GREP_HOME",
                                           os.path.expanduser("~/.engram/zvec-grep")),
                            "models"))


def fetch(name, repo=REPO, revision=REVISION):
    """Fetch a file from a pinned revision, preferring zg's model cache."""
    local = os.path.join(zg_cache(), repo, revision, name)
    if os.path.exists(local):
        return local
    from huggingface_hub import hf_hub_download
    return hf_hub_download(repo, name, revision=revision)


def fetch_onnx(name):
    """Fetch an ONNX graph with its external data as real local files: ORT
    refuses external-data paths that escape the model directory, and the HF
    hub cache stores blobs behind symlinks, so the pair is materialized into a
    scratch directory."""
    import shutil
    out_dir = os.path.join(os.path.dirname(os.path.abspath(__file__)), ".onnx-cache")
    os.makedirs(out_dir, exist_ok=True)
    local = os.path.join(out_dir, os.path.basename(name))
    if not os.path.exists(local):
        shutil.copyfile(os.path.realpath(fetch(name, ONNX_REPO, ONNX_REVISION)), local)
    # The external-data file is a separate hub artifact; fetch it explicitly
    # (hf_hub_download only downloads the named file) and materialize it next
    # to the graph, where the graph's relative reference resolves.
    data_name = name + "_data"
    local_data = local + "_data"
    if not os.path.exists(local_data):
        data_path = fetch(data_name, ONNX_REPO, ONNX_REVISION)
        shutil.copyfile(os.path.realpath(data_path), local_data)
    return local


def load_weights():
    path = fetch("model.safetensors")
    weights = {}
    with safe_open(path, framework="numpy") as f:
        for k in f.keys():
            # The catalog entry casts the fp32 checkpoint to fp16 at load, so
            # the spike does the same.
            weights[k] = mx.array(f.get_tensor(k)).astype(mx.float16)
    return weights


def layer_norm(x, gain, bias):
    """Layer norm with fp32 internals (measured policy, see jina spike)."""
    f = x.astype(mx.float32)
    mu = mx.mean(f, axis=-1, keepdims=True)
    d = f - mu
    var = mx.mean(d * d, axis=-1, keepdims=True)
    out = d / mx.sqrt(var + EPS) * gain.astype(mx.float32) + bias.astype(mx.float32)
    return out.astype(x.dtype)


def forward(w, ids, mask):
    """Standard BERT forward. Precision policy: fp16 weights and activations,
    fp32 layer-norm internals, fp32 attention scores + softmax."""
    b, n = ids.shape
    dtype = w["embeddings.LayerNorm.weight"].dtype
    pos = mx.arange(n)
    x = (w["embeddings.word_embeddings.weight"][ids]
         + w["embeddings.position_embeddings.weight"][pos]
         + w["embeddings.token_type_embeddings.weight"][0])
    x = layer_norm(x, w["embeddings.LayerNorm.weight"], w["embeddings.LayerNorm.bias"])
    mask_bias = (1 - mask.astype(mx.float32)).reshape(b, 1, 1, n) * -3.4028235e38
    for i in range(L):
        p = f"encoder.layer.{i}."
        q = x @ w[p + "attention.self.query.weight"].T + w[p + "attention.self.query.bias"]
        k = x @ w[p + "attention.self.key.weight"].T + w[p + "attention.self.key.bias"]
        v = x @ w[p + "attention.self.value.weight"].T + w[p + "attention.self.value.bias"]
        q = q.reshape(b, n, HEADS, H // HEADS).transpose(0, 2, 1, 3)
        k = k.reshape(b, n, HEADS, H // HEADS).transpose(0, 2, 1, 3)
        v = v.reshape(b, n, HEADS, H // HEADS).transpose(0, 2, 1, 3)
        scores = ((q.astype(mx.float32) @ k.astype(mx.float32).transpose(0, 1, 3, 2)) / SCALE
                  + mask_bias)
        a = mx.softmax(scores, axis=-1).astype(dtype) @ v
        a = a.transpose(0, 2, 1, 3).reshape(b, n, H)
        ao = a @ w[p + "attention.output.dense.weight"].T + w[p + "attention.output.dense.bias"]
        a_ln = layer_norm(ao + x, w[p + "attention.output.LayerNorm.weight"],
                          w[p + "attention.output.LayerNorm.bias"])
        inter = a_ln @ w[p + "intermediate.dense.weight"].T + w[p + "intermediate.dense.bias"]
        gelu = inter * (1.0 + mx.erf(inter / float(np.sqrt(2.0)))) * 0.5
        down = gelu @ w[p + "output.dense.weight"].T + w[p + "output.dense.bias"]
        x = layer_norm(down + a_ln, w[p + "output.LayerNorm.weight"],
                       w[p + "output.LayerNorm.bias"])
    return x


def pooled(w, ids, mask):
    x = forward(w, ids, mask)
    m = mask.astype(mx.float32)
    p = (x * m[..., None]).sum(axis=1) / m.sum(axis=1, keepdims=True)
    p = p.astype(mx.float32)
    return p / mx.sqrt((p * p).sum(axis=1, keepdims=True))


def corpus_texts(corpus):
    texts = []
    for path in sorted(glob.glob(os.path.join(corpus, "**", "*.rs"), recursive=True)):
        with open(path, encoding="utf-8", errors="ignore") as f:
            texts.append(f.read()[:6000])
    return texts


def numerics_texts():
    return ["def main():\n    print('hello world')\n    return 0\n",
            "pub fn embed_batch(loaded: &LoadedModel) -> Result<()> { run_cpu_batched() }",
            "SELECT * FROM users WHERE id = 42; -- fetch user row"]


def onnx_run(onnx_path, enc):
    import onnxruntime as ort
    session = ort.InferenceSession(onnx_path, providers=["CPUExecutionProvider"])
    names = [i.name for i in session.get_inputs()]
    feed = {
        "input_ids": np.array([e.ids for e in enc], dtype=np.int64),
        "attention_mask": np.array([e.attention_mask for e in enc], dtype=np.int64),
    }
    if "token_type_ids" in names:
        feed["token_type_ids"] = np.zeros_like(feed["input_ids"])
    return session.run(None, feed)[0].astype(np.float32)


def reference_embeddings(tokenizer, onnx_path):
    """Ground-truth pooled embeddings from the fp32 ONNX reference."""
    enc = tokenizer.encode_batch(numerics_texts())
    out = onnx_run(onnx_path, enc)
    tm = np.array([e.attention_mask for e in enc], dtype=np.float32)
    ref = (out * tm[..., None]).sum(1) / tm.sum(1, keepdims=True)
    return enc, ref / np.linalg.norm(ref, axis=1, keepdims=True)


def dump_fixtures(w, tokenizer, onnx_path, out_dir):
    """Write the numerics fixture set for the Rust backend gate."""
    os.makedirs(out_dir, exist_ok=True)
    enc, ref = reference_embeddings(tokenizer, onnx_path)
    ids = mx.array([e.ids for e in enc], dtype=mx.uint32)
    mask = mx.array([e.attention_mask for e in enc], dtype=mx.float32)
    ours = np.array(pooled(w, ids, mask))
    with open(os.path.join(out_dir, "minilm_mlx_numerics.json"), "w",
              encoding="utf-8") as f:
        json.dump({
            "policy": "fp16-weights/fp32-ln-scores",
            "ids": [list(map(int, e.ids)) for e in enc],
            "attention_mask": [list(map(int, e.attention_mask)) for e in enc],
            "reference": np.asarray(ref, dtype=np.float32).tolist(),
            "mlx": ours.tolist(),
        }, f)
    print(f"fixtures written to {out_dir}/minilm_mlx_numerics.json")


def numerics_check(w, tokenizer, onnx_path):
    """Return (cosine vs fp32 ONNX, cosine vs cached q4 ONNX) per text."""
    enc, ref = reference_embeddings(tokenizer, onnx_path)
    ids = mx.array([e.ids for e in enc], dtype=mx.uint32)
    mask = mx.array([e.attention_mask for e in enc], dtype=mx.float32)
    ours = np.array(pooled(w, ids, mask))
    cos_fp32 = (ours * ref).sum(1)

    tm = np.array([e.attention_mask for e in enc], dtype=np.float32)
    out = onnx_run(fetch_onnx("onnx/model_q4.onnx"), enc)
    q = (out * tm[..., None]).sum(1) / tm.sum(1, keepdims=True)
    q = q / np.linalg.norm(q, axis=1, keepdims=True)
    return cos_fp32, (ours * q).sum(1)


def run_mlx(w, batches, enc, compiled):
    fwd = mx.compile(forward) if compiled else forward
    def step(eb):
        ids = mx.array([x.ids for x in eb], dtype=mx.uint32)
        mask = mx.array([x.attention_mask for x in eb], dtype=mx.float32)
        x = fwd(w, ids, mask)
        m = mask.astype(mx.float32)
        p = (x * m[..., None]).sum(axis=1) / m.sum(axis=1, keepdims=True)
        p = p.astype(mx.float32)
        mx.eval(p / mx.sqrt((p * p).sum(axis=1, keepdims=True)))
    step([enc[i] for i in batches[0]])  # warmup
    t0 = time.perf_counter()
    for batch in batches:
        step([enc[i] for i in batch])
    return time.perf_counter() - t0


def run_ort(onnx_path, batches, enc, threads):
    import onnxruntime as ort
    opts = ort.SessionOptions()
    opts.intra_op_num_threads = threads
    session = ort.InferenceSession(onnx_path, opts, providers=["CPUExecutionProvider"])
    names = [i.name for i in session.get_inputs()]
    def step(eb):
        feed = {
            "input_ids": np.array([x.ids for x in eb], dtype=np.int64),
            "attention_mask": np.array([x.attention_mask for x in eb], dtype=np.int64),
        }
        if "token_type_ids" in names:
            feed["token_type_ids"] = np.zeros_like(feed["input_ids"])
        session.run(None, feed)
    step([enc[i] for i in batches[0]])  # warmup
    t0 = time.perf_counter()
    for batch in batches:
        step([enc[i] for i in batch])
    return time.perf_counter() - t0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--corpus", help="directory of .rs files to embed "
                    "(not needed with --dump-fixtures)")
    ap.add_argument("--batch", type=int, default=4)
    ap.add_argument("--threads", type=int, default=12, help="ORT intra-op threads")
    ap.add_argument("--eager", action="store_true", help="skip mx.compile")
    ap.add_argument("--skip-checks", action="store_true",
                    help="skip the numerics check and the ORT benchmark")
    ap.add_argument("--dump-fixtures", metavar="DIR",
                    help="write the numerics fixture set and exit")
    args = ap.parse_args()

    w = load_weights()
    tokenizer = Tokenizer.from_file(fetch("tokenizer.json"))
    # The catalog entry caps MiniLM at 256 tokens (its measured sweet spot).
    tokenizer.enable_padding(length=256)
    tokenizer.enable_truncation(max_length=256)

    if args.dump_fixtures:
        dump_fixtures(w, tokenizer, fetch_onnx("onnx/model.onnx"),
                      args.dump_fixtures)
        return
    if not args.corpus:
        ap.error("--corpus is required unless --dump-fixtures is given")

    if not args.skip_checks:
        fp32_onnx = fetch_onnx("onnx/model.onnx")
        cos_fp32, cos_q4 = numerics_check(w, tokenizer, fp32_onnx)
        print("numerics cosine(mlx, onnx fp32):", np.round(cos_fp32, 7).tolist())
        print("numerics cosine(mlx, onnx q4):", np.round(cos_q4, 4).tolist())
        if not all(c >= 0.999 for c in cos_fp32):
            sys.exit("numerics check failed")

    texts = corpus_texts(args.corpus)
    enc = tokenizer.encode_batch(texts)
    order = sorted(range(len(enc)), key=lambda i: -sum(enc[i].attention_mask))
    batches = [order[i:i + args.batch] for i in range(0, len(order), args.batch)]
    total_tokens = sum(sum(enc[i].attention_mask) for i in order)
    print(f"corpus: {len(texts)} files, {total_tokens} real tokens, "
          f"{len(batches)} batches of {args.batch}, "
          f"{'eager' if args.eager else 'compiled'}")

    dt = run_mlx(w, batches, enc, compiled=not args.eager)
    print(f"MLX GPU fp16 {'eager' if args.eager else 'compiled'}: "
          f"{dt:.1f}s, {total_tokens/dt:.0f} tok/s, {len(texts)/dt:.2f} files/s")

    if args.skip_checks:
        return
    q4 = fetch_onnx("onnx/model_q4.onnx")
    dt = run_ort(q4, batches, enc, args.threads)
    print(f"ORT CPU q4 ({args.threads} threads): {dt:.1f}s, {total_tokens/dt:.0f} tok/s, "
          f"{len(texts)/dt:.2f} files/s")


if __name__ == "__main__":
    main()
