#!/usr/bin/env python3
"""Local embeddings service for legal-rag (BAAI/bge-m3, 1024-dim).

OpenAI-compatible embeddings endpoint backed by a local sentence-
transformers model — deterministic, offline, zero Cloudflare neurons.
Exists so the Gemini test instance (:3001) can run fully independent of
the Cloudflare free-tier daily quota (embeddings were its last CF
dependency; the 429 wall killed Gemini Ask before Gemini ever saw the
question).

    POST /v1/embeddings {"model": "...", "input": "..." | ["...", ...]}
      → {"data": [{"embedding": [...], "index": 0}, ...], "usage": {...}}
    GET  /health → {"ok": true, "model": "..."}

Run:
    EMBED_PORT=8083 ~/workspace/ocr-bench/bench-env/bin/python \
        tools/embed/bge_m3_embeddings_sidecar.py

Point a server at it with:
    LEGAL_RAG_EMBEDDING_URL=http://127.0.0.1:8083/v1/embeddings
    LEGAL_RAG_EMBEDDING_MODEL=BAAI/bge-m3
    LEGAL_RAG_EMBEDDING_DIMS=1024
"""
import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from sentence_transformers import SentenceTransformer

MODEL_NAME = os.environ.get("EMBED_MODEL", "BAAI/bge-m3")
HOST = os.environ.get("EMBED_HOST", "127.0.0.1")
PORT = int(os.environ.get("EMBED_PORT", "8083"))

print(f"loading embedding model {MODEL_NAME} ...", flush=True)
model = SentenceTransformer(MODEL_NAME, model_kwargs={"torch_dtype": "float16"})
if os.environ.get("EMBED_COMPILE") == "1":
    import torch

    model[0].auto_model = torch.compile(model[0].auto_model)
    print("torch.compile enabled on transformer", flush=True)
DIM = model.get_sentence_embedding_dimension()
print(f"model ready: dims={DIM} on {HOST}:{PORT}", flush=True)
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


MAX_TEXTS = int(os.environ.get("EMBED_BATCH_MAX_TEXTS", "256"))
MAX_CHARS = int(os.environ.get("EMBED_BATCH_MAX_CHARS", "131072"))


def embed(texts):
    # Length-sorted, token-budget-packed forwards: one GPU forward per
    # pack (up to MAX_TEXTS texts / MAX_CHARS chars) instead of fixed
    # 16-text batches. Sorting keeps padding near zero on mixed-length
    # chunk streams; the char budget bounds activation memory on the
    # 16GB T4 regardless of text length. Order is restored before
    # returning. Measured 2026-12-01: batch 16 gave ~108 chunks/s at
    # 1200-char chunks; packed forwards are the T4 saturation knob.
    order = sorted(range(len(texts)), key=lambda i: len(texts[i]))
    out = [None] * len(texts)
    priority = len(texts) <= PRIORITY_MAX_TEXTS
    pack = []
    pack_chars = 0

    def encode_pack(idxs):
        # OOM guard: on CUDA OOM, empty the cache and retry the pack
        # in halves (recursively) instead of failing the request or
        # crashing the sidecar. A single text that still OOMs raises.
        try:
            return model.encode(
                [texts[i] for i in idxs],
                normalize_embeddings=True,
                batch_size=len(idxs),
                show_progress_bar=False,
            )
        except Exception as e:
            if "out of memory" not in str(e).lower() or len(idxs) == 1:
                raise
            import torch

            torch.cuda.empty_cache()
            mid = len(idxs) // 2
            print(f"OOM guard: pack {len(idxs)} -> {mid}+{len(idxs) - mid}", flush=True)
            left = encode_pack(idxs[:mid])
            right = encode_pack(idxs[mid:])
            import numpy as np

            return np.concatenate([left, right], axis=0)

    def flush():
        if not pack:
            return
        idxs = list(pack)
        pack.clear()
        vecs = _run_pack(lambda: encode_pack(idxs), priority)
        for i, v in zip(idxs, vecs):
            out[i] = [float(x) for x in v]

    for i in order:
        n = len(texts[i])
        if pack and (len(pack) >= MAX_TEXTS or pack_chars + n > MAX_CHARS):
            flush()
            pack_chars = 0
        pack.append(i)
        pack_chars += n
    flush()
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
            self._json(200, {"ok": True, "model": MODEL_NAME, "dims": DIM})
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
    ThreadingHTTPServer((HOST, PORT), Handler).serve_forever()
