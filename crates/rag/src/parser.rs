//! Document parsers — mirrors RAG-Anything's parser registry.
//!
//! Each parser turns raw bytes into typed [`ContentBlock`]s
//! (RAG-Anything's `content_list`). `get_parser("auto")` picks by extension,
//! like `raganything.parser.get_parser`.

use std::sync::Arc;

use legal_rag_common::{Error, Result};
use tracing::info;

use crate::config::RagAnythingConfig;
use crate::content::ContentBlock;
use crate::ocr::{ocr_pdf_page, CommandOcr, OcrEngine};

/// Parses raw bytes into content blocks.
pub trait DocumentParser: Send + Sync {
    fn name(&self) -> &'static str;
    fn supported_extensions(&self) -> &'static [&'static str];
    fn parse(&self, file_name: &str, bytes: &[u8]) -> Result<Vec<ContentBlock>>;
}

/// Plain text / Markdown parser.
///
/// Headings (`#`, `##`, …) become leveled text blocks, mirroring MinerU's
/// `text_level`; everything else becomes body blocks.
pub struct TextParser;

impl DocumentParser for TextParser {
    fn name(&self) -> &'static str {
        "text"
    }

    fn supported_extensions(&self) -> &'static [&'static str] {
        &[".txt", ".md", ".markdown", ".rst", ".csv", ".tsv"]
    }

    fn parse(&self, file_name: &str, bytes: &[u8]) -> Result<Vec<ContentBlock>> {
        let text = String::from_utf8_lossy(bytes);
        if text.trim().is_empty() {
            return Err(Error::BadRequest(format!("{file_name} has no extractable text")));
        }
        let mut blocks = Vec::new();
        let mut para: Vec<&str> = Vec::new();
        let flush = |para: &mut Vec<&str>, blocks: &mut Vec<ContentBlock>| {
            if para.is_empty() {
                return;
            }
            blocks.push(ContentBlock::Text {
                text: para.join("\n"),
                level: 0,
                page_idx: None,
            });
            para.clear();
        };
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                flush(&mut para, &mut blocks);
                continue;
            }
            // Markdown heading: 1-6 #'s followed by a space.
            let level = trimmed.chars().take_while(|&c| c == '#').count();
            let rest = trimmed.get(level..).unwrap_or("").trim();
            if (1..=6).contains(&level)
                && !rest.is_empty()
                && trimmed[level..].starts_with([' ', '\t'])
            {
                flush(&mut para, &mut blocks);
                blocks.push(ContentBlock::Text {
                    text: rest.to_string(),
                    level: level as u32,
                    page_idx: None,
                });
                continue;
            }
            para.push(line);
        }
        flush(&mut para, &mut blocks);
        // Detect simple markdown tables and re-tag them as table blocks.
        let blocks = retag_tables(blocks);
        Ok(blocks)
    }
}

/// Re-tags text blocks that look like markdown tables.
fn retag_tables(blocks: Vec<ContentBlock>) -> Vec<ContentBlock> {
    blocks
        .into_iter()
        .map(|b| match b {
            ContentBlock::Text { text, level: 0, page_idx }
                if is_table_text(&text) =>
            {
                ContentBlock::Table { body: text, caption: None, page_idx }
            }
            other => other,
        })
        .collect()
}

fn is_table_text(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() < 2 {
        return false;
    }
    lines.iter().all(|l| l.contains('|'))
        && lines.iter().filter(|l| l.trim().starts_with('|')).count() >= 2
}

/// PDF parser: text-layer extraction with per-page OCR fallback.
///
/// Pages whose text layer is sparse (below `ocr_min_text_chars`) are rendered
/// with `pdftoppm` and OCR'd with Surya, so scanned/image PDFs index just
/// like born-digital ones.
pub struct PdfParser {
    ocr_enabled: bool,
    ocr_min_text_chars: usize,
    ocr_dpi: u32,
    pdftoppm_cmd: String,
    ocr_primary_cmd: String,
}

impl PdfParser {
    pub fn new(config: &RagAnythingConfig) -> Self {
        Self {
            ocr_enabled: config.ocr_enabled,
            ocr_min_text_chars: config.ocr_min_text_chars,
            ocr_dpi: config.ocr_dpi,
            pdftoppm_cmd: config.pdftoppm_cmd.clone(),
            ocr_primary_cmd: config.ocr_primary_cmd.clone(),
        }
    }

    /// Text-layer only (no OCR) — for tests and constrained environments.
    pub fn without_ocr() -> Self {
        Self {
            ocr_enabled: false,
            ocr_min_text_chars: 50,
            ocr_dpi: 300,
            pdftoppm_cmd: "pdftoppm".into(),
            ocr_primary_cmd: String::new(),
        }
    }
}

/// Per-page text layer for a PDF, hardened against extractor failure.
///
/// `pdf_extract` 0.7 panics on some real-world PDFs (observed in the
/// pilot: `FromUtf16Error { kind: LoneSurrogate }` from a broken
/// ToUnicode map, and a "bad length" panic) — inside `spawn_blocking`
/// that surfaced as "parser task failed" and the document was lost
/// even though its pages render fine. Extraction therefore runs
/// under `catch_unwind`; on panic or error the parser falls back to
/// OCR-only mode: one empty text layer per page (page count from
/// lopdf), so the per-page Surya fallback below reads the document
/// from its rendered pages instead of dropping it.
fn pdf_page_texts(file_name: &str, bytes: &[u8]) -> Result<(Vec<String>, Option<String>)> {
    let extracted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pdf_extract::extract_text_from_mem(bytes)
    }));
    let extracted = match extracted {
        Ok(Ok(text)) => Ok(text),
        Ok(Err(e)) => Err(format!("{e}")),
        Err(_) => Err("extractor panicked".to_string()),
    };
    // lopdf panics on some malformed PDFs too; guard the page
    // count the same way (a panic means "page count unknown",
    // which keeps the extraction failure a hard error below).
    let owned = bytes.to_vec();
    let page_count = std::panic::catch_unwind(move || {
        lopdf::Document::load_mem(&owned)
            .ok()
            .map(|doc| doc.get_pages().len())
    })
    .ok()
    .flatten();
    page_texts_from_extraction(file_name, extracted, page_count)
}

/// Pure decision behind [`pdf_page_texts`]: a successful extraction
/// splits on the form-feed page separator; a failed one degrades to
/// empty per-page layers (OCR-only) when the page count is known,
/// and stays a hard extraction error when it is not. The second
/// element carries the extraction failure (panic/error) when the
/// text layer degraded, so callers with OCR disabled can surface
/// the real reason instead of a generic "no extractable text".
fn page_texts_from_extraction(
    file_name: &str,
    extracted: std::result::Result<String, String>,
    page_count: Option<usize>,
) -> Result<(Vec<String>, Option<String>)> {
    match extracted {
        Ok(text) => Ok((text.split('\u{c}').map(str::to_string).collect(), None)),
        Err(e) => match page_count {
            Some(n) if n > 0 => {
                tracing::warn!(
                    file = %file_name,
                    error = %e,
                    pages = n,
                    "pdf text extraction failed; falling back to OCR-only page reads"
                );
                Ok((vec![String::new(); n], Some(e)))
            }
            _ => Err(Error::BadRequest(format!(
                "pdf extraction failed for {file_name}: {e}"
            ))),
        },
    }
}

impl DocumentParser for PdfParser {
    fn name(&self) -> &'static str {
        "pdf"
    }

    fn supported_extensions(&self) -> &'static [&'static str] {
        &[".pdf"]
    }

    fn parse(&self, file_name: &str, bytes: &[u8]) -> Result<Vec<ContentBlock>> {
        let (raw_pages, extraction_error) = pdf_page_texts(file_name, bytes)?;
        let ocr = CommandOcr::from_command("surya", &self.ocr_primary_cmd);

        let mut blocks = Vec::new();
        let mut ocr_pages = 0usize;
        for (idx, page) in raw_pages.iter().enumerate() {
            let layer_text = page.trim();
            let mut page_text = layer_text.to_string();
            // Sparse text layer → OCR fallback (scanned/image page).
            if self.ocr_enabled && layer_text.chars().count() < self.ocr_min_text_chars {
                if let Some(engine) = &ocr {
                    if let Some(ocr_text) = ocr_pdf_page(
                        engine,
                        &self.pdftoppm_cmd,
                        bytes,
                        idx as u32 + 1,
                        self.ocr_dpi,
                    ) {
                        // Prefer whichever yielded more text.
                        if ocr_text.chars().count() > layer_text.chars().count() {
                            page_text = ocr_text;
                            ocr_pages += 1;
                        }
                    }
                }
            }
            if page_text.trim().is_empty() {
                continue;
            }
            blocks.push(ContentBlock::Text {
                text: page_text,
                level: 0,
                page_idx: Some(idx as u32),
            });
        }
        if blocks.is_empty() {
            // Surface the real extraction failure (panic/error)
            // when the text layer degraded: corpus-scale callers
            // route on this reason (OCR queue), and a generic
            // "no extractable text" hides extractor panics.
            if let Some(e) = &extraction_error {
                return Err(Error::BadRequest(format!(
                    "pdf extraction failed for {file_name}: {e}"
                )));
            }
            return Err(Error::BadRequest(format!("{file_name} has no extractable text")));
        }
        if ocr_pages > 0 {
            info!(file = %file_name, ocr_pages, "pdf parser used OCR fallback");
        }
        Ok(blocks)
    }
}

/// Image parser: photos and scans go through the same Surya OCR stage
/// the PDF parser uses for rendered pages. There is no text layer to
/// fall back on, so an image the OCR stage cannot read (or that yields
/// no text) surfaces the standard "has no extractable text" error.
///
/// Multi-frame formats (GIF, TIFF) are read as their first frame/page —
/// that is what the OCR sidecar's image loader hands to Surya.
pub struct ImageParser {
    ocr_enabled: bool,
    ocr_primary_cmd: String,
}

impl ImageParser {
    pub fn new(config: &RagAnythingConfig) -> Self {
        Self {
            ocr_enabled: config.ocr_enabled,
            ocr_primary_cmd: config.ocr_primary_cmd.clone(),
        }
    }
}

impl DocumentParser for ImageParser {
    fn name(&self) -> &'static str {
        "image"
    }

    fn supported_extensions(&self) -> &'static [&'static str] {
        &[".png", ".jpg", ".jpeg", ".webp", ".bmp", ".tif", ".tiff", ".gif"]
    }

    fn parse(&self, file_name: &str, bytes: &[u8]) -> Result<Vec<ContentBlock>> {
        let no_text = || Error::BadRequest(format!("{file_name} has no extractable text"));
        if !self.ocr_enabled {
            return Err(no_text());
        }
        let engine = CommandOcr::from_command("surya", &self.ocr_primary_cmd).ok_or_else(no_text)?;
        // The sidecar feeds the bytes to Surya's image loader (PIL),
        // which sniffs the real format from content, so JPEG/WebP/BMP/
        // TIFF/GIF bytes are accepted exactly like PNG.
        match engine.ocr_png(bytes) {
            Ok(text) if !text.trim().is_empty() => Ok(vec![ContentBlock::Text {
                text,
                level: 0,
                page_idx: Some(0),
            }]),
            Ok(_) => Err(no_text()),
            Err(e) => {
                tracing::warn!(file = %file_name, error = %e, "image OCR failed");
                Err(no_text())
            }
        }
    }
}

/// Word/OpenDocument parser for the zip+XML formats: .docx/.docm read
/// `word/document.xml` (plus footnotes/endnotes when present), .odt
/// reads `content.xml`. Tags collapse to plain text — paragraph and
/// row ends become newlines, cell ends become " | " separators — and
/// the result flows through the text parser's block splitting.
/// Embedded images inside Office files are NOT OCR'd in this pass;
/// only the document's own text layer is extracted.
pub struct OfficeDocParser;

impl DocumentParser for OfficeDocParser {
    fn name(&self) -> &'static str {
        "office"
    }

    fn supported_extensions(&self) -> &'static [&'static str] {
        &[".docx", ".docm", ".odt"]
    }

    fn parse(&self, file_name: &str, bytes: &[u8]) -> Result<Vec<ContentBlock>> {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).map_err(|e| {
            Error::BadRequest(format!("office extraction failed for {file_name}: {e}"))
        })?;
        if zip.len() > 100_000 {
            return Err(zip_bomb_error(file_name, "has too many entries"));
        }
        let lower = file_name.to_lowercase();
        let (cap, ratio) = zip_caps();
        let mut budget = cap;
        let mut xml_parts: Vec<String> = Vec::new();
        if lower.ends_with(".odt") {
            let mut f = zip.by_name("content.xml").map_err(|e| {
                Error::BadRequest(format!("office extraction failed for {file_name}: {e}"))
            })?;
            xml_parts.push(read_zip_entry_capped(&mut f, budget, ratio, file_name)?);
        } else {
            for part in ["word/document.xml", "word/footnotes.xml", "word/endnotes.xml"] {
                if let Ok(mut f) = zip.by_name(part) {
                    // Missing parts are fine; a part that exists but
                    // is corrupt or a decompression bomb is not.
                    let s = read_zip_entry_capped(&mut f, budget, ratio, file_name)?;
                    budget -= s.len() as u64;
                    xml_parts.push(s);
                }
            }
            if xml_parts.is_empty() {
                return Err(Error::BadRequest(format!(
                    "office extraction failed for {file_name}: word/document.xml missing"
                )));
            }
        }
        let mut text = String::new();
        for part in &xml_parts {
            text.push_str(&xml_to_text(part));
            text.push('\n');
        }
        TextParser.parse(file_name, text.as_bytes())
    }
}

/// Decompression-bomb caps for zip-based formats (Office XML,
/// spreadsheets). Defaults are generous — 512 MiB of decompressed
/// XML across all parts read, 100:1 per-entry compression ratio —
/// because a max-size (100 MB) legal document's XML is legitimately
/// large, while real XML deflates at roughly 10–20:1. Env-tunable:
/// `LEGAL_RAG_MAX_OFFICE_XML_BYTES`, `LEGAL_RAG_MAX_OFFICE_XML_RATIO`.
fn zip_caps() -> (u64, u64) {
    let env_u64 = |key: &str, default: u64| {
        std::env::var(key)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(default)
    };
    (
        env_u64("LEGAL_RAG_MAX_OFFICE_XML_BYTES", 512 * 1024 * 1024),
        env_u64("LEGAL_RAG_MAX_OFFICE_XML_RATIO", 100),
    )
}

/// Entries at or below this decompressed size are exempt from the
/// ratio cap (tiny parts can legitimately compress hard; the
/// absolute size cap still bounds memory).
const ZIP_RATIO_EXEMPT_BYTES: u64 = 1024 * 1024;

fn zip_bomb_error(file_name: &str, detail: &str) -> Error {
    Error::BadRequest(format!(
        "{file_name} refused: decompressed content {detail} (possible zip bomb)"
    ))
}

fn check_entry_ratio(
    file_name: &str,
    size: u64,
    compressed_size: u64,
    max_ratio: u64,
) -> Result<()> {
    if size > ZIP_RATIO_EXEMPT_BYTES
        && compressed_size > 0
        && size > max_ratio.saturating_mul(compressed_size)
    {
        return Err(zip_bomb_error(
            file_name,
            &format!("expands more than {max_ratio}:1"),
        ));
    }
    Ok(())
}

/// Read one zip entry as text, refusing decompression bombs: the
/// declared size and ratio are checked before reading, and the read
/// itself is hard-capped at `budget` bytes in case the header lies.
fn read_zip_entry_capped<R: std::io::Read + std::io::Seek>(
    f: &mut zip::read::ZipFile<'_, R>,
    budget: u64,
    max_ratio: u64,
    file_name: &str,
) -> Result<String> {
    use std::io::Read as _;
    if f.size() > budget {
        return Err(zip_bomb_error(
            file_name,
            &format!("exceeds the {} MB limit", budget / 1_048_576),
        ));
    }
    check_entry_ratio(file_name, f.size(), f.compressed_size(), max_ratio)?;
    let mut s = String::new();
    f.by_ref()
        .take(budget + 1)
        .read_to_string(&mut s)
        .map_err(|e| {
            Error::BadRequest(format!("office extraction failed for {file_name}: {e}"))
        })?;
    if s.len() as u64 > budget {
        return Err(zip_bomb_error(
            file_name,
            &format!("exceeds the {} MB limit", budget / 1_048_576),
        ));
    }
    Ok(s)
}

/// Pre-scan a zip container before handing it to a parser that
/// decompresses internally (calamine, which never enforces declared
/// sizes). Declared sizes are checked first, then every entry is
/// actually decompressed into a sink capped at declared+1 bytes:
/// an entry whose real output differs from its header (lying
/// header) or that cannot be opened at all is refused, so the
/// declared total/ratio the parser later sees are the real ones.
/// A container that does not open as a zip is left for the parser
/// to reject.
fn check_zip_bomb(file_name: &str, bytes: &[u8]) -> Result<()> {
    use std::io::Read as _;
    let mut zip = match zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())) {
        Ok(z) => z,
        // Not a zip at all: calamine gives the real error. A zip
        // that will not open is refused here, never waved through.
        Err(_) if !bytes.starts_with(b"PK\x03\x04") => return Ok(()),
        Err(e) => {
            return Err(Error::BadRequest(format!(
                "spreadsheet extraction failed for {file_name}: {e}"
            )))
        }
    };
    let (cap, ratio) = zip_caps();
    if zip.len() > 100_000 {
        return Err(zip_bomb_error(file_name, "has too many entries"));
    }
    let mut total: u64 = 0;
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).map_err(|e| {
            Error::BadRequest(format!(
                "spreadsheet extraction failed for {file_name}: unreadable zip entry: {e}"
            ))
        })?;
        if !matches!(
            f.compression(),
            zip::CompressionMethod::Stored | zip::CompressionMethod::Deflated
        ) {
            return Err(Error::BadRequest(format!(
                "spreadsheet extraction failed for {file_name}: unsupported zip compression"
            )));
        }
        check_entry_ratio(file_name, f.size(), f.compressed_size(), ratio)?;
        total = total.saturating_add(f.size());
        if total > cap {
            return Err(zip_bomb_error(
                file_name,
                &format!("exceeds the {} MB limit", cap / 1_048_576),
            ));
        }
        let declared = f.size();
        let actual = std::io::copy(&mut f.by_ref().take(declared + 1), &mut std::io::sink())
            .map_err(|e| {
                Error::BadRequest(format!(
                    "spreadsheet extraction failed for {file_name}: {e}"
                ))
            })?;
        if actual != declared {
            return Err(zip_bomb_error(
                file_name,
                "entry size does not match its header",
            ));
        }
    }
    Ok(())
}

/// Strip an OOXML/ODF XML document down to its text: character data is
/// kept (entities unescaped), block-level closes become newlines and
/// cell closes become " | ". Field-instruction text (`w:instrText`,
/// TOC/hyperlink field codes) is skipped — it is markup, not content.
fn xml_to_text(xml: &str) -> String {
    let bytes = xml.as_bytes();
    let mut out = String::with_capacity(xml.len() / 2);
    let mut i = 0usize;
    let mut skip_depth = 0usize; // inside w:instrText
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let Some(rel_end) = xml[i..].find('>') else { break };
            let tag = &xml[i + 1..i + rel_end];
            i += rel_end + 1;
            let t = tag.trim();
            if t.starts_with('?') || t.starts_with('!') {
                continue;
            }
            let closing = t.starts_with('/');
            let self_closing = t.ends_with('/');
            let name = t
                .trim_start_matches('/')
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or("");
            let local = name.rsplit(':').next().unwrap_or(name);
            if local == "instrText" {
                if closing {
                    skip_depth = skip_depth.saturating_sub(1);
                } else if !self_closing {
                    skip_depth += 1;
                }
                continue;
            }
            if skip_depth > 0 {
                continue;
            }
            if closing {
                match local {
                    "p" | "h" | "tr" | "table-row" => out.push('\n'),
                    "tc" | "table-cell" => out.push_str(" | "),
                    _ => {}
                }
            } else {
                match local {
                    "tab" => out.push('\t'),
                    "br" | "cr" => out.push('\n'),
                    _ => {}
                }
            }
            continue;
        }
        // Character data up to the next tag.
        let next = xml[i..].find('<').map(|j| i + j).unwrap_or(xml.len());
        if skip_depth == 0 {
            out.push_str(&xml_unescape(&xml[i..next]));
        }
        i = next;
    }
    out
}

/// Unescape XML entities in one pass (`&amp;`, `&lt;`, numeric refs…).
fn xml_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let Some(semi) = rest[pos..].find(';') else {
            out.push_str(&rest[pos..]);
            return out;
        };
        let ent = &rest[pos + 1..pos + semi];
        let decoded: Option<String> = match ent {
            "amp" => Some("&".into()),
            "lt" => Some("<".into()),
            "gt" => Some(">".into()),
            "quot" => Some("\"".into()),
            "apos" => Some("'".into()),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32).map(|c| c.to_string())
            }
            _ if ent.starts_with('#') => {
                ent[1..].parse::<u32>().ok().and_then(char::from_u32).map(|c| c.to_string())
            }
            _ => None,
        };
        match decoded {
            Some(d) => out.push_str(&d),
            None => {
                out.push('&');
                out.push_str(ent);
                out.push(';');
            }
        }
        rest = &rest[pos + semi + 1..];
    }
    out.push_str(rest);
    out
}

/// HTML parser: strips markup down to its text the same way the
/// office parser treats XML — character data kept (entities
/// unescaped), block-level closes become newlines, table-cell
/// closes become " | ", and script/style/noscript bodies are
/// skipped wholesale (markup, not content). Government corpora
/// carry whole families as .html (MEA Rajya Sabha answers, CBDT
/// catalogue pages); without this parser those documents error
/// as "unsupported file type", land in the OCR queue, and can
/// never be OCRed either — stranded with zero chunks.
pub struct HtmlParser;

impl DocumentParser for HtmlParser {
    fn name(&self) -> &'static str {
        "html"
    }

    fn supported_extensions(&self) -> &'static [&'static str] {
        &[".html", ".htm"]
    }

    fn parse(&self, file_name: &str, bytes: &[u8]) -> Result<Vec<ContentBlock>> {
        let text = html_to_text(bytes);
        TextParser.parse(file_name, text.as_bytes())
    }
}

/// Decode HTML bytes: UTF-8 when valid (BOM stripped), else
/// CP1252 — the legacy encoding government HTML still ships in.
fn html_decode(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => cp1252_decode(bytes),
    }
}

/// Unescape HTML entities: the XML set plus `&nbsp;` and the
/// common named refs government pages use.
fn html_unescape(s: &str) -> String {
    let out = xml_unescape(s);
    if !out.contains('&') {
        return out;
    }
    out.replace("&nbsp;", " ")
        .replace("&copy;", "\u{00a9}")
        .replace("&reg;", "\u{00ae}")
        .replace("&deg;", "\u{00b0}")
        .replace("&mdash;", "\u{2014}")
        .replace("&ndash;", "\u{2013}")
        .replace("&hellip;", "\u{2026}")
        .replace("&rsquo;", "\u{2019}")
        .replace("&lsquo;", "\u{2018}")
        .replace("&rdquo;", "\u{201d}")
        .replace("&ldquo;", "\u{201c}")
}

/// Find the end of the tag starting at `start` (the `<`),
/// honouring quoted attribute values that may contain `>`.
/// Returns the index just past the closing `>`.
fn html_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        match quote {
            Some(q) => {
                if bytes[i] == q {
                    quote = None;
                }
            }
            None => match bytes[i] {
                b'"' | b'\'' => quote = Some(bytes[i]),
                b'>' => return Some(i + 1),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

fn html_to_text(bytes: &[u8]) -> String {
    let html = html_decode(bytes);
    let mut out = String::with_capacity(html.len() / 2);
    let mut i = 0usize;
    let mut skip_depth = 0usize; // inside script/style/noscript
    while i < html.len() {
        if html[i..].starts_with('<') {
            // Comments carry no body text.
            if html[i..].starts_with("<!--") {
                match html[i + 4..].find("-->") {
                    Some(rel) => {
                        i += 4 + rel + 3;
                        continue;
                    }
                    None => break,
                }
            }
            let Some(end) = html_tag_end(&html, i) else { break };
            let tag = &html[i + 1..end - 1];
            i = end;
            let t = tag.trim();
            if t.starts_with('!') || t.starts_with('?') {
                continue;
            }
            let closing = t.starts_with('/');
            let self_closing = t.ends_with('/');
            let name = t
                .trim_start_matches('/')
                .split(|c: char| c.is_whitespace() || c == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(name.as_str(), "script" | "style" | "noscript") {
                if closing {
                    skip_depth = skip_depth.saturating_sub(1);
                } else if !self_closing {
                    skip_depth += 1;
                }
                continue;
            }
            if skip_depth > 0 {
                continue;
            }
            if closing {
                match name.as_str() {
                    "p" | "div" | "tr" | "li" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                    | "table" | "section" | "article" | "header" | "footer" | "blockquote"
                    | "pre" | "ul" | "ol" | "dl" | "dt" | "dd" | "title" => out.push('\n'),
                    "td" | "th" => out.push_str(" | "),
                    _ => {}
                }
            } else if name == "br" || name == "hr" {
                out.push('\n');
            }
            continue;
        }
        let next = html[i..].find('<').map(|j| i + j).unwrap_or(html.len());
        if skip_depth == 0 {
            out.push_str(&html_unescape(&html[i..next]));
        }
        i = next;
    }
    out
}

/// RTF parser: a best-effort control-word stripper. Paragraph marks
/// become newlines, `\'xx` hex escapes and `\uN` unicode escapes are
/// decoded (CP1252 for hex bytes), and destination groups that hold no
/// body text (font/color/style tables, info, pictures, objects) are
/// skipped wholesale.
pub struct RtfParser;

impl DocumentParser for RtfParser {
    fn name(&self) -> &'static str {
        "rtf"
    }

    fn supported_extensions(&self) -> &'static [&'static str] {
        &[".rtf"]
    }

    fn parse(&self, file_name: &str, bytes: &[u8]) -> Result<Vec<ContentBlock>> {
        let text = rtf_to_text(bytes);
        TextParser.parse(file_name, text.as_bytes())
    }
}

/// RTF destination groups whose contents are not document body text.
const RTF_SKIP_DESTS: &[&str] = &[
    "fonttbl", "colortbl", "stylesheet", "info", "pict", "object", "header", "footer",
    "listtable", "listoverridetable", "rsidtbl", "generator", "themedata", "datastore",
    "colorschememapping", "latentstyles", "datafield", "objclass", "shppict", "nonshppict",
    "filetbl", "revtbl", "operator", "author", "manager", "company", "title", "subject",
    "keywords", "comment", "doccomm", "creatim", "revtim", "printim", "buptim", "version",
    "vern", "edmins", "nofpages", "nofwords", "nofchars", "id", "wgrffmtfilter",
];

fn rtf_to_text(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() / 2);
    let mut pending: Vec<u8> = Vec::new(); // CP1252 bytes from \'xx escapes
    let flush = |pending: &mut Vec<u8>, out: &mut String| {
        if !pending.is_empty() {
            out.push_str(&cp1252_decode(pending));
            pending.clear();
        }
    };
    // Group stack: (skip, decided) — `decided` flips once the group's
    // first token has been seen (the destination word decides skipping).
    let mut stack: Vec<(bool, bool)> = Vec::new();
    let skipped = |stack: &Vec<(bool, bool)>| stack.iter().any(|(s, _)| *s);
    let mut i = 0usize;
    let b = bytes;
    while i < b.len() {
        match b[i] {
            b'{' => {
                stack.push((false, false));
                i += 1;
            }
            b'}' => {
                stack.pop();
                i += 1;
            }
            b'\\' => {
                i += 1;
                if i >= b.len() {
                    break;
                }
                // A group's first control token decides whether the
                // whole group is a skipped destination.
                let first_in_group = matches!(stack.last(), Some((_, false)));
                if first_in_group {
                    if let Some(top) = stack.last_mut() {
                        top.1 = true;
                    }
                }
                match b[i] {
                    b'\'' => {
                        // \'xx hex byte (CP1252).
                        if i + 2 < b.len() {
                            let hex = &b[i + 1..i + 3];
                            if let Ok(v) = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or(""), 16) {
                                if !skipped(&stack) {
                                    pending.push(v);
                                }
                            }
                            i += 3;
                        } else {
                            i = b.len();
                        }
                    }
                    b'*' => {
                        if first_in_group {
                            if let Some(top) = stack.last_mut() {
                                top.0 = true;
                            }
                        }
                        i += 1;
                    }
                    b'{' | b'}' | b'\\' => {
                        if !skipped(&stack) {
                            flush(&mut pending, &mut out);
                            out.push(b[i] as char);
                        }
                        i += 1;
                    }
                    b'~' => {
                        if !skipped(&stack) {
                            flush(&mut pending, &mut out);
                            out.push(' ');
                        }
                        i += 1;
                    }
                    b'-' | b'_' => {
                        i += 1; // soft hyphen / non-breaking hyphen approximations dropped
                    }
                    c if c.is_ascii_alphabetic() => {
                        // Control word: letters, optional signed number,
                        // optional single-space delimiter.
                        let start = i;
                        while i < b.len() && b[i].is_ascii_alphabetic() {
                            i += 1;
                        }
                        let word = std::str::from_utf8(&b[start..i]).unwrap_or("");
                        let mut num: Option<i64> = None;
                        if i < b.len() && (b[i] == b'-' || b[i].is_ascii_digit()) {
                            let nstart = i;
                            if b[i] == b'-' {
                                i += 1;
                            }
                            while i < b.len() && b[i].is_ascii_digit() {
                                i += 1;
                            }
                            num = std::str::from_utf8(&b[nstart..i])
                                .ok()
                                .and_then(|s| s.parse::<i64>().ok());
                        }
                        if i < b.len() && b[i] == b' ' {
                            i += 1;
                        }
                        if first_in_group && RTF_SKIP_DESTS.contains(&word) {
                            if let Some(top) = stack.last_mut() {
                                top.0 = true;
                            }
                        }
                        if !skipped(&stack) {
                            match word {
                                "par" | "line" => {
                                    flush(&mut pending, &mut out);
                                    out.push('\n');
                                }
                                "tab" | "cell" => {
                                    flush(&mut pending, &mut out);
                                    out.push(if word == "tab" { '\t' } else { '|' });
                                }
                                "row" => {
                                    flush(&mut pending, &mut out);
                                    out.push('\n');
                                }
                                "u" => {
                                    if let Some(n) = num {
                                        flush(&mut pending, &mut out);
                                        let cp = if n < 0 { n + 65536 } else { n };
                                        if let Some(ch) = u32::try_from(cp).ok().and_then(char::from_u32) {
                                            out.push(ch);
                                        }
                                        // Skip the one-char substitution
                                        // that follows a \uN escape (a
                                        // literal byte or a \'xx escape).
                                        if i + 3 < b.len() && b[i] == b'\\' && b[i + 1] == b'\'' {
                                            i += 4;
                                        } else if i < b.len() && b[i] != b'\\' && b[i] != b'{' && b[i] != b'}' {
                                            i += 1;
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {
                        i += 1; // other control symbols (\:, \/, …) carry no text
                    }
                }
            }
            b'\r' | b'\n' => {
                i += 1; // raw line breaks are insignificant in RTF
            }
            c => {
                if let Some(top) = stack.last_mut() {
                    top.1 = true;
                }
                if !skipped(&stack) {
                    pending.push(c);
                }
                i += 1;
            }
        }
    }
    flush(&mut pending, &mut out);
    out
}

/// Decode CP1252 bytes (RTF `\'xx` escapes, legacy .doc text).
fn cp1252_decode(bytes: &[u8]) -> String {
    const HIGH: &[char] = &[
        '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}',
        '\u{017D}', '\u{008F}', '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
        '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
    ];
    bytes
        .iter()
        .map(|&c| match c {
            0x80..=0x9F => HIGH[(c - 0x80) as usize],
            _ => c as char,
        })
        .collect()
}

/// Legacy Word (.doc, OLE/CFB) parser — best effort. The compound file
/// is opened with the `cfb` crate and the WordDocument stream is
/// decoded: the FIB header points at the main text range; when that
/// range decodes cleanly it wins, otherwise the whole stream is
/// scanned for printable text runs (UTF-16LE and CP1252 passes, the
/// wordier result is kept).
pub struct LegacyDocParser;

impl DocumentParser for LegacyDocParser {
    fn name(&self) -> &'static str {
        "doc"
    }

    fn supported_extensions(&self) -> &'static [&'static str] {
        &[".doc"]
    }

    fn parse(&self, file_name: &str, bytes: &[u8]) -> Result<Vec<ContentBlock>> {
        use std::io::Read as _;
        let mut cf = cfb::CompoundFile::open(std::io::Cursor::new(bytes.to_vec())).map_err(|e| {
            Error::BadRequest(format!("legacy .doc extraction failed for {file_name}: {e}"))
        })?;
        let mut stream = Vec::new();
        {
            let mut s = cf.open_stream("/WordDocument").map_err(|e| {
                Error::BadRequest(format!("legacy .doc extraction failed for {file_name}: {e}"))
            })?;
            s.read_to_end(&mut stream).map_err(|e| {
                Error::BadRequest(format!("legacy .doc extraction failed for {file_name}: {e}"))
            })?;
        }
        let text = doc_stream_text(&stream);
        TextParser.parse(file_name, text.as_bytes())
    }
}

/// Extract the document text from a WordDocument stream. The FIB
/// (file information block) carries fcMin/fcMax at 0x18/0x1C bounding
/// the main text; a sane range whose decode looks like prose is used
/// directly. Anything else falls back to a full-stream run scan.
fn doc_stream_text(stream: &[u8]) -> String {
    if stream.len() >= 0x20 {
        let fc_min = u32::from_le_bytes(stream[0x18..0x1C].try_into().unwrap()) as usize;
        let fc_max = u32::from_le_bytes(stream[0x1C..0x20].try_into().unwrap()) as usize;
        if fc_min < fc_max && fc_max <= stream.len() && fc_max - fc_min >= 8 {
            let slice = &stream[fc_min..fc_max];
            let utf16 = utf16le_runs(slice);
            let single = cp1252_runs(slice);
            let best = if wordiness(&utf16) >= wordiness(&single) { utf16 } else { single };
            if best.chars().count() >= 20 {
                return best;
            }
        }
    }
    let utf16 = utf16le_runs(stream);
    let single = cp1252_runs(stream);
    if wordiness(&utf16) >= wordiness(&single) {
        utf16
    } else {
        single
    }
}

/// Score how prose-like a candidate extraction is (letters + spaces
/// vs. everything else), used to pick between decodings.
fn wordiness(s: &str) -> usize {
    s.chars().filter(|c| c.is_alphabetic() || *c == ' ').count()
}

/// Longest printable runs in a UTF-16LE decoding of `bytes`, joined by
/// newlines. Runs shorter than 4 chars are treated as binary noise.
fn utf16le_runs(bytes: &[u8]) -> String {
    let mut runs: Vec<String> = Vec::new();
    let mut cur = String::new();
    for pair in bytes.chunks_exact(2) {
        let v = u16::from_le_bytes([pair[0], pair[1]]);
        let ch = char::from_u32(v as u32).unwrap_or('\u{fffd}');
        if is_text_char(ch) {
            cur.push(ch);
        } else {
            if cur.chars().count() >= 4 {
                runs.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.chars().count() >= 4 {
        runs.push(cur);
    }
    runs.join("\n")
}

/// Longest printable runs in a CP1252 decoding of `bytes`.
fn cp1252_runs(bytes: &[u8]) -> String {
    let mut runs: Vec<String> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    for &b in bytes {
        let ch = cp1252_decode(&[b]).chars().next().unwrap_or('\u{fffd}');
        if is_text_char(ch) {
            cur.push(b);
        } else {
            if cur.len() >= 4 {
                runs.push(cp1252_decode(&cur));
            }
            cur.clear();
        }
    }
    if cur.len() >= 4 {
        runs.push(cp1252_decode(&cur));
    }
    runs.join("\n")
}

fn is_text_char(c: char) -> bool {
    c.is_alphanumeric()
        || matches!(c, ' ' | '.' | ',' | ';' | ':' | '!' | '?' | '-' | '\'' | '"' | '(' | ')' | '/' | '&' | '%' | '—' | '–' | '।')
}

/// Spreadsheet parser (calamine): .xls, .xlsx, .xlsm, .xlsb and .ods.
/// Each sheet becomes a level-1 heading block plus one text block of
/// its rows ("cell | cell | …"); empty rows are skipped.
pub struct SpreadsheetParser;

impl DocumentParser for SpreadsheetParser {
    fn name(&self) -> &'static str {
        "spreadsheet"
    }

    fn supported_extensions(&self) -> &'static [&'static str] {
        &[".xls", ".xlsx", ".xlsm", ".xlsb", ".ods"]
    }

    fn parse(&self, file_name: &str, bytes: &[u8]) -> Result<Vec<ContentBlock>> {
        use calamine::Reader as _;
        // calamine 0.37 has no format-sniffing reader over a generic
        // stream, so dispatch on the extension to its concrete readers.
        let lower = file_name.to_lowercase();
        // Zip-based sheets (.xlsx/.xlsm/.xlsb/.ods): calamine
        // decompresses internally, so refuse bombs first. Only
        // legacy .xls is an OLE container, not a zip.
        if !lower.ends_with(".xls") {
            check_zip_bomb(file_name, bytes)?;
        }
        let cursor = || std::io::Cursor::new(bytes.to_vec());
        let fail = |e: &dyn std::fmt::Debug| {
            Error::BadRequest(format!("spreadsheet extraction failed for {file_name}: {e:?}"))
        };
        let blocks = if lower.ends_with(".xls") {
            workbook_blocks(calamine::Xls::new(cursor()).map_err(|e| fail(&e))?)
        } else if lower.ends_with(".xlsb") {
            workbook_blocks(calamine::Xlsb::new(cursor()).map_err(|e| fail(&e))?)
        } else if lower.ends_with(".ods") {
            workbook_blocks(calamine::Ods::new(cursor()).map_err(|e| fail(&e))?)
        } else {
            workbook_blocks(calamine::Xlsx::new(cursor()).map_err(|e| fail(&e))?)
        };
        if blocks.is_empty() {
            return Err(Error::BadRequest(format!("{file_name} has no extractable text")));
        }
        Ok(blocks)
    }
}

/// Shared sheet walker for every calamine reader: one heading block
/// per sheet plus one block of "cell | cell" rows (empty rows skipped).
fn workbook_blocks<RS, R>(mut wb: R) -> Vec<ContentBlock>
where
    RS: std::io::Read + std::io::Seek,
    R: calamine::Reader<RS>,
{
    let mut blocks = Vec::new();
    for (sheet, range) in wb.worksheets() {
        let mut lines: Vec<String> = Vec::new();
        for row in range.rows() {
            let cells: Vec<String> = row.iter().map(cell_text).collect();
            if cells.iter().all(|c| c.is_empty()) {
                continue;
            }
            lines.push(cells.join(" | "));
        }
        if lines.is_empty() {
            continue;
        }
        blocks.push(ContentBlock::Text {
            text: sheet,
            level: 1,
            page_idx: None,
        });
        blocks.push(ContentBlock::Text {
            text: lines.join("\n"),
            level: 0,
            page_idx: None,
        });
    }
    blocks
}

fn cell_text(c: &calamine::Data) -> String {
    match c {
        calamine::Data::Empty => String::new(),
        calamine::Data::String(s) => s.clone(),
        calamine::Data::Float(f) => {
            if f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{}", *f as i64)
            } else {
                format!("{f}")
            }
        }
        calamine::Data::Int(i) => format!("{i}"),
        calamine::Data::Bool(b) => format!("{b}"),
        calamine::Data::DateTime(dt) => format!("{dt}"),
        calamine::Data::DateTimeIso(s) | calamine::Data::DurationIso(s) => s.clone(),
        calamine::Data::Error(e) => format!("{e:?}"),
    }
}

/// Pick a parser by name (`"auto"` = by file extension).
pub fn get_parser(
    name: &str,
    file_name: &str,
    config: &RagAnythingConfig,
) -> Result<Arc<dyn DocumentParser>> {
    let parsers: Vec<Arc<dyn DocumentParser>> = vec![
        Arc::new(PdfParser::new(config)),
        Arc::new(TextParser),
        Arc::new(ImageParser::new(config)),
        Arc::new(OfficeDocParser),
        Arc::new(HtmlParser),
        Arc::new(RtfParser),
        Arc::new(LegacyDocParser),
        Arc::new(SpreadsheetParser),
    ];
    if name != "auto" {
        return parsers
            .into_iter()
            .find(|p| p.name() == name)
            .ok_or_else(|| Error::Config(format!("unknown parser: {name}")));
    }
    let lower = file_name.to_lowercase();
    parsers
        .into_iter()
        .find(|p| p.supported_extensions().iter().any(|e| lower.ends_with(e)))
        .ok_or_else(|| Error::BadRequest(format!("unsupported file type: {file_name}")))
}

/// File extensions accepted for batch ingestion.
pub fn supported_extensions() -> Vec<String> {
    [
        ".pdf", ".txt", ".md", ".markdown", ".rst", ".csv", ".tsv", ".doc", ".docx", ".docm",
        ".odt", ".html", ".htm", ".rtf", ".xls", ".xlsx", ".xlsm", ".xlsb", ".ods", ".png", ".jpg", ".jpeg",
        ".webp", ".bmp", ".tif", ".tiff", ".gif",
    ]
    .into_iter()
    .map(|s| s.to_string())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_parser_extracts_headings() {
        let blocks = TextParser
            .parse("doc.md", b"# Agreement\n\nBody text here.\n")
            .unwrap();
        assert!(matches!(&blocks[0], ContentBlock::Text { level: 1, .. }));
        assert!(matches!(&blocks[1], ContentBlock::Text { level: 0, .. }));
    }

    #[test]
    fn text_parser_retags_tables() {
        let blocks = TextParser
            .parse("t.md", b"| a | b |\n|---|---|\n| 1 | 2 |\n")
            .unwrap();
        assert!(matches!(&blocks[0], ContentBlock::Table { .. }));
    }

    #[test]
    fn auto_parser_picks_by_extension() {
        let config = RagAnythingConfig::default();
        assert_eq!(get_parser("auto", "x.pdf", &config).unwrap().name(), "pdf");
        assert_eq!(get_parser("auto", "x.txt", &config).unwrap().name(), "text");
        assert!(get_parser("auto", "x.xyz", &config).is_err());
    }

    fn fixture(name: &str) -> Vec<u8> {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read(&path).unwrap_or_else(|e| panic!("missing fixture {path}: {e}"))
    }

    fn blocks_text(blocks: &[ContentBlock]) -> String {
        blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text, .. } => Some(text.clone()),
                ContentBlock::Table { body, .. } => Some(body.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn auto_parser_covers_the_full_format_matrix() {
        let config = RagAnythingConfig::default();
        for (file, want) in [
            ("a.png", "image"), ("a.jpg", "image"), ("a.jpeg", "image"),
            ("a.webp", "image"), ("a.bmp", "image"), ("a.tif", "image"),
            ("a.tiff", "image"), ("a.gif", "image"),
            ("a.docx", "office"), ("a.docm", "office"), ("a.odt", "office"),
            ("a.html", "html"), ("a.htm", "html"),
            ("a.rtf", "rtf"),
            ("a.doc", "doc"),
            ("a.xls", "spreadsheet"), ("a.xlsx", "spreadsheet"),
            ("a.xlsm", "spreadsheet"), ("a.xlsb", "spreadsheet"),
            ("a.ods", "spreadsheet"),
            ("a.csv", "text"), ("a.tsv", "text"),
        ] {
            assert_eq!(
                get_parser("auto", file, &config).unwrap().name(),
                want,
                "wrong parser for {file}"
            );
        }
        assert!(get_parser("auto", "a.heic", &config).is_err());
        let exts = supported_extensions();
        for e in [".docx", ".doc", ".odt", ".html", ".htm", ".rtf", ".xlsx", ".xlsb", ".ods", ".csv", ".png", ".jpeg", ".webp", ".tiff", ".gif"] {
            assert!(exts.iter().any(|x| x == e), "supported_extensions missing {e}");
        }
    }

    #[test]
    fn office_formats_extract_their_text() {
        let config = RagAnythingConfig::default();
        for name in ["fixture.docx", "fixture.docm", "fixture.odt", "fixture.rtf", "fixture.doc"] {
            let parser = get_parser("auto", name, &config).unwrap();
            let text = blocks_text(&parser.parse(name, &fixture(name)).unwrap());
            assert!(text.contains("ZEBRAFIXTUREDOC"), "{name} lost its text: {text:.120}");
            assert!(text.contains("310"), "{name} lost the royalty figure");
        }
        // Table cells survive as separated text in the zip+XML formats.
        let parser = get_parser("auto", "fixture.docx", &config).unwrap();
        let text = blocks_text(&parser.parse("fixture.docx", &fixture("fixture.docx")).unwrap());
        assert!(text.contains("Kankar Mines"), "docx table text missing: {text:.200}");
    }

    #[test]
    fn spreadsheet_formats_extract_cells() {
        let config = RagAnythingConfig::default();
        for name in ["fixture.xlsx", "fixture.xls", "fixture.ods"] {
            let parser = get_parser("auto", name, &config).unwrap();
            let text = blocks_text(&parser.parse(name, &fixture(name)).unwrap());
            assert!(text.contains("ZEBRAFIXTURESHEET"), "{name} lost its cells: {text:.120}");
            assert!(text.contains("310"), "{name} lost the amount cell");
            assert!(text.contains("Ledger"), "{name} lost the sheet name");
        }
    }

    fn zip_with_entry(name: &str, data: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            w.start_file(name, opts).unwrap();
            w.write_all(data).unwrap();
            w.finish().unwrap();
        }
        buf.into_inner()
    }

    /// Patch every local+central header field at the given offsets.
    fn patch_zip_headers(bytes: &mut [u8], value: &[u8], local_off: usize, central_off: usize) {
        for sig_off in [(b"PK\x03\x04".as_slice(), local_off), (b"PK\x01\x02".as_slice(), central_off)] {
            let (sig, off) = sig_off;
            let mut i = 0;
            while let Some(pos) = bytes[i..].windows(4).position(|w| w == sig) {
                let at = i + pos + off;
                bytes[at..at + value.len()].copy_from_slice(value);
                i += pos + 4;
            }
        }
    }

    #[test]
    fn spreadsheet_zip_lying_headers_and_xlsb_are_refused() {
        // 2 MiB of zeros deflates to ~2 KB (>100:1). Declare 1 MiB
        // (ratio-exempt) in the headers: the actual decompressed
        // bytes must still be caught, not the declared size.
        let mut bomb = zip_with_entry("xl/sharedStrings.xml", &vec![0u8; 2 * 1024 * 1024]);
        patch_zip_headers(&mut bomb, &(1024u32 * 1024).to_le_bytes(), 22, 24);
        let err = check_zip_bomb("a.xlsx", &bomb).unwrap_err();
        assert!(err.to_string().contains("zip bomb"), "{err}");
        // .xlsb is a zip container too: same bomb, honest headers,
        // must hit the bomb check instead of calamine.
        let honest = zip_with_entry("xl/worksheets/sheet1.bin", &vec![0u8; 2 * 1024 * 1024]);
        let err = SpreadsheetParser.parse("a.xlsb", &honest).unwrap_err();
        assert!(err.to_string().contains("zip bomb"), "{err}");
        // An entry the zip reader cannot open (unsupported method)
        // is refused, never skipped past unscanned.
        let mut bad_method = zip_with_entry("xl/sharedStrings.xml", b"hello");
        patch_zip_headers(&mut bad_method, &99u16.to_le_bytes(), 8, 10);
        assert!(check_zip_bomb("a.xlsx", &bad_method).is_err());
    }

    #[test]
    fn xml_and_rtf_strippers_handle_their_markup() {
        let xml = "<w:p><w:r><w:t>Fish &amp; Chips</w:t></w:r></w:p><w:p><w:r><w:t>Second</w:t></w:r></w:p>";
        let text = xml_to_text(xml);
        assert!(text.contains("Fish & Chips"), "entity/para handling: {text}");
        assert!(text.contains("Second"));
        let rtf = r"{\rtf1\ansi{\fonttbl{\f0 Arial;}}\f0\fs24 Hello \b World\b0\par Second line \'93quoted\'94}";
        let text = rtf_to_text(rtf.as_bytes());
        assert!(text.contains("Hello"), "rtf body: {text}");
        assert!(text.contains("World"), "rtf body: {text}");
        assert!(text.contains("Second line"), "rtf \\par: {text}");
        assert!(text.contains('\u{201c}'), "rtf hex escape: {text}");
        assert!(!text.contains("Arial"), "font table must be skipped: {text}");
    }

    #[test]
    fn html_extracts_text_and_skips_script_style() {
        let html = "<html><head><title>Rajya Sabha Answer</title><style>.x{color:red}</style></head>\
            <body><script>var secret = 1;</script><!-- a comment -->\
            <h1>Question &amp; Answer</h1><p>Fish &amp; Chips&nbsp;310</p>\
            <table><tr><td>Kankar</td><td>Mines</td></tr></table>\
            <p title=\"a > b\">Second&nbsp;para &#8377;500</p></body></html>";
        let blocks = HtmlParser.parse("a.html", html.as_bytes()).unwrap();
        let text = blocks_text(&blocks);
        assert!(text.contains("Rajya Sabha Answer"), "title text: {text}");
        assert!(text.contains("Fish & Chips"), "entity handling: {text}");
        assert!(text.contains("310"), "figure survives: {text}");
        assert!(text.contains("Kankar"), "table cell: {text}");
        assert!(text.contains("Mines"), "table cell: {text}");
        assert!(text.contains("Second"), "quoted-attr tag: {text}");
        assert!(text.contains('\u{20b9}'), "numeric ref: {text}");
        assert!(!text.contains("secret"), "script body must be skipped: {text}");
        assert!(!text.contains("color:red"), "style body must be skipped: {text}");
        assert!(!text.contains("a comment"), "comment must be skipped: {text}");
        assert!(!text.contains("&nbsp;"), "nbsp must decode: {text}");
    }

    #[test]
    fn html_decodes_cp1252_bytes() {
        // 0x93/0x94 are CP1252 curly quotes; invalid as UTF-8.
        let html = b"<p>\x93Quoted\x94 text</p>";
        let text = html_to_text(html);
        assert!(text.contains('\u{201c}'), "cp1252 fallback: {text}");
        assert!(text.contains("Quoted"), "cp1252 fallback: {text}");
    }

    #[test]
    fn doc_stream_text_uses_the_fib_range() {
        // Synthetic WordDocument stream: garbage, then the main text
        // (UTF-16LE) inside the fcMin..fcMax window the FIB advertises.
        let mut stream = vec![0u8; 0x40];
        let text = "The quick brown fox agreement text lives here.";
        let mut enc = Vec::new();
        for u in text.encode_utf16() {
            enc.extend_from_slice(&u.to_le_bytes());
        }
        let fc_min = stream.len() as u32;
        stream.extend_from_slice(&enc);
        let fc_max = stream.len() as u32;
        stream[0x18..0x1C].copy_from_slice(&fc_min.to_le_bytes());
        stream[0x1C..0x20].copy_from_slice(&fc_max.to_le_bytes());
        let out = doc_stream_text(&stream);
        assert!(out.contains("quick brown fox"), "fib extraction: {out}");
    }

    #[test]
    fn pdf_extraction_failure_falls_back_to_ocr_only_pages() {
        // Successful extraction splits on the page separator.
        let (pages, extraction_error) =
            page_texts_from_extraction("a.pdf", Ok("one\u{c}two".to_string()), Some(2)).unwrap();
        assert_eq!(pages, vec!["one".to_string(), "two".to_string()]);
        assert_eq!(extraction_error, None);
        // Failed extraction with a known page count degrades to
        // empty layers the OCR fallback will read from renders,
        // and carries the failure reason for OCR-off callers.
        let (pages, extraction_error) = page_texts_from_extraction(
            "a.pdf",
            Err("extractor panicked".to_string()),
            Some(3),
        )
        .unwrap();
        assert_eq!(pages, vec![String::new(), String::new(), String::new()]);
        assert_eq!(extraction_error.as_deref(), Some("extractor panicked"));
        // Failed extraction with no page count stays a hard error.
        let err = page_texts_from_extraction("a.pdf", Err("boom".to_string()), None).unwrap_err();
        assert!(err.to_string().contains("pdf extraction failed"), "{err}");
        let err = page_texts_from_extraction("a.pdf", Err("boom".to_string()), Some(0))
            .unwrap_err();
        assert!(err.to_string().contains("pdf extraction failed"), "{err}");
        // Garbage bytes: no extraction, no page count, hard error —
        // never a panic out of the parser.
        let err = pdf_page_texts("a.pdf", b"not a pdf at all").unwrap_err();
        assert!(err.to_string().contains("pdf extraction failed"), "{err}");
    }

    /// Minimal one-page PDF whose Type0 font carries a ToUnicode
    /// CMap with a 3-byte bfrange start code — the exact shape
    /// that makes adobe-cmap-parser panic ("bad length of
    /// hexstring", observed live in the chunk fleet).
    fn pdf_with_bad_cmap() -> Vec<u8> {
        let cmap = "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n1 beginbfrange\n<0000> <0002> <000000>\nendbfrange\nendcmap\nCMapName currentdict /CMap defineresource pop\nend\nend";
        let content = "BT /F1 24 Tf 100 700 Td <0001> Tj ET";
        let objects: Vec<String> = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>".into(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
            "<< /Type /Font /Subtype /Type0 /BaseFont /Fake /Encoding /Identity-H /DescendantFonts [6 0 R] /ToUnicode 7 0 R >>".into(),
            "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Fake /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor 8 0 R /DW 1000 >>".into(),
            format!("<< /Length {} >>\nstream\n{cmap}\nendstream", cmap.len()),
            "<< /Type /FontDescriptor /FontName /Fake /Flags 4 /FontBBox [0 0 1000 1000] /ItalicAngle 0 /Ascent 800 /Descent -200 /CapHeight 700 /StemV 80 >>".into(),
        ];
        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.push_str(&format!("{} 0 obj\n{body}\nendobj\n", i + 1));
        }
        let xref_at = out.len();
        out.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1));
        for off in &offsets {
            out.push_str(&format!("{off:010} 00000 n \n"));
        }
        out.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n",
            objects.len() + 1
        ));
        out.into_bytes()
    }

    #[test]
    fn malformed_cmap_pdf_surfaces_extractor_panic_not_process_panic() {
        let bytes = pdf_with_bad_cmap();
        // The extractor panics inside pdf-extract/adobe-cmap-parser;
        // pdf_page_texts must contain it and report the reason.
        let (pages, extraction_error) = pdf_page_texts("bad-cmap.pdf", &bytes).unwrap();
        assert_eq!(pages, vec![String::new()]);
        assert_eq!(extraction_error.as_deref(), Some("extractor panicked"));
        // With OCR disabled the parser surfaces the panic as the
        // failure reason (corpus callers route this to OCR).
        let parser = PdfParser::without_ocr();
        let err = parser.parse("bad-cmap.pdf", &bytes).unwrap_err();
        assert!(err.to_string().contains("extractor panicked"), "{err}");
    }

    #[test]
    fn office_zip_bomb_is_rejected() {
        use std::io::Write as _;
        // ~4 MB of one repeated character deflates to a few KB
        // (ratio >> 100:1): a decompression bomb, not a document.
        let xml = format!(
            "<w:document><w:p><w:r><w:t>{}</w:t></w:r></w:p></w:document>",
            "a".repeat(4_000_000)
        );
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            zip.start_file(
                "word/document.xml",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
            zip.write_all(xml.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        assert!(buf.len() < 100_000, "fixture should be tiny: {}", buf.len());
        let err = OfficeDocParser.parse("bomb.docx", &buf).unwrap_err();
        assert!(err.to_string().contains("decompress"), "{err}");
    }

    #[test]
    fn zip_entry_read_is_hard_capped_by_budget() {
        use std::io::Write as _;
        let mut buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            zip.start_file("word/document.xml", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(b"<w:document>hello world, this is over ten bytes</w:document>")
                .unwrap();
            zip.finish().unwrap();
        }
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(buf)).unwrap();
        {
            let mut f = archive.by_name("word/document.xml").unwrap();
            assert!(read_zip_entry_capped(&mut f, 10, 100, "a.docx").is_err());
        }
        let mut f = archive.by_name("word/document.xml").unwrap();
        assert!(read_zip_entry_capped(&mut f, 1_000_000, 100, "a.docx").is_ok());
    }

    #[test]
    fn image_parser_without_ocr_reports_no_extractable_text() {
        let mut config = RagAnythingConfig::default();
        config.ocr_enabled = false;
        let parser = get_parser("auto", "photo.jpg", &config).unwrap();
        let err = parser.parse("photo.jpg", b"\xff\xd8\xff").unwrap_err();
        assert!(err.to_string().contains("has no extractable text"), "{err}");
    }
}
