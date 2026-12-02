#!/usr/bin/env python3
"""Phase B gate scorer — backend-agnostic.

Scores any backend's merged-record outputs against the pilot
single-chunk baseline on the golden set. The Bedrock Batch arm
(batch-gates collect) and the Spot vLLM arm both emit the same
outputs JSONL shape, so both are scored identically here.

Inputs:
  --golden    golden_records.jsonl   {rid, family, doc_id, title, chunk_ids[], texts[]}
  --baseline  baseline_outputs.jsonl {chunk_id, family, doc_id, entities[{name,kind}], relations[[s,o]], kw[]}
  --outputs   outputs.jsonl          {record_id, text, error, input_tokens, output_tokens}
              record_id may carry an arm prefix ("g1-", "g6m-", "g7-",
              "spot-"); --prefix strips it before matching golden rids.
              With no prefix, record_id must equal the golden rid.
  --group     chunks per record (5 default; 8 for the G7 arm). The
              golden set is group-5; for group-8 outputs pass the
              group-8 records file as --golden instead.

Output: JSON report (stdout or --out) with per-family + overall
entity F1 (strict + fuzzy token-Jaccard >= 0.8, greedy matching —
mirrors the Rust scorer), relation-pair F1, kw Jaccard, chunk-id
completeness / fallback rate, and token stats + Bedrock/Spot cost
projections from measured tokens.

Scoring semantics mirror tools/batch_gates/gates-bin/src/main.rs
(norm_name, match_names, f1) so the two scorers agree.
"""
import argparse
import json
import re
import sys
from collections import defaultdict

PRICE_IN = 0.0773
PRICE_OUT = 0.3090
MAX_TOKENS = 4096
CORPUS_CHUNKS = 172_483_852  # sum of family chunks (pilot-measured)


def norm_name(s):
    # Mirror Rust char::is_alphanumeric (Unicode Alphabetic + Nd/Nl/No):
    # keep letters, marks (Devanagari vowel signs/virama), and numbers.
    # Python str.isalnum drops combining marks and would split
    # Devanagari names that the Rust scorer keeps whole.
    import unicodedata

    s = s.lower()
    s = "".join(
        c if (unicodedata.category(c)[0] in "LMN" or c.isspace()) else " " for c in s
    )
    return " ".join(s.split())


def token_jaccard(a, b):
    sa, sb = set(a.split()), set(b.split())
    if not sa or not sb:
        return 0.0
    return len(sa & sb) / len(sa | sb)


def match_names(pred, refr):
    used = [False] * len(refr)
    tp_strict = tp_fuzzy = 0
    for p in pred:
        hit = None
        for i, r in enumerate(refr):
            if not used[i] and r == p:
                hit = i
                break
        if hit is not None:
            used[hit] = True
            tp_strict += 1
            tp_fuzzy += 1
            continue
        best, best_j = None, 0.0
        for i, r in enumerate(refr):
            if used[i]:
                continue
            j = token_jaccard(p, r)
            if j >= 0.8 and j > best_j:
                best, best_j = i, j
        if best is not None:
            used[best] = True
            tp_fuzzy += 1
    return tp_strict, tp_fuzzy


def f1(tp, pred, refr):
    p = tp / pred if pred else 0.0
    r = tp / refr if refr else 0.0
    f = 2 * p * r / (p + r) if (p + r) > 0 else 0.0
    return p, r, f


def strip_reasoning(t):
    for op, cl in (("<reasoning>", "</reasoning>"), ("<think>", "</think>")):
        if t.startswith(op):
            end = t.find(cl)
            if end >= 0:
                return t[end + len(cl):].lstrip()
    return t


def repair_escapes(s):
    valid = '"\\/bfnrtu'
    out, i = [], 0
    while i < len(s):
        c = s[i]
        if c == "\\":
            nxt = s[i + 1] if i + 1 < len(s) else ""
            if nxt and nxt in valid:
                out.append(c)
                out.append(nxt)
                i += 2
                continue
            out.append("\\\\")
            i += 1
        else:
            out.append(c)
            i += 1
    return "".join(out)


def parse_merged(raw):
    if not raw:
        return None
    t = strip_reasoning(raw.strip())
    for pre in ("```json", "```"):
        if t.startswith(pre):
            t = t[len(pre):]
            break
    if t.endswith("```"):
        t = t[:-3]
    t = t.strip()
    start = t.find("{")
    if start < 0:
        return None
    span = t[start:]
    span_end = span[: span.rfind("}") + 1] if "}" in span else span
    for cand in (span, span_end, repair_escapes(span), repair_escapes(span_end)):
        try:
            v = json.loads(cand)
        except Exception:
            continue
        if isinstance(v, dict) and isinstance(v.get("items"), list):
            return v
    return None


def pct(sorted_vals, q):
    if not sorted_vals:
        return 0
    idx = round((len(sorted_vals) - 1) * q)
    return sorted_vals[min(idx, len(sorted_vals) - 1)]


class FamScore:
    def __init__(self):
        self.chunks = 0
        self.ent_tp_strict = self.ent_tp_fuzzy = 0
        self.ent_pred = self.ent_ref = 0
        self.rel_tp = self.rel_pred = self.rel_ref = 0
        self.kw_jaccard_sum = 0.0
        self.kw_n = 0
        self.predicates = defaultdict(int)

    def add(self, other):
        for k in ("chunks", "ent_tp_strict", "ent_tp_fuzzy", "ent_pred", "ent_ref",
                  "rel_tp", "rel_pred", "rel_ref", "kw_n"):
            setattr(self, k, getattr(self, k) + getattr(other, k))
        self.kw_jaccard_sum += other.kw_jaccard_sum
        for k, v in other.predicates.items():
            self.predicates[k] += v

    def to_json(self):
        ep, er, ef = f1(self.ent_tp_fuzzy, self.ent_pred, self.ent_ref)
        eps, ers, efs = f1(self.ent_tp_strict, self.ent_pred, self.ent_ref)
        rp, rr, rf = f1(self.rel_tp, self.rel_pred, self.rel_ref)
        preds = sorted(self.predicates.items(), key=lambda kv: -kv[1])[:12]
        return {
            "chunks": self.chunks,
            "entities": {"pred": self.ent_pred, "ref": self.ent_ref,
                         "tp_strict": self.ent_tp_strict, "tp_fuzzy": self.ent_tp_fuzzy,
                         "precision_fuzzy": ep, "recall_fuzzy": er, "f1_fuzzy": ef,
                         "precision_strict": eps, "recall_strict": ers, "f1_strict": efs},
            "relations_pairs": {"pred": self.rel_pred, "ref": self.rel_ref, "tp": self.rel_tp,
                                "precision": rp, "recall": rr, "f1": rf},
            "top_predicates": preds,
            "kw_jaccard_mean": self.kw_jaccard_sum / self.kw_n if self.kw_n else 0.0,
            "kw_n": self.kw_n,
        }


def score_record(items_by_id, rec, baseline, sc):
    for ci, cid in enumerate(rec["chunk_ids"]):
        sc.chunks += 1
        item = items_by_id.get(f"c{ci + 1}")
        base = baseline.get(cid, {})
        ref_names = [norm_name(e["name"]) for e in base.get("entities", [])]
        ref_rels = {(norm_name(s), norm_name(o)) for s, o in base.get("relations", [])}
        pred_names, pred_rels = [], set()
        if item:
            for trip in item.get("r", []) or []:
                if len(trip) == 3:
                    sc.predicates[str(trip[1]).upper()] += 1
            pred_names = [norm_name(str(n)) for n, *_ in (item.get("e", []) or []) if norm_name(str(n))]
            pred_rels = set()
            for trip in item.get("r", []) or []:
                if isinstance(trip, (list, tuple)) and len(trip) == 3:
                    s, o = norm_name(str(trip[0])), norm_name(str(trip[2]))
                    if s and o:
                        pred_rels.add((s, o))
        tps, tpf = match_names(pred_names, ref_names)
        sc.ent_tp_strict += tps
        sc.ent_tp_fuzzy += tpf
        sc.ent_pred += len(pred_names)
        sc.ent_ref += len(ref_names)
        sc.rel_tp += len(pred_rels & ref_rels)
        sc.rel_pred += len(pred_rels)
        sc.rel_ref += len(ref_rels)
        if item:
            pred_kw = {norm_name(str(k)) for k in (item.get("kw", []) or [])}
            ref_kw = set(base.get("kw", []))
            if pred_kw and ref_kw:
                sc.kw_jaccard_sum += len(pred_kw & ref_kw) / len(pred_kw | ref_kw)
                sc.kw_n += 1


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--golden", required=True)
    ap.add_argument("--baseline", required=True)
    ap.add_argument("--outputs", required=True)
    ap.add_argument("--prefix", default="", help="record_id prefix to strip (e.g. g1-)")
    ap.add_argument("--group", type=int, default=5)
    ap.add_argument("--strip-rate", type=float, default=0.12)
    ap.add_argument("--routing-rate", type=float, default=0.0)
    ap.add_argument("--dedupe-rate", type=float, default=0.0)
    ap.add_argument("--out", default="")
    args = ap.parse_args()

    golden = [json.loads(l) for l in open(args.golden) if l.strip()]
    baseline = {}
    for l in open(args.baseline):
        if l.strip():
            b = json.loads(l)
            baseline[b["chunk_id"]] = b
    outputs = {}
    raw_outputs = []
    for l in open(args.outputs):
        if not l.strip():
            continue
        o = json.loads(l)
        raw_outputs.append(o)
        rid = o["record_id"]
        if args.prefix and rid.startswith(args.prefix):
            rid = rid[len(args.prefix):]
        outputs[rid] = o

    fam_scores = defaultdict(FamScore)
    overall = FamScore()
    recs = recs_fallback = 0
    chunks_total = chunks_missing = parse_failed = omitted_base_empty = 0
    per_fam_fb = defaultdict(lambda: [0, 0, 0, 0])
    for rec in golden:
        recs += 1
        e = per_fam_fb[rec["family"]]
        e[0] += 1
        o = outputs.get(rec["rid"])
        merged = parse_merged(o.get("text")) if o and not o.get("error") else None
        items_by_id = {}
        if merged:
            for it in merged.get("items", []):
                if isinstance(it, dict) and it.get("id"):
                    items_by_id[it["id"]] = it
        rec_fallback = merged is None
        if merged is None:
            parse_failed += 1
        for ci, cid in enumerate(rec["chunk_ids"]):
            chunks_total += 1
            e[2] += 1
            if f"c{ci + 1}" not in items_by_id:
                base = baseline.get(cid, {})
                base_empty = not base.get("entities") and not base.get("relations")
                # Legitimately omitted-empty: the pilot baseline
                # also found nothing in this chunk (the Rust gate
                # additionally requires strip-classification; this
                # scorer has no strip rules, so baseline-empty is
                # the proxy and is reported separately).
                if base_empty:
                    omitted_base_empty += 1
                else:
                    chunks_missing += 1
                    e[3] += 1
                    rec_fallback = True
        if rec_fallback:
            recs_fallback += 1
            e[1] += 1
        sc = fam_scores[rec["family"]]
        score_record(items_by_id, rec, baseline, sc)
        score_record(items_by_id, rec, baseline, overall)

    ok_outputs = [o for o in raw_outputs if not o.get("error")]
    ins = sorted(o.get("input_tokens", 0) for o in ok_outputs)
    outs = sorted(o.get("output_tokens", 0) for o in ok_outputs)
    truncation = sum(1 for o in ok_outputs if o.get("output_tokens", 0) >= MAX_TOKENS - 8)
    in_mean = sum(ins) / len(ins) if ins else 0.0
    out_mean = sum(outs) / len(outs) if outs else 0.0
    records = CORPUS_CHUNKS * (1 - args.strip_rate) * (1 - args.routing_rate) * (1 - args.dedupe_rate) / args.group
    batch_usd = records * (in_mean * PRICE_IN + out_mean * PRICE_OUT) / 1e6
    sec_per_rec = in_mean / 35000.0 + out_mean / 7000.0
    spot = {f"usd_{p:.2f}_per_hour": {"usd_per_record": sec_per_rec / 3600 * p,
                                      "corpus_usd": sec_per_rec / 3600 * p * records}
            for p in (3.5, 4.25, 5.0)}

    report = {
        "arm": {"outputs_file": args.outputs, "prefix": args.prefix, "group": args.group},
        "quality_overall": overall.to_json(),
        "quality_by_family": {f: s.to_json() for f, s in sorted(fam_scores.items())},
        "completeness": {
            "records": recs,
            "records_needing_fallback": recs_fallback,
            "fallback_rate_records": recs_fallback / recs if recs else 0.0,
            "parse_failed_records": parse_failed,
            "chunks_total": chunks_total,
            "chunks_missing_or_omitted": chunks_missing,
            "chunks_omitted_baseline_empty": omitted_base_empty,
            "per_family": {f: {"records": v[0], "fallback_records": v[1], "chunks": v[2], "missing_chunks": v[3]}
                           for f, v in sorted(per_fam_fb.items())},
        },
        "tokens": {
            "records": len(raw_outputs),
            "errors": len(raw_outputs) - len(ok_outputs),
            "in_mean": in_mean, "in_p95": pct(ins, 0.95), "in_p99": pct(ins, 0.99),
            "out_mean": out_mean, "out_p50": pct(outs, 0.50),
            "out_p95": pct(outs, 0.95), "out_p99": pct(outs, 0.99),
            "out_max": outs[-1] if outs else 0,
            "truncation_suspects": truncation,
            "arm_cost_usd": (sum(ins) * PRICE_IN + sum(outs) * PRICE_OUT) / 1e6,
        },
        "projection": {
            "assumptions": {"strip_rate": args.strip_rate, "routing_rate": args.routing_rate,
                            "dedupe_rate": args.dedupe_rate, "group": args.group,
                            "corpus_chunks": CORPUS_CHUNKS},
            "llm_records": records,
            "bedrock_batch_usd": batch_usd,
            "spot_equivalent": {"seconds_per_record": sec_per_rec, "rates": spot,
                                "wall_hours_by_fleet": {f"fleet_{n}": records * sec_per_rec / 3600 / n
                                                        for n in (1, 4, 8, 16)}},
        },
    }
    text = json.dumps(report, indent=1)
    if args.out:
        open(args.out, "w").write(text)
    print(text)


if __name__ == "__main__":
    main()
