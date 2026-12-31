#!/usr/bin/env python3
"""PDF worker for the translation engine.

Exact-format rule: the ORIGINAL pdf is the template. Google Translate only
supplies translated words. This worker maps translated text blocks back into
the original text boxes, leaving page size, images, tables, lines, colors,
headers and footers untouched.
"""
import argparse
import json
import os
import re
import sys

import pymupdf

FONT_CANDIDATES = [
    # (unicode range start, end, font file) - script specific first
    (0x0900, 0x097F, "/usr/share/fonts/truetype/noto/NotoSansDevanagari-Regular.ttf"),
    (0x0980, 0x09FF, "/usr/share/fonts/truetype/noto/NotoSansBengali-Regular.ttf"),
    (0x0A00, 0x0A7F, "/usr/share/fonts/truetype/noto/NotoSansGurmukhi-Regular.ttf"),
    (0x0A80, 0x0AFF, "/usr/share/fonts/truetype/noto/NotoSansGujarati-Regular.ttf"),
    (0x0B00, 0x0B7F, "/usr/share/fonts/truetype/noto/NotoSansOriya-Regular.ttf"),
    (0x0B80, 0x0BFF, "/usr/share/fonts/truetype/noto/NotoSansTamil-Regular.ttf"),
    (0x0C00, 0x0C7F, "/usr/share/fonts/truetype/noto/NotoSansTelugu-Regular.ttf"),
    (0x0C80, 0x0CFF, "/usr/share/fonts/truetype/noto/NotoSansKannada-Regular.ttf"),
    (0x0D00, 0x0D7F, "/usr/share/fonts/truetype/noto/NotoSansMalayalam-Regular.ttf"),
    (0x0600, 0x06FF, "/usr/share/fonts/truetype/noto/NotoSansArabic-Regular.ttf"),
    (0x4E00, 0x9FFF, "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc"),
    (0x3040, 0x30FF, "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc"),
    (0xAC00, 0xD7AF, "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc"),
]
DEFAULT_FONT = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"
BOLD_FONT = "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf"


def pick_font(text, bold=False):
    for ch in text:
        cp = ord(ch)
        if cp < 128:
            continue
        for lo, hi, path in FONT_CANDIDATES:
            if lo <= cp <= hi and os.path.exists(path):
                return path
    if bold and os.path.exists(BOLD_FONT):
        return BOLD_FONT
    return DEFAULT_FONT


def emit(obj):
    print(json.dumps(obj), flush=True)


def cmd_info(args):
    doc = pymupdf.open(args.input)
    emit({"pages": len(doc), "bytes": os.path.getsize(args.input),
          "page_sizes": [[round(p.rect.width, 2), round(p.rect.height, 2)] for p in doc][:5]})


def save_range(doc, start, end, path):
    """Save pages [start, end) 0-based to path, return file size."""
    out = pymupdf.open()
    out.insert_pdf(doc, from_page=start, to_page=end - 1)
    out.save(path, garbage=3, deflate=True)
    out.close()
    return os.path.getsize(path)


def cmd_plan(args):
    """Split into chunks of max_pages AND max_bytes, whichever hits first."""
    doc = pymupdf.open(args.input)
    total = len(doc)
    os.makedirs(args.out_dir, exist_ok=True)
    chunks = []
    start = 0
    idx = 1
    while start < total:
        end = min(start + args.max_pages, total)
        path = os.path.join(args.out_dir, f"chunk-{idx:03d}.pdf")
        size = save_range(doc, start, end, path)
        # Shrink by page count until under the byte limit (binary search).
        while size > args.max_bytes and end - start > 1:
            lo, hi = start + 1, end - 1
            best = None
            while lo <= hi:
                mid = (lo + hi) // 2
                trial = path + ".trial"
                s = save_range(doc, start, mid, trial)
                if s <= args.max_bytes:
                    best = (mid, s)
                    lo = mid + 1
                else:
                    hi = mid - 1
                if os.path.exists(trial):
                    os.remove(trial)
            if best is None:
                end = start + 1
            else:
                end = best[0]
            size = save_range(doc, start, end, path)
            break
        chunks.append({"index": idx, "start_page": start + 1, "end_page": end,
                       "pages": end - start, "path": os.path.abspath(path),
                       "bytes": size,
                       "over_limit_single_page": size > args.max_bytes})
        start = end
        idx += 1
    emit({"total_pages": total, "chunks": chunks})


def extract_blocks(doc):
    """Text units with exact geometry, per page, in reading order.

    Paragraph lines stacked vertically cluster into one unit. Table cells
    sitting side by side on the same line stay separate units, so each cell
    is replaced in its own exact box.
    """
    pages = []
    for pno, page in enumerate(doc):
        lines = []
        data = page.get_text("dict")
        for block in data["blocks"]:
            if block.get("type") != 0:
                continue
            for line in block["lines"]:
                text = "".join(s["text"] for s in line["spans"]).strip()
                text = re.sub(r"\s+", " ", text)
                if not text:
                    continue
                dom = max(line["spans"], key=lambda s: len(s["text"]))
                lines.append({
                    "page": pno,
                    "bbox": [round(v, 2) for v in line["bbox"]],
                    "text": text,
                    "size": round(dom["size"], 2),
                    "font": dom["font"],
                    "color": dom["color"],
                    "flags": dom["flags"],
                })
        lines.sort(key=lambda b: (round(b["bbox"][1] / 6), b["bbox"][0]))
        units = []
        for ln in lines:
            if units:
                u = units[-1]
                gap = ln["bbox"][1] - u["bbox"][3]
                same_column = abs(ln["bbox"][0] - u["bbox"][0]) < 40
                same_style = abs(ln["size"] - u["size"]) <= max(1.5, u["size"] * 0.2) and ln["color"] == u["color"]
                if  -3 <= gap < u["size"] * 0.55 and same_column and same_style:
                    u["text"] = (u["text"] + " " + ln["text"]).strip()
                    u["bbox"] = [min(u["bbox"][0], ln["bbox"][0]), min(u["bbox"][1], ln["bbox"][1]),
                                 max(u["bbox"][2], ln["bbox"][2]), max(u["bbox"][3], ln["bbox"][3])]
                    continue
            units.append(dict(ln))
        pages.append(units)
    return pages


def cmd_extract_map(args):
    doc = pymupdf.open(args.input)
    pages = extract_blocks(doc)
    with open(args.output, "w", encoding="utf-8") as f:
        json.dump({"pages": pages}, f, ensure_ascii=False)
    emit({"pages": len(doc), "blocks": sum(len(p) for p in pages)})


def wrap_lines(text, font, fontsize, width):
    words = text.split()
    if not words:
        return 0
    lines, cur = 1, ""
    for w in words:
        trial = (cur + " " + w).strip()
        if _text_width(trial, fontsize) <= width or not cur:
            cur = trial
        else:
            lines += 1
            cur = w
    return lines


def fit_fontsize(text, font_path, orig_size, width, height):
    """Largest size <= original that fits the original box. Never grows."""
    size = orig_size
    while size >= max(4.0, orig_size * 0.5):
        lines = wrap_lines(text, None, size, width)
        if lines * size * 1.18 <= height + 2:
            return size, size < orig_size - 0.01
        size -= 0.5
    return max(4.0, orig_size * 0.5), True



_FONT_CACHE = {}

def _font(path):
    if path not in _FONT_CACHE:
        _FONT_CACHE[path] = pymupdf.Font(fontfile=path)
    return _FONT_CACHE[path]

def _segments(text, bold=False):
    """Split text into (segment, font_path) runs by script, so mixed
    Hindi + English text renders with a font that has every glyph."""
    runs = []
    for ch in text:
        path = pick_font(ch, bold=bold) if ord(ch) > 127 else (BOLD_FONT if bold and os.path.exists(BOLD_FONT) else DEFAULT_FONT)
        if runs and runs[-1][1] == path:
            runs[-1][0] += ch
        else:
            runs.append([ch, path])
    return [(t, f) for t, f in runs]

def _text_width(text, size, bold=False):
    return sum(_font(f).text_length(t, size) for t, f in _segments(text, bold))

def insert_mixed(page, rect, text, size, color=(0, 0, 0), align=0, bold=False):
    """Wrap and draw text inside rect, exact box, mixed-script safe."""
    words = text.split()
    lines, cur = [], ""
    for w in words:
        trial = (cur + " " + w).strip()
        if _text_width(trial, size, bold) <= rect.width or not cur:
            cur = trial
        else:
            lines.append(cur); cur = w
    if cur:
        lines.append(cur)
    writer = pymupdf.TextWriter(page.rect)
    y = rect.y0 + size * 0.95
    for line in lines:
        lw = _text_width(line, size, bold)
        x = rect.x0 + (max(0, (rect.width - lw) / 2) if align == 1 else 0)
        for seg, fpath in _segments(line, bold):
            writer.append((x, y), seg, font=_font(fpath), fontsize=size)
            x += _font(fpath).text_length(seg, size)
        y += size * 1.18
    writer.write_text(page, color=color)

def map_blocks(orig_pages, trans_pages):
    """Pair original blocks with translated blocks page by page."""
    pairs, unmapped = [], 0
    for pno, orig in enumerate(orig_pages):
        trans = trans_pages[pno] if pno < len(trans_pages) else []
        if len(trans) == len(orig):
            pairs.extend(zip(orig, trans))
            continue
        # Greedy nearest-center matching when Google merges/splits blocks.
        remaining = list(trans)
        for ob in orig:
            if not remaining:
                unmapped += 1
                continue
            ocx = (ob["bbox"][0] + ob["bbox"][2]) / 2
            ocy = (ob["bbox"][1] + ob["bbox"][3]) / 2
            def dist(tb):
                tcx = (tb["bbox"][0] + tb["bbox"][2]) / 2
                tcy = (tb["bbox"][1] + tb["bbox"][3]) / 2
                return (ocx - tcx) ** 2 + (ocy - tcy) ** 2
            best = min(remaining, key=dist)
            remaining.remove(best)
            pairs.append((ob, best))
    return pairs, unmapped



EXPECTED_SCRIPT = {
    "hi": (0x0900, 0x097F), "mr": (0x0900, 0x097F), "ne": (0x0900, 0x097F),
    "bn": (0x0980, 0x09FF), "pa": (0x0A00, 0x0A7F), "gu": (0x0A80, 0x0AFF),
    "or": (0x0B00, 0x0B7F), "ta": (0x0B80, 0x0BFF), "te": (0x0C00, 0x0C7F),
    "kn": (0x0C80, 0x0CFF), "ml": (0x0D00, 0x0D7F),
    "ar": (0x0600, 0x06FF), "ur": (0x0600, 0x06FF), "fa": (0x0600, 0x06FF),
    "th": (0x0E00, 0x0E7F), "lo": (0x0E80, 0x0EFF),
    "zh": (0x4E00, 0x9FFF), "ja": (0x3040, 0x30FF), "ko": (0xAC00, 0xD7AF),
    "ru": (0x0400, 0x04FF), "uk": (0x0400, 0x04FF), "bg": (0x0400, 0x04FF),
    "el": (0x0370, 0x03FF), "he": (0x0590, 0x05FF),
}

def garbled_ratio(trans_pages, target):
    """Share of letters outside the target script + Latin. Google PDFs for
    Indic scripts often extract with broken ToUnicode maps: visually fine,
    but the extracted text is garbage and must not be re-inserted."""
    rng = EXPECTED_SCRIPT.get((target or "")[:2])
    if not rng:
        return 0.0
    total = bad = 0
    for blocks in trans_pages:
        for b in blocks:
            for ch in b["text"]:
                if not ch.isspace() and not ch.isdigit() and ch not in ".,;:!?()[]{}-_/\\'\"@#%&*+=<>|~`":
                    total += 1
                    cp = ord(ch)
                    if not (cp < 0x250 or rng[0] <= cp <= rng[1]):
                        bad += 1
    return (bad / total) if total else 0.0

def google_clean(translated_path, orig_doc, output):
    """Fallback exact-format mode: keep Google's visually correct page,
    remove its banner, restore exact original page size.

    Google keeps link underlines (and footnote markers) at their ORIGINAL
    positions in the page background image, while translated text moves.
    So: erase original-position blue underlines, then redraw the underline
    under the translated blue link text at its new position."""
    doc = pymupdf.open(translated_path)
    for pno, page in enumerate(doc):
        # 1) Banner removal (text only, keep background image).
        for inst in page.search_for("Machine Translated by Google"):
            r = pymupdf.Rect(inst); r.x0 -= 2; r.y0 -= 2; r.x1 += 2; r.y1 += 2
            page.add_redact_annot(r)
        try:
            page.apply_redactions(images=pymupdf.PDF_REDACT_IMAGE_NONE,
                                  graphics=pymupdf.PDF_REDACT_LINE_ART_NONE,
                                  text=pymupdf.PDF_REDACT_TEXT_REMOVE)
        except TypeError:
            page.apply_redactions(images=pymupdf.PDF_REDACT_IMAGE_NONE)
        # 2) Erase original-position blue link underlines from background.
        if pno < len(orig_doc):
            stale = []
            for d in orig_doc[pno].get_drawings():
                r = d["rect"]; fill = d.get("fill") or (0, 0, 0)
                if r.width > 15 and r.height < 4 and fill[2] > 0.8 and fill[0] < 0.2:
                    stale.append(r)
            for r in stale:
                rr = pymupdf.Rect(r.x0 - 1, r.y0 - 1.5, r.x1 + 1, r.y1 + 1.5)
                page.add_redact_annot(rr, fill=(1, 1, 1))
            if stale:
                try:
                    page.apply_redactions(images=pymupdf.PDF_REDACT_IMAGE_PIXELS,
                                          graphics=pymupdf.PDF_REDACT_LINE_ART_NONE,
                                          text=pymupdf.PDF_REDACT_TEXT_NONE)
                except TypeError:
                    page.apply_redactions(images=pymupdf.PDF_REDACT_IMAGE_PIXELS)
            # 3) Redraw underline under translated blue link text.
            link_rects = []
            for block in page.get_text("dict")["blocks"]:
                if block.get("type") != 0:
                    continue
                for line in block["lines"]:
                    blue = [sp for sp in line["spans"] if sp["color"] == 238 and len(sp["text"].strip()) > 1]
                    if blue:
                        x0 = min(sp["bbox"][0] for sp in blue)
                        x1 = max(sp["bbox"][2] for sp in blue)
                        y1 = max(sp["bbox"][3] for sp in blue)
                        if x1 - x0 > 15:
                            link_rects.append((x0, x1, y1))
            for x0, x1, y1 in link_rects:
                page.draw_line(pymupdf.Point(x0, y1 + 0.5), pymupdf.Point(x1, y1 + 0.5),
                               color=(0, 0, 0.933), width=0.8)
            rect = orig_doc[pno].rect
            page.set_mediabox(rect)
            page.set_cropbox(rect)
    try:
        doc.subset_fonts()
    except Exception:
        pass
    doc.save(output, garbage=3, deflate=True)
    return doc

def cmd_rebuild(args):
    """Rebuild final chunk on the ORIGINAL template. Only text changes."""
    orig = pymupdf.open(args.original)
    trans = pymupdf.open(args.translated)
    orig_pages = extract_blocks(orig)
    trans_pages = extract_blocks(trans)
    ratio = garbled_ratio(trans_pages, getattr(args, "target", ""))
    if ratio > 0.02:
        check = google_clean(args.translated, orig, args.output)
        report = {
            "mode": "google_cleaned_exact_page",
            "reason": f"translated text extraction garbled ({ratio:.0%} outside target script); kept Google page, removed banner, restored exact page size",
            "pages_original": len(orig), "pages_output": len(check),
            "page_sizes_match": all(abs(a.rect.width - b.rect.width) < 0.5 and abs(a.rect.height - b.rect.height) < 0.5 for a, b in zip(orig, check)),
            "blocks_mapped": 0, "blocks_unmapped": 0, "blocks_font_shrunk_to_fit": 0,
        }
        report["ok"] = report["pages_original"] == report["pages_output"] and report["page_sizes_match"]
        if args.report:
            with open(args.report, "w", encoding="utf-8") as f:
                json.dump(report, f, indent=2)
        emit(report)
        return
    pairs, unmapped = map_blocks(orig_pages, trans_pages)

    out = pymupdf.open(args.original)  # original = template, untouched layout
    # 1) Redact only the original text boxes. Images and line art stay.
    by_page = {}
    for ob, tb in pairs:
        by_page.setdefault(ob["page"], []).append((ob, tb))
    for pno, items in by_page.items():
        page = out[pno]
        for ob, _ in items:
            r = pymupdf.Rect(ob["bbox"])
            r.x0 -= 1; r.y0 -= 1; r.x1 += 1; r.y1 += 1
            page.add_redact_annot(r)
        try:
            page.apply_redactions(
                images=pymupdf.PDF_REDACT_IMAGE_NONE,
                graphics=pymupdf.PDF_REDACT_LINE_ART_NONE,
                text=pymupdf.PDF_REDACT_TEXT_REMOVE,
            )
        except TypeError:
            page.apply_redactions(images=pymupdf.PDF_REDACT_IMAGE_NONE)
    # 2) Insert translated text into the exact same boxes.
    shrunk = 0
    for pno, items in by_page.items():
        page = out[pno]
        for ob, tb in items:
            text = tb["text"]
            bold = bool(ob["flags"] & 16) or "bold" in ob["font"].lower()
            font_path = pick_font(text, bold=bold)
            rect = pymupdf.Rect(ob["bbox"])
            width = max(10, rect.width)
            height = max(ob["size"] * 1.3, rect.height)
            size, did_shrink = fit_fontsize(text, font_path, ob["size"], width, height)
            shrunk += 1 if did_shrink else 0
            color = ob["color"]
            rgb = ((color >> 16 & 255) / 255, (color >> 8 & 255) / 255, (color & 255) / 255)
            # Center single-line blocks that were centered on the page.
            align = 0
            cx = (rect.x0 + rect.x1) / 2
            if abs(cx - page.rect.width / 2) < 12 and rect.height < ob["size"] * 2:
                align = 1
            insert_rect = pymupdf.Rect(rect.x0, rect.y0, rect.x1, rect.y0 + height + size)
            insert_mixed(page, insert_rect, text, size, color=rgb, align=align, bold=bold)
    try:
        out.subset_fonts()
    except Exception:
        pass
    out.save(args.output, garbage=3, deflate=True)

    # 3) Verify exact-format rule.
    check = pymupdf.open(args.output)
    report = {
        "mode": "rebuilt_on_original_template",
        "pages_original": len(orig),
        "pages_output": len(check),
        "page_sizes_match": all(
            abs(a.rect.width - b.rect.width) < 0.5 and abs(a.rect.height - b.rect.height) < 0.5
            for a, b in zip(orig, check)),
        "images_original": sum(len(p.get_images()) for p in orig),
        "images_output": sum(len(p.get_images()) for p in check),
        "blocks_mapped": len(pairs),
        "blocks_unmapped": unmapped,
        "blocks_font_shrunk_to_fit": shrunk,
    }
    report["ok"] = (report["pages_original"] == report["pages_output"]
                    and report["page_sizes_match"]
                    and report["images_original"] == report["images_output"])
    if args.report:
        with open(args.report, "w", encoding="utf-8") as f:
            json.dump(report, f, indent=2)
    emit(report)


# Small built-in word map used ONLY by automated tests to simulate a Google
# output file, so the exact-format rebuild can be verified offline.
MOCK_HI = {"the": "यह", "document": "दस्तावेज़", "translation": "अनुवाद",
           "engine": "इंजन", "page": "पृष्ठ", "chapter": "अध्याय",
           "introduction": "परिचय", "conclusion": "निष्कर्ष", "table": "तालिका",
           "report": "रिपोर्ट", "system": "प्रणाली", "design": "डिज़ाइन",
           "sample": "नमूना", "format": "प्रारूप", "exact": "सटीक",
           "text": "पाठ", "only": "केवल", "changes": "बदलता है"}


def cmd_mock_translate(args):
    doc = pymupdf.open(args.input)
    pages = extract_blocks(doc)
    out = pymupdf.open(args.input)
    for pno, blocks in enumerate(pages):
        page = out[pno]
        for b in blocks:
            page.add_redact_annot(pymupdf.Rect(b["bbox"]))
        try:
            page.apply_redactions(images=pymupdf.PDF_REDACT_IMAGE_NONE,
                                  graphics=pymupdf.PDF_REDACT_LINE_ART_NONE,
                                  text=pymupdf.PDF_REDACT_TEXT_REMOVE)
        except TypeError:
            page.apply_redactions(images=pymupdf.PDF_REDACT_IMAGE_NONE)
        for b in blocks:
            words = []
            for w in b["text"].split():
                key = re.sub(r"[^a-z]", "", w.lower())
                words.append(MOCK_HI.get(key, w))
            text = " ".join(words)
            font_path = pick_font(text)
            rect = pymupdf.Rect(b["bbox"])
            size, _ = fit_fontsize(text, font_path, b["size"], rect.width,
                                   max(b["size"] * 1.3, rect.height))
            insert_mixed(page, pymupdf.Rect(rect.x0, rect.y0, rect.x1, rect.y1 + size),
                         text, size)
    out.save(args.output, garbage=3, deflate=True)
    emit({"mock_translated": args.output})



def cmd_rebuild_shaped(args):
    """Rebuild with shaped, selectable text at ORIGINAL font sizes.

    Input blocks JSON: [{x,y,w,size,html,color?,bold?,align?}] in PDF points,
    one entry per original text block, html = clean translated text (may
    contain <b>, <a> for blue underlined links, <sup> for footnote markers).
    Original page is the template: its text is redacted, logo/watermark/
    lines stay, and a WeasyPrint overlay (proper complex-script shaping,
    selectable text) is merged at the original positions and sizes.
    Use when Google's own PDF text extraction is garbled but clean
    translated text is available per block."""
    import html as html_mod
    orig = pymupdf.open(args.original)
    with open(args.blocks, encoding="utf-8") as f:
        blocks = json.load(f)
    deduped, seen_prev = [], None
    for b in blocks:
        plain = re.sub(r"<[^>]+>", "", b.get("html", "")).strip()
        # Drop a duplicated final sentence inside one block.
        parts = re.split(r"(?<=[.!?।])\s+", plain)
        if len(parts) >= 2 and parts[-1] and parts[-1] == parts[-2]:
            b = dict(b); b["html"] = " ".join(parts[:-1])
            plain = b["html"].strip()
        key = (plain, round(b.get("y", 0)))
        if plain and key == seen_prev:
            continue
        seen_prev = key
        deduped.append(b)
    blocks = deduped
    page = orig[0]
    rect = page.rect
    # Redact original text + link underlines, keep everything else.
    for block in page.get_text("dict")["blocks"]:
        if block.get("type") != 0:
            continue
        for line in block["lines"]:
            r = pymupdf.Rect(line["bbox"]); r.x0 -= 1; r.y0 -= 1; r.x1 += 1; r.y1 += 2
            page.add_redact_annot(r)
    try:
        page.apply_redactions(images=pymupdf.PDF_REDACT_IMAGE_NONE,
                              graphics=pymupdf.PDF_REDACT_LINE_ART_REMOVE_IF_COVERED,
                              text=pymupdf.PDF_REDACT_TEXT_REMOVE)
    except (TypeError, AttributeError):
        page.apply_redactions(images=pymupdf.PDF_REDACT_IMAGE_NONE)
    if getattr(args, "whiteout_blocks", False):
        # Handwritten/image template: erase original writing under each
        # translated block, keeping paper, lines and margins.
        for b in blocks:
            r = pymupdf.Rect(b["x"] - 4, b["y"] - 4,
                             b["x"] + b["w"] + 30, b["y"] + b["size"] * 1.9)
            page.add_redact_annot(r, fill=(0.988, 0.98, 0.941))
        page.apply_redactions(images=pymupdf.PDF_REDACT_IMAGE_PIXELS,
                              graphics=pymupdf.PDF_REDACT_LINE_ART_NONE,
                              text=pymupdf.PDF_REDACT_TEXT_NONE)
    lang_fonts = {
        "hi": ("Noto Serif Devanagari", "NotoSansDevanagari-Regular.ttf", "NotoSerifDevanagari-Regular.ttf"),
        "mr": ("Noto Serif Devanagari", "NotoSansDevanagari-Regular.ttf", "NotoSerifDevanagari-Regular.ttf"),
        "pa": ("Noto Serif Gurmukhi", "NotoSansGurmukhi-Regular.ttf", "NotoSerifGurmukhi-Regular.ttf"),
        "bn": ("Noto Serif Bengali", "NotoSansBengali-Regular.ttf", "NotoSerifBengali-Regular.ttf"),
        "te": ("Noto Serif Telugu", "NotoSansTelugu-Regular.ttf", "NotoSerifTelugu-Regular.ttf"),
        "ta": ("Noto Serif Tamil", "NotoSansTamil-Regular.ttf", "NotoSerifTamil-Regular.ttf"),
        "kn": ("Noto Serif Kannada", "NotoSansKannada-Regular.ttf", "NotoSerifKannada-Regular.ttf"),
        "ml": ("Noto Serif Malayalam", "NotoSansMalayalam-Regular.ttf", "NotoSerifMalayalam-Regular.ttf"),
        "gu": ("Noto Serif Gujarati", "NotoSansGujarati-Regular.ttf", "NotoSerifGujarati-Regular.ttf"),
    }
    serif_family, sans_file, serif_file = lang_fonts.get((args.target or "hi")[:2], lang_fonts["hi"])
    # Auto spacing: if a translated block wraps taller than the gap to the
    # next block, shift following blocks down (into page empty space)
    # instead of overlapping. Font size stays original.
    try:
        from PIL import Image, ImageDraw, ImageFont
        import re as _re2
        _img = Image.new("RGB", (10, 10)); _d = ImageDraw.Draw(_img)
        def _est_height(b):
            plain = _re2.sub(r"<[^>]+>", "", b["html"])
            f = ImageFont.truetype(f"/usr/share/fonts/truetype/noto/{serif_file}", int(b["size"] * 4))
            lines, line = 1, ""
            for word in plain.split(" "):
                trial = (line + " " + word).strip()
                if _d.textlength(trial, font=f) / 4 <= b["w"] or not line:
                    line = trial
                else:
                    lines += 1; line = word
            return lines * b["size"] * 1.28
        for i in range(len(blocks) - 1):
            need = blocks[i]["y"] + _est_height(blocks[i]) + 4
            if blocks[i + 1]["y"] < need:
                shift = need - blocks[i + 1]["y"]
                for j in range(i + 1, len(blocks)):
                    # only body blocks shift; footnote/footer stay anchored
                    if blocks[j]["y"] < 500:
                        blocks[j]["y"] += shift
    except Exception:
        pass
    divs = []
    for b in blocks:
        style = (f"position:absolute;left:{b['x']}pt;top:{b['y']}pt;width:{b['w']}pt;"
                 f"font-size:{b['size']}pt;line-height:1.28;color:{b.get('color','#000')};"
                 f"text-align:{b.get('align','left')};"
                 + ("font-weight:bold;" if b.get("bold") else ""))
        divs.append(f'<div style="{style}">{b["html"]}</div>')
    doc_html = f"""<html><head><meta charset="utf-8"><style>
    @page {{ size: {rect.width}pt {rect.height}pt; margin: 0; }}
    body {{ margin:0; font-family:'{serif_family}','Noto Serif',serif; }}
    a {{ color:#0000ee; text-decoration:underline; }}
    sup {{ color:#0000ee; font-size:70%; }}
    </style></head><body>{''.join(divs)}</body></html>"""
    from weasyprint import HTML
    overlay_bytes = HTML(string=doc_html).write_pdf()
    overlay = pymupdf.open(stream=overlay_bytes, filetype="pdf")
    # Visible layer: rasterize shaped overlay (300 dpi, transparent) so the
    # page shows perfectly shaped text at original sizes. Its embedded text
    # extraction would have matra-order errors, so it is not kept as text.
    pix = overlay[0].get_pixmap(dpi=300, alpha=True)
    page.insert_image(rect, pixmap=pix, overlay=True)
    # Invisible logical text layer: correct Unicode in reading order, same
    # positions and sizes, render_mode=3 (invisible). Search/copy-paste
    # returns clean translated text.
    import re as _re
    # Mixed-script invisible layer: Devanagari font has no Latin glyphs in
    # this insertion path, so Latin runs use a serif font, Indic runs the
    # Devanagari font, wrapped manually at the block width.
    dv_font = pymupdf.Font(fontfile=f"/usr/share/fonts/truetype/noto/{sans_file}")
    la_font = pymupdf.Font(fontfile="/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf")
    def _runs(text):
        runs, cur, cur_la = [], "", None
        for ch in text:
            la = ord(ch) < 0x250
            if cur_la is None or la == cur_la:
                cur += ch; cur_la = la
            else:
                runs.append((cur, cur_la)); cur, cur_la = ch, la
        if cur:
            runs.append((cur, cur_la))
        return runs
    def _width(text, size):
        return sum((la_font if la else dv_font).text_length(t, size) for t, la in _runs(text))
    for b in blocks:
        plain = _re.sub(r"<[^>]+>", "", b["html"])
        size = b["size"]
        lines, line = [], ""
        for word in plain.split(" "):
            trial = (line + " " + word).strip()
            if _width(trial, size) <= b["w"] or not line:
                line = trial
            else:
                lines.append(line); line = word
        if line:
            lines.append(line)
        for i, ln in enumerate(lines):
            x = b["x"]
            if b.get("align") == "center":
                x = b["x"] + max(0, (b["w"] - _width(ln, size)) / 2)
            y = b["y"] + size * 0.95 + i * size * 1.28
            for t, la in _runs(ln):
                page.insert_text((x, y), t, fontsize=size,
                                 fontname="latext" if la else "dvtext",
                                 fontfile="/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf" if la else f"/usr/share/fonts/truetype/noto/{sans_file}",
                                 render_mode=3)
                x += (la_font if la else dv_font).text_length(t, size)
    orig.save(args.output, garbage=3, deflate=True)
    check = pymupdf.open(args.output)
    text = check[0].get_text()
    report = {"mode": "shaped_rebuild_original_sizes", "pages": len(check),
              "page_size": [rect.width, rect.height],
              "extracted_chars": len(text),
              "garbled_ratio": round(garbled_ratio(extract_blocks(check), args.target), 3) if args.target else None,
              "ok": len(check) == len(orig)}
    emit(report)


def cmd_pdf_text(args):
    """Per-page plain text JSON for TXT output (skips reconstruction).
    Image-only pages are flagged so caller can OCR those pages."""
    doc = pymupdf.open(args.input)
    pages = [{"page": i + 1, "text": page.get_text().strip(),
              "image_only": len(page.get_text().strip()) < 20}
             for i, page in enumerate(doc)]
    with open(args.output, "w", encoding="utf-8") as f:
        json.dump(pages, f, ensure_ascii=False)
    emit({"ok": True, "pages": len(pages),
          "image_only_pages": [p["page"] for p in pages if p["image_only"]]})


def cmd_detect(args):
    """Report per-page text layer. Image/handwritten pages have ~no text."""
    doc = pymupdf.open(args.input)
    pages = []
    for i, page in enumerate(doc):
        chars = len(page.get_text().strip())
        pages.append({"page": i + 1, "text_chars": chars,
                      "image_only": chars < 20,
                      "images": len(page.get_images())})
    emit({"pages": pages,
          "image_only_pages": [p["page"] for p in pages if p["image_only"]],
          "needs_ocr": any(p["image_only"] for p in pages)})

def cmd_ocr(args):
    """OCR an image/handwritten PDF page into shaped-rebuild blocks JSON.
    Local zero-cost OCR (RapidOCR). For difficult handwriting the Chrome
    Google Lens route (browser/ocr-lens.mjs) produces the same blocks file."""
    from rapidocr_onnxruntime import RapidOCR
    import numpy as np
    doc = pymupdf.open(args.input)
    page = doc[args.page - 1]
    dpi = 300
    pix = page.get_pixmap(dpi=dpi)
    img = np.frombuffer(pix.samples, dtype=np.uint8).reshape(pix.height, pix.width, pix.n)
    if pix.n == 4:
        img = img[:, :, :3]
    engine = RapidOCR()
    result, _ = engine(img)
    scale = 72.0 / dpi
    lines = []
    for box, text, conf in (result or []):
        xs = [pt[0] for pt in box]; ys = [pt[1] for pt in box]
        lines.append({"x": min(xs) * scale, "y": min(ys) * scale,
                      "x1": max(xs) * scale, "y1": max(ys) * scale,
                      "text": text.strip(), "conf": round(float(conf), 3)})
    lines.sort(key=lambda l: (round(l["y"] / 10), l["x"]))
    # Merge fragments on the same visual line.
    merged = []
    for l in lines:
        if merged and abs(l["y"] - merged[-1]["y"]) < 8:
            m = merged[-1]
            m["text"] += " " + l["text"]; m["x1"] = max(m["x1"], l["x1"])
            m["y1"] = max(m["y1"], l["y1"]); m["conf"] = min(m["conf"], l["conf"])
        else:
            merged.append(dict(l))
    blocks = []
    for m in merged:
        h = max(m["y1"] - m["y"], 10)
        blocks.append({"x": round(m["x"], 1), "y": round(m["y"], 1),
                       "w": round(max(m["x1"] - m["x"], 80), 1),
                       "size": round(min(max(h * 0.72, 10), 28), 1),
                       "html": m["text"], "ocr_confidence": m["conf"]})
    with open(args.output, "w", encoding="utf-8") as f:
        json.dump(blocks, f, ensure_ascii=False, indent=1)
    emit({"blocks": len(blocks), "output": args.output,
          "avg_confidence": round(sum(b["ocr_confidence"] for b in blocks) / len(blocks), 3) if blocks else 0,
          "text": " | ".join(b["html"] for b in blocks)})

def mock_translate_text(text):
    words = []
    for w in text.split():
        key = re.sub(r"[^a-z]", "", w.lower())
        words.append(MOCK_HI.get(key, w))
    return " ".join(words)

def cmd_mock_blocks(args):
    """Test-only: mock-translate OCR blocks JSON (same word map as mock)."""
    with open(args.input, encoding="utf-8") as f:
        blocks = json.load(f)
    for b in blocks:
        b["html"] = mock_translate_text(b["html"])
    with open(args.output, "w", encoding="utf-8") as f:
        json.dump(blocks, f, ensure_ascii=False, indent=1)
    emit({"blocks": len(blocks), "output": args.output})


def cmd_clean_template(args):
    """Erase handwritten ink from a page image, keeping paper/lines/watermark.
    Dark blue/black ink pixels become paper colour; light ruled lines and
    red watermark survive. Output is a clean template PDF for shaped rebuild."""
    from PIL import Image
    import numpy as np
    img = Image.open(args.input).convert("RGB")
    a = np.asarray(img).astype(int)
    r, g, b = a[:, :, 0], a[:, :, 1], a[:, :, 2]
    ink = ((b > r + 25) & (b < 190)) | ((r < 110) & (g < 110) & (b < 140))
    # Dilate ink mask a little to remove anti-aliased edges.
    m = ink.copy()
    m[1:, :] |= ink[:-1, :]; m[:-1, :] |= ink[1:, :]
    m[:, 1:] |= ink[:, :-1]; m[:, :-1] |= ink[:, 1:]
    out = a.copy()
    out[m] = [253, 252, 247]
    Image.fromarray(out.astype("uint8")).save("/tmp/clean-template.jpg", quality=90)
    doc = pymupdf.open()
    page = doc.new_page(width=595.92, height=842.88)
    page.insert_image(page.rect, filename="/tmp/clean-template.jpg")
    doc.save(args.output, garbage=3, deflate=True)
    emit({"clean_template": args.output, "ink_pixels_removed": int(m.sum())})

def cmd_merge(args):
    out = pymupdf.open()
    for path in args.inputs:
        part = pymupdf.open(path)
        out.insert_pdf(part)
    try:
        out.subset_fonts()
    except Exception:
        pass
    out.save(args.output, garbage=3, deflate=True)
    emit({"pages": len(out), "bytes": os.path.getsize(args.output)})


def cmd_image_to_pdf(args):
    """Wrap an image (png/jpg/webp/bmp/tiff/gif) as a 1-page PDF sized
    to the image, so the scanned/OCR pipeline handles it unchanged."""
    doc = pymupdf.open()
    img = pymupdf.open(args.input)
    page_src = img[0]
    rect = page_src.rect
    page = doc.new_page(width=rect.width, height=rect.height)
    page.show_pdf_page(rect, img, 0)
    doc.save(args.output, garbage=3, deflate=True)
    emit({"ok": True, "pages": 1, "width": rect.width, "height": rect.height})


# --- DOCX (stdlib zip + XML; no new dependency) ---------------------------
_W_NS = "{http://schemas.openxmlformats.org/wordprocessingml/2006/main}"

def _docx_budget(zf):
    """[remaining decompressed bytes] shared across every part read
    from one .docx, so a zip bomb cannot expand unbounded in the
    worker. Total cap mirrors the Rust office cap
    (LEGAL_RAG_MAX_OFFICE_XML_BYTES, default 512 MiB); each part is
    additionally capped (LEGAL_RAG_MAX_DOCX_PART_BYTES, 256 MiB)."""
    if len(zf.infolist()) > 100_000:
        raise SystemExit("docx refused: too many zip entries (possible zip bomb)")
    total = int(os.environ.get("LEGAL_RAG_MAX_OFFICE_XML_BYTES") or 512 * 1024 * 1024)
    return [total]

def _read_part_capped(zf, info, budget):
    """Read one zip part, enforcing per-part + cumulative
    decompressed caps on actual bytes streamed (headers can lie)."""
    per_part = int(os.environ.get("LEGAL_RAG_MAX_DOCX_PART_BYTES") or 256 * 1024 * 1024)
    limit = min(per_part, budget[0])
    if info.file_size > limit:
        raise SystemExit("docx refused: decompressed content exceeds the limit (possible zip bomb)")
    chunks = []
    got = 0
    with zf.open(info) as f:
        while True:
            chunk = f.read(1024 * 1024)
            if not chunk:
                break
            got += len(chunk)
            if got > limit:
                raise SystemExit("docx refused: decompressed content exceeds the limit (possible zip bomb)")
            chunks.append(chunk)
    budget[0] -= got
    return b"".join(chunks)

def _docx_paragraphs(zf, budget):
    """[(part_name, root, [paragraph elements])] for document/headers/footers."""
    import xml.etree.ElementTree as ET
    out = []
    for info in zf.infolist():
        if re.match(r"word/(document|header\d*|footer\d*)\.xml$", info.filename):
            root = ET.fromstring(_read_part_capped(zf, info, budget))
            out.append((info.filename, root, root.iter(_W_NS + "p")))
    return out

def _para_text(p):
    return "".join(t.text or "" for t in p.iter(_W_NS + "t"))

def cmd_docx_extract(args):
    """Emit JSON list of paragraph strings (document + headers/footers,
    tables included via w:p) in stable order for LLM translation."""
    import zipfile
    with zipfile.ZipFile(args.input) as zf:
        if "word/document.xml" not in zf.namelist():
            raise SystemExit("not a .docx (word/document.xml missing)")
        texts = []
        for _name, _root, paras in _docx_paragraphs(zf, _docx_budget(zf)):
            for p in paras:
                texts.append(_para_text(p))
    with open(args.output, "w", encoding="utf-8") as f:
        json.dump(texts, f, ensure_ascii=False)
    emit({"ok": True, "paragraphs": len(texts),
          "nonempty": sum(1 for t in texts if t.strip())})

def cmd_docx_rebuild(args):
    """Replace paragraph texts with translations (same order/count as
    docx-extract). First run keeps its formatting; other runs cleared.
    All other package parts copied byte-for-byte."""
    import io
    import zipfile
    import xml.etree.ElementTree as ET
    ET.register_namespace("w", _W_NS.strip("{}"))
    with open(args.texts, encoding="utf-8") as f:
        texts = json.load(f)
    zin = zipfile.ZipFile(args.input)
    changed = {}
    idx = 0
    budget = _docx_budget(zin)
    for name, root, paras in _docx_paragraphs(zin, budget):
        for p in paras:
            if idx >= len(texts):
                break
            new = texts[idx]; idx += 1
            runs = [t for t in p.iter(_W_NS + "t")]
            if not runs:
                continue
            runs[0].text = new
            runs[0].set("{http://www.w3.org/XML/1998/namespace}space", "preserve")
            for t in runs[1:]:
                t.text = ""
        changed[name] = ET.tostring(root, encoding="utf-8", xml_declaration=True)
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as zout:
        for item in zin.infolist():
            data = changed.get(item.filename)
            zout.writestr(item, data if data is not None else _read_part_capped(zin, item, budget))
    with open(args.output, "wb") as f:
        f.write(buf.getvalue())
    emit({"ok": True, "paragraphs": idx, "bytes": len(buf.getvalue())})


def main():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("info"); p.add_argument("input"); p.set_defaults(fn=cmd_info)
    p = sub.add_parser("plan"); p.add_argument("input")
    p.add_argument("--max-pages", type=int, default=250)
    p.add_argument("--max-bytes", type=int, default=9 * 1024 * 1024)
    p.add_argument("--out-dir", required=True); p.set_defaults(fn=cmd_plan)
    p = sub.add_parser("extract-map"); p.add_argument("input"); p.add_argument("output")
    p.set_defaults(fn=cmd_extract_map)
    p = sub.add_parser("rebuild"); p.add_argument("original"); p.add_argument("translated")
    p.add_argument("output"); p.add_argument("--report"); p.add_argument("--target", default=""); p.set_defaults(fn=cmd_rebuild)
    p = sub.add_parser("mock-translate"); p.add_argument("input"); p.add_argument("output")
    p.set_defaults(fn=cmd_mock_translate)
    p = sub.add_parser("rebuild-shaped"); p.add_argument("original"); p.add_argument("blocks"); p.add_argument("output"); p.add_argument("--target", default=""); p.add_argument("--whiteout-blocks", action="store_true"); p.set_defaults(fn=cmd_rebuild_shaped)
    p = sub.add_parser("detect"); p.add_argument("input"); p.set_defaults(fn=cmd_detect)
    p = sub.add_parser("pdf-text"); p.add_argument("input"); p.add_argument("output"); p.set_defaults(fn=cmd_pdf_text)
    p = sub.add_parser("ocr"); p.add_argument("input"); p.add_argument("output"); p.add_argument("--page", type=int, default=1); p.set_defaults(fn=cmd_ocr)
    p = sub.add_parser("mock-blocks"); p.add_argument("input"); p.add_argument("output"); p.set_defaults(fn=cmd_mock_blocks)
    p = sub.add_parser("clean-template"); p.add_argument("input"); p.add_argument("output"); p.set_defaults(fn=cmd_clean_template)
    p = sub.add_parser("image-to-pdf"); p.add_argument("input"); p.add_argument("output"); p.set_defaults(fn=cmd_image_to_pdf)
    p = sub.add_parser("docx-extract"); p.add_argument("input"); p.add_argument("output"); p.set_defaults(fn=cmd_docx_extract)
    p = sub.add_parser("docx-rebuild"); p.add_argument("input"); p.add_argument("texts"); p.add_argument("output"); p.set_defaults(fn=cmd_docx_rebuild)
    p = sub.add_parser("merge"); p.add_argument("output"); p.add_argument("inputs", nargs="+")
    p.set_defaults(fn=cmd_merge)
    args = ap.parse_args()
    args.fn(args)


if __name__ == "__main__":
    main()
