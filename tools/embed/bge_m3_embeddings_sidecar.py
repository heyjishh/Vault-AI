#!/usr/bin/env python3
"""Local embeddings service for legal-rag (BAAI/bge-m3, 1024-dim).

OpenAI-compatible embeddings endpoint backed by a local bge-m3 model —
deterministic, offline, zero Cloudflare neurons. Exists so the Gemini
test instance (:3001) can run fully independent of the Cloudflare
free-tier daily quota (embeddings were its last CF dependency; the 429
wall killed Gemini Ask before Gemini ever saw the question).

    POST /v1/embeddings {"model": "...", "input": "..." | ["...", ...]}
      → {"data": [{"embedding": [...], "index": 0}, ...], "usage": {...}}
    GET  /health → {"ok": true, "model": "...", "backend": "..."}

Run:
    EMBED_PORT=8083 ~/workspace/ocr-bench/bench-env/bin/python \
        tools/embed/bge_m3_embeddings_sidecar.py

Point a server at it with:
    LEGAL_RAG_EMBEDDING_URL=http://127.0.0.1:8083/v1/embeddings
    LEGAL_RAG_EMBEDDING_MODEL=BAAI/bge-m3
    LEGAL_RAG_EMBEDDING_DIMS=1024

Backends (EMBED_BACKEND, default pytorch):
    pytorch    sentence-transformers FP16 (production default)
    onnx-trt   ONNX Runtime, TensorRT EP FP16 (engine cached on disk)
    onnx-cuda  ONNX Runtime, CUDA EP, FP16 graph
    onnx-int8  ONNX Runtime, CUDA EP, dynamic-INT8 graph

All backends produce identical-shape output: CLS pooling over
last_hidden_state, L2-normalized — matching sentence-transformers
bge-m3 (1_Pooling/config.json: pooling_mode_cls_token). ONNX graphs
are exported on first use into EMBED_ONNX_DIR (default
~/.cache/jv-embed/onnx-bge-m3); TensorRT engines build on first load
and cache under <dir>/trt-cache.

Tokenization truncates at EMBED_MAX_LENGTH (default 1024). Production
chunks (~1,200 chars) tokenize well below that, so the ONNX paths
match the PyTorch path (which truncates at the model's 8192) on all
production traffic.
"""
import gc
import json
import os
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import numpy as np

MODEL_NAME = os.environ.get("EMBED_MODEL", "BAAI/bge-m3")
# Pinned HF revision (chunk/embed-first contract, 2026-12-03):
# identical to phasec contracts::EMBED_MODEL_REVISION and
# shard_runner.EMBED_REVISION. EMBED_MODEL_REVISION overrides for
# benches only.
MODEL_REVISION = os.environ.get(
    "EMBED_MODEL_REVISION", "5617a9f61b028005a4858fdac845db406aefb181"
)
HOST = os.environ.get("EMBED_HOST", "127.0.0.1")
PORT = int(os.environ.get("EMBED_PORT", "8083"))
BACKEND = os.environ.get("EMBED_BACKEND", "pytorch").strip().lower()
MAX_LENGTH = int(os.environ.get("EMBED_MAX_LENGTH", "1024"))
ONNX_DIR = os.environ.get(
    "EMBED_ONNX_DIR", os.path.expanduser("~/.cache/jv-embed/onnx-bge-m3")
)
TRT_WORKSPACE_BYTES = int(
    os.environ.get("EMBED_TRT_WORKSPACE_BYTES", str(2 * 1024 * 1024 * 1024))
)

MAX_TEXTS = int(os.environ.get("EMBED_BATCH_MAX_TEXTS", "256"))
MAX_CHARS = int(os.environ.get("EMBED_BATCH_MAX_CHARS", "131072"))


def make_packs(texts, max_texts=MAX_TEXTS, max_chars=MAX_CHARS):
    """Length-sorted, token-budget-packed index groups.

    One GPU forward per pack (up to max_texts texts / max_chars chars)
    instead of fixed 16-text batches. Sorting keeps padding near zero
    on mixed-length chunk streams; the char budget bounds activation
    memory on the 16GB T4 regardless of text length. Callers restore
    input order from the returned indices. Measured 2026-12-01: batch
    16 gave ~108 chunks/s at 1200-char chunks; packed forwards are
    the T4 saturation knob.
    """
    order = sorted(range(len(texts)), key=lambda i: len(texts[i]))
    packs = []
    pack = []
    pack_chars = 0
    for i in order:
        n = len(texts[i])
        if pack and (len(pack) >= max_texts or pack_chars + n > max_chars):
            packs.append(pack)
            pack = []
            pack_chars = 0
        pack.append(i)
        pack_chars += n
    if pack:
        packs.append(pack)
    return packs


def _is_oom(exc):
    msg = str(exc).lower()
    return "out of memory" in msg or "failed to allocate" in msg


def _normalize(vecs):
    vecs = np.asarray(vecs, dtype=np.float32)
    norms = np.linalg.norm(vecs, axis=1, keepdims=True)
    norms[norms == 0] = 1.0
    return vecs / norms


# ---------------------------------------------------------------------------
# Backends. Each encoder exposes:
#   dim: int
#   encode_pack(texts) -> np.ndarray (n, dim) float32, L2-normalized
#   on_oom(): release cached GPU memory before a halved retry
#   close(): release GPU resources (bench runs backends sequentially)
# ---------------------------------------------------------------------------


class PyTorchEncoder:
    name = "pytorch"

    def __init__(self):
        from sentence_transformers import SentenceTransformer

        print(f"loading embedding model {MODEL_NAME} (pytorch) ...", flush=True)
        # Pinned revision + EMBED_MAX_LENGTH truncation, matching
        # the ONNX paths and the Phase C embed fleet
        # (shard_runner.STEncoder): stored corpus vectors and
        # query-time vectors must come from the identical encoder
        # configuration. Production chunks tokenize well below
        # 1024, so this changes nothing for current traffic — it
        # removes the >1024-token tail where the paths diverged.
        self.model = SentenceTransformer(
            MODEL_NAME, revision=MODEL_REVISION,
            model_kwargs={"torch_dtype": "float16"}
        )
        self.model.max_seq_length = MAX_LENGTH
        if os.environ.get("EMBED_COMPILE") == "1":
            import torch

            self.model[0].auto_model = torch.compile(self.model[0].auto_model)
            print("torch.compile enabled on transformer", flush=True)
        self.dim = self.model.get_sentence_embedding_dimension()

    def encode_pack(self, texts):
        return self.model.encode(
            texts,
            normalize_embeddings=True,
            batch_size=len(texts),
            show_progress_bar=False,
        )

    def on_oom(self):
        import torch

        torch.cuda.empty_cache()

    def close(self):
        self.model = None
        gc.collect()
        try:
            import torch

            torch.cuda.empty_cache()
        except Exception:
            pass


def _onnx_paths():
    return {
        "fp32": os.path.join(ONNX_DIR, "model.onnx"),
        "fp16": os.path.join(ONNX_DIR, "model-fp16.onnx"),
        "fp16_opt": os.path.join(ONNX_DIR, "model-fp16-opt.onnx"),
        "int8": os.path.join(ONNX_DIR, "model-int8.onnx"),
    }


def _export_onnx(path, dtype):
    """Export BAAI/bge-m3 feature-extraction to ONNX (dynamic batch+seq).

    dtype is a torch dtype: float32 for the TRT/CUDA-fp32 graph,
    float16 for the CUDA-EP graph (exporting in fp16 directly avoids
    holding fp32+fp16 copies of a 2.2GB model in a converter).
    """
    import torch
    from transformers import AutoModel, AutoTokenizer

    print(f"exporting {MODEL_NAME} to ONNX ({dtype}) at {path} ...", flush=True)
    t0 = time.time()
    base = AutoModel.from_pretrained(
        MODEL_NAME, revision=MODEL_REVISION, torch_dtype=dtype,
        low_cpu_mem_usage=True
    )
    base.eval()
    tok = AutoTokenizer.from_pretrained(MODEL_NAME, revision=MODEL_REVISION)
    # Two unequal-length texts: the traced graph must include the
    # padded-batch path (transformers' masking code branches on
    # padding presence; a single unpadded warmup would trace the
    # wrong branch as a constant).
    enc = tok(
        [
            "export warmup",
            "a second, considerably longer export warmup sentence "
            "that forces padding in the traced graph",
        ],
        padding=True,
        return_tensors="pt",
    )

    class _Wrap(torch.nn.Module):
        def __init__(self, m):
            super().__init__()
            self.m = m

        def forward(self, input_ids, attention_mask):
            return self.m(
                input_ids=input_ids, attention_mask=attention_mask
            ).last_hidden_state

    kwargs = dict(
        input_names=["input_ids", "attention_mask"],
        output_names=["last_hidden_state"],
        dynamic_axes={
            "input_ids": {0: "batch", 1: "seq"},
            "attention_mask": {0: "batch", 1: "seq"},
            "last_hidden_state": {0: "batch", 1: "seq"},
        },
        opset_version=14,
        do_constant_folding=True,
    )
    # Export to a temp name and rename atomically: ensure_onnx_graph
    # treats existence as completeness, so a killed export must not
    # leave a truncated graph behind. External tensor files are
    # written alongside with fixed names and are overwritten on
    # re-export; only the graph file swap needs atomicity.
    tmp_path = path + ".tmp"
    try:
        torch.onnx.export(
            _Wrap(base),
            (enc["input_ids"], enc["attention_mask"]),
            tmp_path,
            dynamo=False,
            **kwargs,
        )
    except TypeError:
        torch.onnx.export(
            _Wrap(base), (enc["input_ids"], enc["attention_mask"]), tmp_path, **kwargs
        )
    os.replace(tmp_path, path)
    del base
    gc.collect()
    print(f"ONNX export done in {time.time() - t0:.1f}s", flush=True)


def _export_fp32(path):
    import torch

    _export_onnx(path, torch.float32)


def _export_fp16(path):
    import torch

    _export_onnx(path, torch.float16)


def _quantize_int8(src, dst):
    from onnxruntime.quantization import QuantType, quantize_dynamic

    print(f"dynamic-INT8 quantizing ONNX: {dst} ...", flush=True)
    quantize_dynamic(src, dst, weight_type=QuantType.QInt8)
    print("INT8 quantization done", flush=True)


def _optimize_fp16(src, dst):
    """ORT transformer optimization (fused attention / LayerNorm).

    The plain torch.onnx export measured 18.1 chunks/s on CUDA EP
    (bench run 5): the unfused attention materializes the full
    attention matrix per layer and drowns in small kernels. The
    ORT transformer optimizer rewrites it to fused
    MultiHeadAttention kernels, which is the graph CUDA EP is
    meant to run. Falls back to the plain graph on any failure.
    """
    from onnxruntime.transformers.optimizer import optimize_model

    print(f"transformer-optimizing ONNX: {dst} ...", flush=True)
    tmp = dst + ".tmp"
    opt = optimize_model(
        src,
        model_type="bert",
        num_heads=16,
        hidden_size=1024,
        use_gpu=True,
        only_onnxruntime=True,
    )
    opt.save_model_to_file(tmp, use_external_data_format=False)
    os.replace(tmp, dst)
    print("transformer optimization done", flush=True)


def ensure_onnx_graph(backend):
    """Return the ONNX graph path for a backend, building it if missing."""
    os.makedirs(ONNX_DIR, exist_ok=True)
    paths = _onnx_paths()
    if not os.path.exists(paths["fp32"]):
        _export_fp32(paths["fp32"])
    if backend == "onnx-trt":
        # TRT EP converts FP32 -> FP16 internally (trt_fp16_enable).
        return paths["fp32"]
    if backend == "onnx-cuda":
        if not os.path.exists(paths["fp16"]):
            _export_fp16(paths["fp16"])
        if not os.path.exists(paths["fp16_opt"]):
            try:
                _optimize_fp16(paths["fp16"], paths["fp16_opt"])
            except Exception as e:
                print(
                    f"transformer optimization failed ({e}); "
                    "using plain fp16 graph",
                    flush=True,
                )
                return paths["fp16"]
        return paths["fp16_opt"]
    if backend == "onnx-int8":
        if not os.path.exists(paths["int8"]):
            _quantize_int8(paths["fp32"], paths["int8"])
        return paths["int8"]
    raise ValueError(f"unknown ONNX backend: {backend}")


class OnnxEncoder:
    def __init__(self, backend):
        import onnxruntime as ort
        from transformers import AutoTokenizer

        self.name = backend
        graph = ensure_onnx_graph(backend)
        self.tokenizer = AutoTokenizer.from_pretrained(
            MODEL_NAME, revision=MODEL_REVISION)

        opts = ort.SessionOptions()
        opts.graph_optimization_level = ort.GraphOptimizationLevel.ORT_ENABLE_ALL

        if backend == "onnx-trt":
            cache_dir = os.path.join(ONNX_DIR, "trt-cache")
            os.makedirs(cache_dir, exist_ok=True)
            providers = [
                (
                    "TensorrtExecutionProvider",
                    {
                        "trt_fp16_enable": True,
                        "trt_engine_cache_enable": True,
                        "trt_engine_cache_path": cache_dir,
                        "trt_max_workspace_size": TRT_WORKSPACE_BYTES,
                        # Level 3 (not the default 5): the level-5
                        # tactic search OOM-killed the bench process
                        # next to the prod stack on the 16 GiB box.
                        "trt_builder_optimization_level": int(
                            os.environ.get("EMBED_TRT_BUILDER_LEVEL", "3")
                        ),
                        "trt_profile_min_shapes": "input_ids:1x1,attention_mask:1x1",
                        "trt_profile_opt_shapes": "input_ids:128x384,attention_mask:128x384",
                        # EMBED_TRT_PROFILE_MAX ("256x640") lets the
                        # bench shrink the build envelope; the
                        # production default covers the full pack
                        # shape. Shapes outside the profile get a
                        # second cached engine on first sight.
                        "trt_profile_max_shapes": (
                            lambda p: f"input_ids:{p},attention_mask:{p}"
                        )(
                            os.environ.get(
                                "EMBED_TRT_PROFILE_MAX", f"{MAX_TEXTS}x{MAX_LENGTH}"
                            )
                        ),
                    },
                ),
                "CUDAExecutionProvider",
                "CPUExecutionProvider",
            ]
        else:
            providers = ["CUDAExecutionProvider", "CPUExecutionProvider"]

        print(f"loading ONNX session ({backend}): {graph} ...", flush=True)
        t0 = time.time()
        try:
            self.session = ort.InferenceSession(graph, opts, providers=providers)
        except Exception as e:
            if backend != "onnx-trt":
                raise
            # Bench run 6: engine creation died in tactic cost
            # computation (computeCosts at LayerNorm) while the GPU
            # was saturated by co-tenant work. Retry once with a
            # reduced build envelope (smaller profile, builder
            # level 2, half workspace): shapes outside the profile
            # get a second cached engine on first sight, so the
            # smaller envelope still serves every pack.
            print(
                f"TRT engine build failed ({e}); retrying with "
                "reduced envelope (profile max 128x512, builder "
                "level 2)",
                flush=True,
            )
            trt_opts = dict(providers[0][1])
            trt_opts["trt_builder_optimization_level"] = 2
            trt_opts["trt_profile_max_shapes"] = (
                "input_ids:128x512,attention_mask:128x512"
            )
            trt_opts["trt_max_workspace_size"] = max(
                256 * 1024 * 1024, TRT_WORKSPACE_BYTES // 2
            )
            providers = [
                ("TensorrtExecutionProvider", trt_opts),
                "CUDAExecutionProvider",
                "CPUExecutionProvider",
            ]
            self.session = ort.InferenceSession(graph, opts, providers=providers)
            print("TRT session created with reduced envelope", flush=True)
        active = self.session.get_providers()
        print(f"ONNX session ready in {time.time() - t0:.1f}s, providers={active}", flush=True)
        if backend == "onnx-trt" and active[0] != "TensorrtExecutionProvider":
            raise RuntimeError(
                f"TensorRT EP unavailable (active providers: {active}); "
                "refusing to silently serve on a fallback EP"
            )
        if backend in ("onnx-cuda", "onnx-int8") and active[0] != "CUDAExecutionProvider":
            raise RuntimeError(
                f"CUDA EP unavailable (active providers: {active}); "
                "refusing to silently serve on CPU"
            )
        self.input_names = [i.name for i in self.session.get_inputs()]

        # Warmup: triggers TensorRT engine build on first load (cached
        # afterwards). Timed and logged so startup cost is visible.
        t0 = time.time()
        warm = self.encode_pack(["warmup"])
        self.dim = int(warm.shape[1])
        print(
            f"ONNX warmup done in {time.time() - t0:.1f}s, dims={self.dim}",
            flush=True,
        )

    def encode_pack(self, texts):
        enc = self.tokenizer(
            texts,
            padding=True,
            truncation=True,
            max_length=MAX_LENGTH,
            return_tensors="np",
        )
        feeds = {k: enc[k] for k in self.input_names if k in enc}
        out = self.session.run(None, feeds)[0]
        return _normalize(out[:, 0, :])

    def on_oom(self):
        gc.collect()

    def close(self):
        self.session = None
        gc.collect()


def load_backend(name):
    name = (name or "pytorch").strip().lower()
    if name == "pytorch":
        return PyTorchEncoder()
    if name in ("onnx-trt", "onnx-cuda", "onnx-int8"):
        return OnnxEncoder(name)
    raise ValueError(
        f"unknown EMBED_BACKEND={name!r} (expected pytorch|onnx-trt|onnx-cuda|onnx-int8)"
    )


_encoder = None
_encoder_lock = threading.Lock()
DIM = None


def get_encoder():
    global _encoder, DIM
    if _encoder is None:
        with _encoder_lock:
            if _encoder is None:
                _encoder = load_backend(BACKEND)
                DIM = _encoder.dim
                print(
                    f"model ready: backend={BACKEND} dims={DIM} on {HOST}:{PORT}",
                    flush=True,
                )
    return _encoder


# GPU gate with a priority lane: query embeds (a handful of texts)
# must not queue behind bulk ingest batches. The gate is held per
# pack forward, never per request: a bulk request yields between
# packs while a priority request waits, so a query waits at most
# one in-flight pack (~1-2s) instead of the whole ingest queue.
# Bulk throughput is unchanged (priority requests are rare + tiny).
_cond = threading.Condition()
_gpu_busy = False
_priority_waiting = 0
PRIORITY_MAX_TEXTS = int(os.environ.get("EMBED_PRIORITY_MAX_TEXTS", "8"))


def _run_pack(fn, priority):
    global _gpu_busy, _priority_waiting
    with _cond:
        if priority:
            _priority_waiting += 1
            try:
                while _gpu_busy:
                    _cond.wait()
            finally:
                _priority_waiting -= 1
        else:
            while _gpu_busy or _priority_waiting > 0:
                _cond.wait()
        _gpu_busy = True
    try:
        return fn()
    finally:
        with _cond:
            _gpu_busy = False
            _cond.notify_all()


def embed(texts):
    enc = get_encoder()
    out = [None] * len(texts)
    priority = len(texts) <= PRIORITY_MAX_TEXTS

    def encode_pack(idxs):
        # OOM guard: on GPU OOM, release cached memory and retry the
        # pack in halves (recursively) instead of failing the request
        # or crashing the sidecar. A single text that still OOMs raises.
        try:
            return enc.encode_pack([texts[i] for i in idxs])
        except Exception as e:
            if not _is_oom(e) or len(idxs) == 1:
                raise
            enc.on_oom()
            mid = len(idxs) // 2
            print(f"OOM guard: pack {len(idxs)} -> {mid}+{len(idxs) - mid}", flush=True)
            left = encode_pack(idxs[:mid])
            right = encode_pack(idxs[mid:])
            return np.concatenate([left, right], axis=0)

    for pack in make_packs(texts):
        vecs = _run_pack(lambda p=pack: encode_pack(p), priority)
        for i, v in zip(pack, vecs):
            out[i] = [float(x) for x in v]
    return out


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):  # quiet
        pass

    def _json(self, code, obj):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path.startswith("/health"):
            self._json(
                200,
                {"ok": True, "model": MODEL_NAME, "dims": DIM, "backend": BACKEND},
            )
        else:
            self._json(404, {"error": "not found"})

    def do_POST(self):
        if not self.path.startswith("/v1/embeddings"):
            self._json(404, {"error": "not found"})
            return
        try:
            n = int(self.headers.get("Content-Length", "0"))
            req = json.loads(self.rfile.read(n) or b"{}")
            inp = req.get("input", [])
            texts = [inp] if isinstance(inp, str) else [str(t) for t in inp]
            vecs = embed(texts)
            est = sum(max(1, len(t) // 4) for t in texts)
            self._json(200, {
                "object": "list",
                "data": [
                    {"object": "embedding", "index": i, "embedding": v}
                    for i, v in enumerate(vecs)
                ],
                "model": MODEL_NAME,
                "usage": {"prompt_tokens": est, "total_tokens": est},
            })
        except Exception as e:  # surface, never hang the caller
            self._json(500, {"error": {"message": f"embed failed: {e}"}})


if __name__ == "__main__":
    get_encoder()
    ThreadingHTTPServer((HOST, PORT), Handler).serve_forever()
