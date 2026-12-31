// Handwriting OCR via Google Lens in Chrome (zero cost, better for difficult
// handwriting than local OCR). Usage:
//   node browser/ocr-lens.mjs page-image.png blocks.json
// Opens Lens upload, uploads the image, opens the Text tab and extracts
// recognized lines into the same blocks JSON shape the worker produces.
// NOTE: Lens UI selectors change often; run HEADFUL=1 first time.
import { chromium } from 'playwright-core';
import fs from 'node:fs';

const [image, output] = process.argv.slice(2);
const candidates = [process.env.CHROME_PATH, '/usr/bin/google-chrome',
  '/usr/bin/chromium', '/usr/bin/chromium-browser'].filter(Boolean);
let browser = null;
for (const exe of candidates) {
  try { browser = await chromium.launch({ executablePath: exe, headless: !process.env.HEADFUL }); break; }
  catch {}
}
if (!browser) browser = await chromium.launch({ headless: !process.env.HEADFUL });
const page = await browser.newPage();
await page.goto('https://lens.google.com/upload', { waitUntil: 'domcontentloaded', timeout: 60000 });
const fileInput = page.locator('input[type="file"]').first();
await fileInput.setInputFiles(image);
await page.waitForTimeout(6000);
// Click Text tab if present.
const textTab = page.getByText(/^Text$/).first();
if (await textTab.count()) { await textTab.click(); await page.waitForTimeout(3000); }
const lines = await page.evaluate(() => {
  const els = [...document.querySelectorAll('[data-text], .sHEBDb, div[role="button"]')];
  return els.map(e => (e.getAttribute('data-text') || e.innerText || '').trim())
            .filter(t => t.length > 1);
});
await browser.close();
const unique = [...new Set(lines)];
const blocks = unique.map((text, i) => ({
  x: 60, y: 80 + i * 34, w: 470, size: 16, html: text, ocr_confidence: null,
  ocr_engine: 'google-lens'
}));
fs.writeFileSync(output, JSON.stringify(blocks, null, 1));
console.log(JSON.stringify({ ok: true, blocks: blocks.length, output }));
