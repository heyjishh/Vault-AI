//! Document editing primitives (Piece 85).
//!
//! The server-side edit flow (propose → approve → write back as a new
//! version) needs three things the codebase did not have; this module
//! is exactly those, nothing more:
//!
//! - [`apply_edit`] — one LLM edit pass over a document's text: the
//!   complete edited document back, fences stripped, provider failure
//!   pages rejected via the shared `is_failure_output` detector.
//! - [`compute_diff`] — a paragraph-level diff (added / removed
//!   passages) a human can actually approve from. Paragraphs are the
//!   unit because document edits are passage edits; a character diff
//!   of a contract is unreviewable.
//! - [`text_to_rtf`] — a minimal RTF writer so an edited RTF document
//!   can be regenerated in its own format server-side (the response
//!   export machinery is browser-side TypeScript and cannot be called
//!   from here). Formats with no server-side writer (PDF, DOCX) fall
//!   back to a stored text version, and the receipt says so — see the
//!   server's edit store.

use legal_rag_common::{Error, Result};
use serde::{Deserialize, Serialize};

use crate::llm::{is_failure_output, LlmClient};

const EDIT_SYSTEM: &str = "You are a precise legal-document editor. Apply the EDIT INSTRUCTION to the \
DOCUMENT and return the COMPLETE edited document text — every passage, in order — and nothing else: \
no commentary, no summary of changes, no code fences. Apply the instruction exactly and completely; \
preserve everything the instruction does not touch, including headings, numbering, defined terms, \
names, dates and amounts. If the instruction asks for a passage to be added, write it in the \
document's own register and place it where it belongs.";

/// Run one edit pass: (document title, original text, instruction) →
/// the full edited text. An empty or provider-failure completion is
/// an error, never an "edited" document.
pub async fn apply_edit(
    llm: &dyn LlmClient,
    title: &str,
    original_text: &str,
    instruction: &str,
) -> Result<String> {
    let user = format!(
        "DOCUMENT TITLE: {title}\n\nEDIT INSTRUCTION: {instruction}\n\nDOCUMENT:\n{original_text}"
    );
    let raw = llm.complete(EDIT_SYSTEM, &user).await?;
    let text = strip_fences(&raw);
    if text.trim().is_empty() {
        return Err(Error::Upstream("edit pass returned no text".to_string()));
    }
    if is_failure_output(text.trim()) {
        return Err(Error::Upstream(
            "edit pass returned a provider failure page".to_string(),
        ));
    }
    Ok(text.trim().to_string())
}

/// Remove a wrapping markdown code fence, if the model added one.
fn strip_fences(raw: &str) -> String {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix("```") {
        // Drop the fence line (and its optional language tag), then a
        // trailing fence if present.
        let body = match rest.find('\n') {
            Some(i) => &rest[i + 1..],
            None => rest,
        };
        let body = body.trim_end();
        let body = body.strip_suffix("```").unwrap_or(body);
        return body.trim().to_string();
    }
    t.to_string()
}

// ---------------------------------------------------------------------------
// Paragraph diff
// ---------------------------------------------------------------------------

/// Added and removed passages between two versions of a document,
/// in document order.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PassageDiff {
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

impl PassageDiff {
    pub fn added_count(&self) -> usize {
        self.added.len()
    }
    pub fn removed_count(&self) -> usize {
        self.removed.len()
    }
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
    /// One-line summary for receipts and list views.
    pub fn summary_line(&self) -> String {
        format!(
            "{} passage(s) added, {} removed",
            self.added.len(),
            self.removed.len()
        )
    }
}

/// Split a document into its paragraphs (blank-line separated,
/// trimmed, empties dropped). CRLF is normalized first.
fn paragraphs(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n");
    normalized
        .split("\n\n")
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}

/// DP table cap: beyond this many paragraph pairs the exact LCS is
/// not worth its memory; the multiset fallback takes over.
const LCS_CELL_CAP: usize = 4_000_000;

/// Compute the passage diff between two document versions.
pub fn compute_diff(old_text: &str, new_text: &str) -> PassageDiff {
    let old = paragraphs(old_text);
    let new = paragraphs(new_text);
    if old == new {
        return PassageDiff::default();
    }
    if old.len() * new.len() > LCS_CELL_CAP {
        return multiset_diff(&old, &new);
    }
    // LCS lengths, then backtrack to find the matched indices.
    let (n, m) = (old.len(), new.len());
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if old[i] == new[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }
    let mut matched_old = vec![false; n];
    let mut matched_new = vec![false; m];
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if old[i] == new[j] {
            matched_old[i] = true;
            matched_new[j] = true;
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    PassageDiff {
        added: new
            .iter()
            .zip(matched_new.iter())
            .filter(|(_, matched)| !**matched)
            .map(|(p, _)| p.clone())
            .collect(),
        removed: old
            .iter()
            .zip(matched_old.iter())
            .filter(|(_, matched)| !**matched)
            .map(|(p, _)| p.clone())
            .collect(),
    }
}

/// Order-insensitive fallback for very large documents: passages are
/// matched as a multiset; surplus occurrences are the diff.
fn multiset_diff(old: &[String], new: &[String]) -> PassageDiff {
    use std::collections::HashMap;
    let mut counts: HashMap<&str, i64> = HashMap::new();
    for p in old {
        *counts.entry(p.as_str()).or_default() += 1;
    }
    for p in new {
        *counts.entry(p.as_str()).or_default() -= 1;
    }
    let mut removed = Vec::new();
    let mut seen: HashMap<&str, i64> = HashMap::new();
    for p in old {
        let surplus = counts.get(p.as_str()).copied().unwrap_or(0);
        let used = seen.entry(p.as_str()).or_default();
        if *used < surplus {
            removed.push(p.clone());
            *used += 1;
        }
    }
    let mut added = Vec::new();
    let mut seen: HashMap<&str, i64> = HashMap::new();
    for p in new {
        let deficit = -counts.get(p.as_str()).copied().unwrap_or(0);
        let used = seen.entry(p.as_str()).or_default();
        if *used < deficit {
            added.push(p.clone());
            *used += 1;
        }
    }
    PassageDiff { added, removed }
}

// ---------------------------------------------------------------------------
// Minimal RTF writer
// ---------------------------------------------------------------------------

/// Render plain text as a minimal, valid RTF document: every line a
/// paragraph, RTF metacharacters escaped, non-ASCII as `\uN` escapes.
/// Deliberately plain — it preserves the TEXT faithfully, not the
/// source document's styling (the receipt notes this where relevant).
pub fn text_to_rtf(text: &str) -> String {
    let mut out = String::from(
        "{\\rtf1\\ansi\\deff0{\\fonttbl{\\f0\\fnil Times New Roman;}}\\f0\\fs24\n",
    );
    for line in text.replace("\r\n", "\n").split('\n') {
        for ch in line.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '{' => out.push_str("\\{"),
                '}' => out.push_str("\\}"),
                c if (c as u32) < 128 => out.push(c),
                c => {
                    // RTF \uN takes a signed 16-bit value.
                    let n = (c as u32) as i32;
                    let n = if n > 32767 { n - 65536 } else { n };
                    out.push_str(&format!("\\u{n}?"));
                }
            }
        }
        out.push_str("\\par\n");
    }
    out.push('}');
    out
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// Piece 93 — render plain text as a real Word `.docx` (OOXML
/// zip): one paragraph per line, blank lines as empty
/// paragraphs. Written beside `text_to_rtf` so every export of
/// a document's text shares one home.
pub fn text_to_docx(text: &str) -> Vec<u8> {
    use std::io::Write;
    let mut body = String::new();
    for line in text.replace("\r\n", "\n").split('\n') {
        if line.is_empty() {
            body.push_str("<w:p/>");
        } else {
            body.push_str(&format!(
                "<w:p><w:r><w:t xml:space=\"preserve\">{}</w:t></w:r></w:p>",
                xml_escape(line)
            ));
        }
    }
    let document = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\">\
         <w:body>{body}<w:sectPr><w:pgSz w:w=\"12240\" w:h=\"15840\"/></w:sectPr></w:body></w:document>"
    );
    let content_types = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
        <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
        <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
        <Default Extension=\"xml\" ContentType=\"application/xml\"/>\
        <Override PartName=\"/word/document.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml\"/>\
        </Types>";
    let rels = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
        <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
        <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"word/document.xml\"/>\
        </Relationships>";
    let mut buf = Vec::new();
    {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let _ = zip.start_file("[Content_Types].xml", opts);
        let _ = zip.write_all(content_types.as_bytes());
        let _ = zip.start_file("_rels/.rels", opts);
        let _ = zip.write_all(rels.as_bytes());
        let _ = zip.start_file("word/document.xml", opts);
        let _ = zip.write_all(document.as_bytes());
        let _ = zip.finish();
    }
    buf
}

fn pdf_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            c if (c as u32) < 128 && !(c as u32 == 10 || c as u32 == 13) => out.push(c),
            // WinAnsi-ish fallback: non-ASCII becomes '?'.
            _ => out.push('?'),
        }
    }
    out
}

/// Piece 93 — render plain text as a minimal, valid PDF
/// (standard Helvetica, one text line per source line, paginated
/// at 52 lines). Hand-rolled because the tree has no PDF
/// generator crate (only `pdf-extract` for reading) — the output
/// is verified by round-tripping through that same extractor.
pub fn text_to_pdf(text: &str) -> Vec<u8> {
    const LINES_PER_PAGE: usize = 52;
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let pages: Vec<&[&str]> = if lines.is_empty() {
        vec![&[][..]]
    } else {
        lines.chunks(LINES_PER_PAGE).collect()
    };
    // Object layout: 1 catalog, 2 pages, 3 font, then per page a
    // page object + a content object (4 + 2i, 5 + 2i).
    let mut objects: Vec<Vec<u8>> = Vec::new();
    objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    let kids: Vec<String> = (0..pages.len()).map(|i| format!("{} 0 R", 4 + 2 * i)).collect();
    objects.push(format!("<< /Type /Pages /Kids [{}] /Count {} >>", kids.join(" "), pages.len()).into_bytes());
    objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec());
    for (i, page_lines) in pages.iter().enumerate() {
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {} 0 R >>",
                5 + 2 * i
            )
            .into_bytes(),
        );
        let mut content = String::from("BT /F1 11 Tf 56 744 Td 14 TL\n");
        for (j, line) in page_lines.iter().enumerate() {
            if j > 0 {
                content.push_str("T*\n");
            }
            if !line.is_empty() {
                // Long lines are clipped at the page edge by the
                // viewer; cap at 92 chars to stay on the sheet.
                let clipped: String = line.chars().take(92).collect();
                content.push_str(&format!("({}) Tj\n", pdf_escape(&clipped)));
            }
        }
        content.push_str("ET");
        objects.push(
            format!("<< /Length {} >>\nstream\n{}\nendstream", content.len(), content).into_bytes(),
        );
    }
    let mut out: Vec<u8> = Vec::new();
    out.extend_from_slice(b"%PDF-1.4\n");
    let mut offsets: Vec<usize> = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(obj);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref_at = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for off in &offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF",
            objects.len() + 1,
            xref_at
        )
        .as_bytes(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::MockLlm;

    #[test]
    fn docx_writer_produces_a_real_ooxml_zip() {
        let bytes = text_to_docx("First line of the proposal.\n\nSecond paragraph with <angle> & amp.");
        assert_eq!(&bytes[..2], b"PK", "a docx is a zip");
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut xml = String::new();
        use std::io::Read;
        archive
            .by_name("word/document.xml")
            .unwrap()
            .read_to_string(&mut xml)
            .unwrap();
        assert!(xml.contains("First line of the proposal."), "{xml}");
        assert!(xml.contains("Second paragraph with &lt;angle&gt; &amp; amp."), "{xml}");
    }

    #[test]
    fn pdf_writer_produces_extractable_text() {
        let bytes = text_to_pdf("The notice period is six weeks.\nThe deposit is held in escrow.");
        assert!(bytes.starts_with(b"%PDF"), "pdf magic");
        let text = pdf_extract::extract_text_from_mem(&bytes).unwrap();
        assert!(text.contains("notice period is six weeks"), "{text}");
        assert!(text.contains("deposit is held in escrow"), "{text}");
    }

    const OLD: &str = "HEADING\n\nThe tenant shall pay rent monthly.\n\nThe deposit is one month of rent.\n\nEither party may terminate with notice.";
    const NEW: &str = "HEADING\n\nThe tenant shall pay rent monthly.\n\nThe deposit is two months of rent.\n\nEither party may terminate with notice.\n\nLate payment carries interest at 12% per annum.";

    #[test]
    fn diff_reports_added_and_removed_passages() {
        let d = compute_diff(OLD, NEW);
        assert_eq!(d.removed, vec!["The deposit is one month of rent.".to_string()]);
        assert_eq!(
            d.added,
            vec![
                "The deposit is two months of rent.".to_string(),
                "Late payment carries interest at 12% per annum.".to_string(),
            ]
        );
        assert_eq!(d.summary_line(), "2 passage(s) added, 1 removed");
    }

    #[test]
    fn diff_of_identical_text_is_empty() {
        assert!(compute_diff(OLD, OLD).is_empty());
        // Whitespace-only differences between paragraphs do not count.
        assert!(compute_diff(OLD, &OLD.replace("\n\n", "\n\n\n")).is_empty());
    }

    #[test]
    fn multiset_fallback_agrees_on_small_inputs() {
        let old = paragraphs(OLD);
        let new = paragraphs(NEW);
        let d = multiset_diff(&old, &new);
        assert_eq!(d.added_count(), 2);
        assert_eq!(d.removed_count(), 1);
    }

    #[test]
    fn rtf_escapes_metacharacters_and_unicode() {
        let rtf = text_to_rtf("Costs \\ {test} ₹500\n\nSecond para.");
        assert!(rtf.starts_with("{\\rtf1"));
        assert!(rtf.contains("\\\\"));
        assert!(rtf.contains("\\{test\\}"));
        // ₹ is U+20B9 = 8377 — under 32768, positive escape.
        assert!(rtf.contains("\\u8377?"));
        assert!(rtf.ends_with('}'));
        assert_eq!(rtf.matches("\\par").count(), 3);
    }

    #[tokio::test]
    async fn edit_pass_returns_the_model_text_and_strips_fences() {
        let llm = MockLlm::new("```\nThe deposit is two months of rent.\n```");
        let out = apply_edit(&llm, "Tenancy note", OLD, "double the deposit").await.unwrap();
        assert_eq!(out, "The deposit is two months of rent.");
    }

    #[tokio::test]
    async fn edit_pass_rejects_provider_failure_pages() {
        let llm = MockLlm::new("Sorry, something went wrong. Please try your request again.");
        let err = apply_edit(&llm, "T", OLD, "x").await.unwrap_err();
        assert!(err.to_string().to_lowercase().contains("failure"));
    }
}
