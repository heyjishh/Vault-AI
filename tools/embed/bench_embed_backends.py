#!/usr/bin/env python3
"""Benchmark bge-m3 embedding backends on the production T4 box.

Compares the sidecar backends (pytorch | onnx-trt | onnx-cuda |
onnx-int8) on three axes, reusing the sidecar's own pack logic and
encoder classes so what is measured is what production would run:

  (a) throughput — 2,000 legal-style texts (~1,200 chars, mixed
      English/Hindi) at the production pack shape (length-sorted
      packs <=256 texts / 131k chars), after warmup.
  (b) fidelity — cosine similarity vs the PyTorch FP16 reference on
      200 texts (mean / min).
  (c) recall — 50 planted question->passage pairs hidden among 5,000
      texts; top-5 hit rate per backend.

Backends run sequentially in one process, freeing GPU memory between
them. The live jv-embed service is never touched; the bench fits
alongside it by adapting the pack budget to free VRAM (recorded in
the report) and refuses to force GPU backends when free VRAM is too
small.

Output: one JSON report (written to --out and printed between
===BENCH_JSON_BEGIN=== / ===BENCH_JSON_END=== markers) plus a human
summary. Measured numbers only.

Run (on the backend box):
    ~/workspace/embed-bench/venv/bin/python \
        tools/embed/bench_embed_backends.py \
        --out ~/workspace/embed-bench/bench-report.json
"""
import argparse
import gc
import json
import os
import random
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

SEED = 20261202
BASELINE_CHUNKS_PER_S = 112.0  # production T4 PyTorch, measured 2026-12-01
PROD_MAX_TEXTS = 256
PROD_MAX_CHARS = 131072

# ---------------------------------------------------------------------------
# Corpus generation (seeded, legal-style, mixed English/Hindi)
# ---------------------------------------------------------------------------

ACTS = [
    "Income-tax Act, 1961",
    "Central Goods and Services Tax Act, 2017",
    "Customs Act, 1962",
    "Companies Act, 2013",
    "Insolvency and Bankruptcy Code, 2016",
    "Arbitration and Conciliation Act, 1996",
    "Negotiable Instruments Act, 1881",
    "Transfer of Property Act, 1882",
    "Indian Contract Act, 1872",
    "Securities and Exchange Board of India Act, 1992",
]
TRIBUNALS = ["CESTAT", "ITAT", "NCLAT", "DRAT", "NGT", "SAT"]
PARTIES = [
    "the appellant", "the respondent", "the assessee", "the revenue",
    "the petitioner", "the company", "the liquidator", "the bank",
]
EN_SENTENCES = [
    "The Tribunal held that the addition made by the Assessing Officer was not sustainable in law.",
    "Section {n} of the {act} provides that {party} shall file the return within the prescribed period.",
    "We have heard the learned counsel for both sides and perused the material on record.",
    "The impugned order suffers from a jurisdictional error and is liable to be set aside.",
    "It is well settled that a notice issued beyond the period of limitation is void ab initio.",
    "The {trib} observed that the transaction value cannot be rejected without cogent reasons.",
    "In the facts and circumstances of the case, the appeal is allowed and the demand is quashed.",
    "The authority failed to consider the binding precedent of the jurisdictional High Court.",
    "A penalty under section {n} can be imposed only where the default is shown to be wilful.",
    "The remand is ordered for a fresh consideration of the evidence after affording a hearing.",
    "The doctrine of merger applies where the appellate order supersedes the order under challenge.",
    "Input tax credit cannot be denied merely on account of a mismatch in the returns.",
    "The burden of proof lies on the party asserting that the transaction is not genuine.",
    "Interest under section {n} is compensatory in nature and accrues by operation of law.",
    "The stay application is dismissed as the balance of convenience lies in favour of the revenue.",
    "Reassessment proceedings initiated on a mere change of opinion are without jurisdiction.",
    "The valuation adopted by the customs authorities does not conform to the statutory rules.",
    "Corporate insolvency resolution process was admitted as the debt and default stood established.",
    "The arbitral award is contrary to the fundamental policy of Indian law and cannot stand.",
    "Condonation of delay is a matter of discretion to be exercised judiciously and not arbitrarily.",
]
HI_SENTENCES = [
    "न्यायाधिकरण ने कहा कि निर्धारण अधिकारी द्वारा किया गया अतिरिक्त निर्धारण विधि के अनुसार टिकाऊ नहीं है।",
    "धारा {n} के अंतर्गत {party_hi} को निर्धारित अवधि के भीतर विवरणी दाखिल करनी होगी।",
    "हमने दोनों पक्षों के विद्वान अधिवक्ताओं को सुना और अभिलेख पर उपलब्ध सामग्री का अवलोकन किया।",
    "आक्षेपित आदेश अधिकारिता संबंधी त्रुटि से ग्रस्त है और अपास्त किए जाने योग्य है।",
    "यह सुस्थापित है कि परिसीमा अवधि के पश्चात जारी किया गया नोटिस प्रारंभ से ही शून्य होता है।",
    "अपील स्वीकार की जाती है और मांग को निरस्त किया जाता है।",
    "प्राधिकरण ने क्षेत्राधिकार वाले उच्च न्यायालय के बाध्यकारी पूर्वनिर्णय पर विचार नहीं किया।",
    "जुर्माना तभी लगाया जा सकता है जब चूक जानबूझकर की गई हो।",
    "मामले को सुनवाई का अवसर देने के बाद नए सिरे से विचार हेतु वापस भेजा जाता है।",
    "सबूत का भार उस पक्ष पर है जो लेन-देन के वास्तविक न होने का दावा करता है।",
]
PARTIES_HI = ["अपीलकर्ता", "प्रतिवादी", "निर्धारिती", "राजस्व", "याचिकाकर्ता"]


def _fill(template, rng):
    return template.format(
        n=rng.randint(3, 280),
        act=rng.choice(ACTS),
        trib=rng.choice(TRIBUNALS),
        party=rng.choice(PARTIES),
        party_hi=rng.choice(PARTIES_HI),
    )


def make_text(rng, target_chars=1200):
    parts = []
    total = 0
    while total < target_chars:
        bank = HI_SENTENCES if rng.random() < 0.3 else EN_SENTENCES
        s = _fill(rng.choice(bank), rng)
        parts.append(s)
        total += len(s) + 1
    return " ".join(parts)[: int(target_chars * 1.15)]


def make_throughput_corpus(n=2000):
    rng = random.Random(SEED)
    return [make_text(rng) for _ in range(n)]


TOPICS = [
    ("limitation period for reassessment", "a notice issued after the limitation period expires is void and the reassessment cannot survive"),
    ("rejection of transaction value", "the declared transaction value can be rejected only for cogent reasons recorded in writing"),
    ("input tax credit mismatch", "credit cannot be denied solely because of a mismatch between returns"),
    ("condonation of delay", "delay may be condoned where sufficient cause is shown and the explanation is bona fide"),
    ("penalty for wilful default", "penalty requires a finding that the default was wilful and deliberate"),
    ("interest as compensation", "interest is compensatory and accrues automatically by operation of law"),
    ("burden of proof in genuineness", "the party alleging that a transaction is not genuine bears the burden of proof"),
    ("stay of demand", "stay requires a prima facie case, balance of convenience, and irreparable injury"),
    ("remand for fresh hearing", "where the authority decides without hearing, the matter must be remanded for fresh consideration"),
    ("change of opinion", "reassessment on a mere change of opinion is impermissible and without jurisdiction"),
]


def make_recall_corpus(total=5000, planted=50):
    rng = random.Random(SEED + 1)
    pairs = []
    used = set()
    while len(pairs) < planted:
        act = rng.choice(ACTS)
        section = rng.randint(3, 280)
        topic, rule = TOPICS[len(pairs) % len(TOPICS)]
        key = (act, section, topic)
        if key in used:
            continue
        used.add(key)
        passage = (
            f"Section {section} of the {act} governs {topic}. "
            f"The Tribunal held that {rule}. "
            + make_text(rng, 500)
        )
        question = f"What does Section {section} of the {act} provide regarding {topic}?"
        pairs.append((question, passage))
    corpus = [p for _, p in pairs]
    while len(corpus) < total:
        corpus.append(make_text(rng))
    order = list(range(len(corpus)))
    rng.shuffle(order)
    shuffled = [corpus[i] for i in order]
    # planted passage for pair k sits at position order.index(k)
    planted_pos = [order.index(k) for k in range(planted)]
    questions = [q for q, _ in pairs]
    return shuffled, questions, planted_pos


# ---------------------------------------------------------------------------
# VRAM sampling
# ---------------------------------------------------------------------------


class VramSampler(threading.Thread):
    def __init__(self):
        super().__init__(daemon=True)
        self.stop_flag = threading.Event()
        self.peak_used_mib = 0
        self.util_samples = []

    def run(self):
        while not self.stop_flag.is_set():
            try:
                out = subprocess.run(
                    [
                        "nvidia-smi",
                        "--query-gpu=memory.used,utilization.gpu",
                        "--format=csv,noheader,nounits",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=5,
                ).stdout.strip()
                used, util = [int(x) for x in out.split(",")]
                self.peak_used_mib = max(self.peak_used_mib, used)
                self.util_samples.append(util)
            except Exception:
                pass
            self.stop_flag.wait(0.5)

    def stop(self):
        self.stop_flag.set()
        self.join(timeout=3)
        mean_util = (
            round(sum(self.util_samples) / len(self.util_samples), 1)
            if self.util_samples
            else None
        )
        return self.peak_used_mib, mean_util


def free_vram_mib():
    import torch

    free, _total = torch.cuda.mem_get_info()
    return free // (1024 * 1024)


def adapt_pack_budget(free_mib):
    """Scale the production pack budget down to fit free VRAM.

    The live sidecar already holds several GB; the bench must fit
    alongside it. Full budget needs roughly 8 GB of headroom.
    """
    if free_mib >= 8000:
        return PROD_MAX_TEXTS, PROD_MAX_CHARS, False
    scale = max(0.125, free_mib / 8000.0)
    return (
        max(32, int(PROD_MAX_TEXTS * scale)),
        max(16384, int(PROD_MAX_CHARS * scale)),
        True,
    )


# ---------------------------------------------------------------------------
# Bench phases
# ---------------------------------------------------------------------------


def encode_all(enc, texts, max_texts, max_chars, sc):
    import numpy as np

    out = [None] * len(texts)
    for pack in sc.make_packs(texts, max_texts, max_chars):
        vecs = enc.encode_pack([texts[i] for i in pack])
        for i, v in zip(pack, vecs):
            out[i] = v
    return np.asarray(out, dtype=np.float32)


def bench_backend(name, sc, corpora, budget, reference_vecs):
    import numpy as np

    result = {"backend": name}
    max_texts, max_chars = budget
    t0 = time.time()
    enc = sc.load_backend(name)
    result["load_s"] = round(time.time() - t0, 1)
    result["dim"] = enc.dim

    throughput_texts, fidelity_texts, recall_corpus, questions, planted_pos = corpora

    # Warmup: one full untimed pass over the throughput corpus.
    # TensorRT builds an engine per distinct input shape on first
    # sight; length-sorted packs present several shapes, and those
    # builds must land in warmup, not in the timed run. The warmup
    # duration is reported (it is the cold-start cost a production
    # flip would pay once per shape, then cache to disk).
    t_warm = time.time()
    encode_all(enc, throughput_texts, max_texts, max_chars, sc)
    result["warmup_s"] = round(time.time() - t_warm, 1)

    sampler = VramSampler()
    sampler.start()
    t0 = time.time()
    encode_all(enc, throughput_texts, max_texts, max_chars, sc)
    elapsed = time.time() - t0
    peak_mib, mean_util = sampler.stop()
    result["chunks_per_s"] = round(len(throughput_texts) / elapsed, 1)
    result["throughput_s"] = round(elapsed, 1)
    result["peak_vram_used_mib"] = peak_mib
    result["gpu_util_mean_pct"] = mean_util

    # Fidelity vs PyTorch reference.
    vecs = encode_all(enc, fidelity_texts, max_texts, max_chars, sc)
    if reference_vecs is None:
        result["cosine_mean"] = 1.0
        result["cosine_min"] = 1.0
        reference_vecs = vecs
    else:
        cos = np.sum(vecs * reference_vecs, axis=1)
        result["cosine_mean"] = round(float(np.mean(cos)), 5)
        result["cosine_min"] = round(float(np.min(cos)), 5)

    # Recall@5 on planted pairs.
    corpus_vecs = encode_all(enc, recall_corpus, max_texts, max_chars, sc)
    q_vecs = encode_all(enc, questions, max_texts, max_chars, sc)
    sims = q_vecs @ corpus_vecs.T
    hits = 0
    for qi, pos in enumerate(planted_pos):
        top5 = np.argpartition(-sims[qi], 5)[:5]
        if pos in top5:
            hits += 1
    result["recall_at_5"] = round(hits / len(planted_pos), 3)

    enc.close()
    del enc
    gc.collect()
    try:
        import torch

        torch.cuda.empty_cache()
    except Exception:
        pass
    time.sleep(3)
    return result, reference_vecs


def run_one_backend(name, fragment_path, ref_path, budget):
    """Single-backend mode: runs in its own process so an OOM-kill
    (TensorRT engine build ate the bench process in run 4) cannot
    take the other backends' measurements with it. Corpora are
    seeded, so regeneration here matches the parent exactly."""
    import numpy as np

    import bge_m3_embeddings_sidecar as sc

    throughput_texts = make_throughput_corpus(2000)
    fidelity_texts = throughput_texts[:200]
    recall_corpus, questions, planted_pos = make_recall_corpus(5000, 50)
    corpora = (throughput_texts, fidelity_texts, recall_corpus, questions, planted_pos)
    reference_vecs = None
    if ref_path and os.path.exists(ref_path):
        reference_vecs = np.load(ref_path)
    result, reference_vecs = bench_backend(name, sc, corpora, budget, reference_vecs)
    if name == "pytorch" and ref_path:
        np.save(ref_path, reference_vecs)
    os.makedirs(os.path.dirname(fragment_path), exist_ok=True)
    with open(fragment_path, "w") as f:
        json.dump(result, f, indent=2)
    print(
        f"{name}: {result['chunks_per_s']} chunks/s, "
        f"cosine mean {result['cosine_mean']} min {result['cosine_min']}, "
        f"recall@5 {result['recall_at_5']}, peak VRAM {result['peak_vram_used_mib']} MiB",
        flush=True,
    )
    return 0


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=os.path.expanduser("~/workspace/embed-bench/bench-report.json"))
    ap.add_argument(
        "--backends",
        default="pytorch,onnx-trt,onnx-cuda",
        help="comma-separated backend list. onnx-int8 is out of the "
        "default set: bench run 5 measured it non-viable (dynamic "
        "INT8 on CUDA EP timed out at 1800s, <1.1 chunks/s). Pass "
        "--backends explicitly to re-measure it.",
    )
    ap.add_argument("--one-backend", default=None, help="run a single backend (subprocess mode)")
    ap.add_argument("--fragment", default=None, help="fragment JSON path for --one-backend")
    ap.add_argument("--ref", default=None, help="reference vectors .npy path")
    ap.add_argument("--max-texts", type=int, default=256)
    ap.add_argument("--max-chars", type=int, default=131072)
    args = ap.parse_args()

    if args.one_backend:
        return run_one_backend(
            args.one_backend, args.fragment, args.ref, (args.max_texts, args.max_chars)
        )

    import torch

    report = {
        "seed": SEED,
        "baseline_chunks_per_s": BASELINE_CHUNKS_PER_S,
        "backends": {},
    }
    if not torch.cuda.is_available():
        report["error"] = "CUDA unavailable on this host; bench must run on the GPU box"
        print(json.dumps(report, indent=2))
        return 1
    report["gpu"] = torch.cuda.get_device_name(0)
    report["versions"] = {"torch": torch.__version__}
    for mod in ("onnxruntime", "transformers", "sentence_transformers", "numpy"):
        try:
            m = __import__(mod)
            report["versions"][mod] = getattr(m, "__version__", "?")
        except Exception as e:
            report["versions"][mod] = f"unavailable: {e}"

    free_mib = free_vram_mib()
    total_mib = torch.cuda.get_device_properties(0).total_memory // (1024 * 1024)
    report["vram_total_mib"] = int(total_mib)
    report["vram_free_start_mib"] = int(free_mib)
    try:
        with open("/proc/meminfo") as f:
            mem = {line.split(":")[0]: int(line.split()[1]) // 1024 for line in f if ":" in line}
        report["ram_total_mib"] = mem.get("MemTotal")
        report["ram_available_start_mib"] = mem.get("MemAvailable")
    except Exception:
        pass
    max_texts, max_chars, adjusted = adapt_pack_budget(free_mib)
    report["pack_budget"] = {
        "max_texts": max_texts,
        "max_chars": max_chars,
        "adjusted_for_free_vram": adjusted,
    }
    # Keep the TRT workspace inside the free-VRAM envelope; the
    # sidecar reads this at import time. 1 GiB cap: run 4's engine
    # build was OOM-killed at a 2 GiB workspace next to prod.
    os.environ["EMBED_TRT_WORKSPACE_BYTES"] = str(
        min(1024 * 1024 * 1024, int(free_mib) * 1024 * 1024 // 4)
    )
    print(
        f"GPU {report['gpu']}: free VRAM {free_mib} MiB of {total_mib} MiB; "
        f"pack budget {max_texts} texts / {max_chars} chars"
        + (" (adjusted)" if adjusted else ""),
        flush=True,
    )

    if free_mib < 1500:
        report["error"] = (
            f"insufficient free VRAM ({free_mib} MiB) to bench alongside "
            "the live sidecar; re-run when the pilot is not holding the GPU"
        )
        _emit(report, args.out)
        return 0

    import bge_m3_embeddings_sidecar as sc

    # Export phase: build every ONNX graph in its own subprocess
    # BEFORE any backend loads. Exporting inside the bench process
    # (model + tracer + proto in RAM, next to the prod stack) got
    # the first bench run OOM-killed mid-fp16-export; subprocesses
    # free all export memory between graphs.
    report["exports"] = {}
    # Clear wreckage from the first bench run (OOM-killed during the
    # fp16 export, before atomic-rename exports existed): a partial
    # fp16 graph would otherwise be mistaken for a complete one.
    # The fp32 graph from that run completed cleanly and is kept.
    onnx_dir = sc.ONNX_DIR
    for stale in ("model-fp16.onnx", "model-fp16.onnx.tmp", "model.onnx.tmp", "model-int8.onnx.tmp"):
        p = os.path.join(onnx_dir, stale)
        if os.path.exists(p):
            os.remove(p)
            print(f"removed stale export artifact: {p}", flush=True)
    wanted = [b.strip() for b in args.backends.split(",") if b.strip()]
    for backend in ("onnx-trt", "onnx-cuda", "onnx-int8"):
        if backend not in wanted:
            continue
        print(f"=== export: {backend} ===", flush=True)
        t0 = time.time()
        proc = subprocess.run(
            [
                sys.executable,
                "-c",
                "import bge_m3_embeddings_sidecar as sc; "
                f"print(sc.ensure_onnx_graph({backend!r}))",
            ],
            cwd=HERE,
            capture_output=True,
            text=True,
            timeout=900,
        )
        entry = {"seconds": round(time.time() - t0, 1), "exit": proc.returncode}
        if proc.returncode != 0:
            # One retry: a kill here is usually transient host-RAM
            # pressure from the prod stack, not a broken export.
            print(f"export {backend}: exit {proc.returncode}, retrying once", flush=True)
            t0 = time.time()
            proc = subprocess.run(
                [
                    sys.executable,
                    "-c",
                    "import bge_m3_embeddings_sidecar as sc; "
                    f"print(sc.ensure_onnx_graph({backend!r}))",
                ],
                cwd=HERE,
                capture_output=True,
                text=True,
                timeout=900,
            )
            entry = {"seconds": round(time.time() - t0, 1), "exit": proc.returncode, "retried": True}
        if proc.returncode == 0:
            entry["graph"] = proc.stdout.strip().splitlines()[-1]
            print(f"export {backend}: {entry['graph']} in {entry['seconds']}s", flush=True)
        else:
            entry["error"] = (proc.stderr or proc.stdout)[-2000:]
            print(f"export {backend} FAILED:\n{entry['error']}", flush=True)
        report["exports"][backend] = entry
        _write_report(report, args.out)

    print("generating corpora ...", flush=True)
    throughput_texts = make_throughput_corpus(2000)
    fidelity_texts = throughput_texts[:200]
    recall_corpus, questions, planted_pos = make_recall_corpus(5000, 50)
    corpora = (throughput_texts, fidelity_texts, recall_corpus, questions, planted_pos)
    report["corpus"] = {
        "throughput_texts": len(throughput_texts),
        "avg_chars": round(sum(len(t) for t in throughput_texts) / len(throughput_texts)),
        "fidelity_texts": len(fidelity_texts),
        "recall_corpus": len(recall_corpus),
        "planted_pairs": len(planted_pos),
    }

    # Each backend runs in its own subprocess: run 4's in-process
    # loop lost onnx-cuda/onnx-int8 when the TensorRT engine build
    # OOM-killed the bench process. Reference vectors travel via a
    # .npy file written by the pytorch subprocess.
    out_dir = os.path.dirname(os.path.abspath(args.out))
    ref_path = os.path.join(out_dir, "reference-vecs.npy")
    for name in [b.strip() for b in args.backends.split(",") if b.strip()]:
        print(f"=== backend: {name} ===", flush=True)
        fragment = os.path.join(out_dir, f"fragment-{name}.json")
        if os.path.exists(fragment):
            os.remove(fragment)
        t0 = time.time()
        try:
            proc = subprocess.run(
                [
                    sys.executable,
                    os.path.abspath(__file__),
                    "--one-backend",
                    name,
                    "--fragment",
                    fragment,
                    "--ref",
                    ref_path,
                    "--max-texts",
                    str(max_texts),
                    "--max-chars",
                    str(max_chars),
                ],
                cwd=HERE,
                capture_output=True,
                text=True,
                # TRT gets an hour: engine build + warmup + bench.
                timeout=3600 if name == "onnx-trt" else 1800,
            )
            sys.stdout.write(proc.stdout[-3000:])
            if proc.returncode == 0 and os.path.exists(fragment):
                with open(fragment) as f:
                    report["backends"][name] = json.load(f)
            else:
                report["backends"][name] = {
                    "backend": name,
                    "error": f"subprocess exit {proc.returncode} after "
                    f"{round(time.time() - t0)}s",
                    "stderr_tail": (proc.stderr or "")[-2000:],
                }
                print(f"{name}: FAILED — subprocess exit {proc.returncode}", flush=True)
                print((proc.stderr or "")[-2000:], flush=True)
        except subprocess.TimeoutExpired:
            report["backends"][name] = {
                "backend": name,
                "error": "subprocess timeout",
            }
            print(f"{name}: FAILED — timeout", flush=True)
        # Incremental write: a later failure must not lose the
        # backends already measured.
        _write_report(report, args.out)
        time.sleep(3)

    _emit(report, args.out)
    return 0 if "pytorch" in report["backends"] and "error" not in report["backends"]["pytorch"] else 1


def _write_report(report, out_path):
    os.makedirs(os.path.dirname(out_path), exist_ok=True)
    with open(out_path, "w") as f:
        json.dump(report, f, indent=2)


def _emit(report, out_path):
    _write_report(report, out_path)
    print("\n=== human summary ===")
    for name, r in report.get("backends", {}).items():
        if "error" in r:
            print(f"{name:12s} FAILED: {r['error']}")
        else:
            gain = r["chunks_per_s"] / BASELINE_CHUNKS_PER_S
            print(
                f"{name:12s} {r['chunks_per_s']:7.1f} chunks/s ({gain:.2f}x vs 112 baseline)  "
                f"cosine {r['cosine_mean']:.4f}/{r['cosine_min']:.4f}  "
                f"recall@5 {r['recall_at_5']:.2f}  load {r['load_s']}s warmup {r.get('warmup_s', '?')}s  "
                f"peakVRAM {r['peak_vram_used_mib']}MiB"
            )
    print("===BENCH_JSON_BEGIN===")
    print(json.dumps(report, indent=2))
    print("===BENCH_JSON_END===")
    print(f"report written to {out_path}")


if __name__ == "__main__":
    sys.exit(main())
