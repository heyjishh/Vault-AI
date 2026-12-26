// Translate OCR blocks JSON via Google Translate text mode in Chrome.
// Usage: node browser/translate-text.mjs blocks.json out.json <source> <target>
// Each block html is replaced with its translation. Used for handwritten /
// scanned pages where Google Translate Documents cannot read the text.
import { chromium } from 'playwright-core';
import fs from 'node:fs';

const [input, output, source = 'en', target = 'hi'] = process.argv.slice(2);
const blocks = JSON.parse(fs.readFileSync(input, 'utf8'));
const candidates = [process.env.CHROME_PATH, '/usr/bin/google-chrome',
  '/usr/bin/chromium', '/usr/bin/chromium-browser'].filter(Boolean);
let browser = null, lastErr = null;
for (const exe of candidates) {
  try { browser = await chromium.launch({ executablePath: exe, headless: !process.env.HEADFUL }); break; }
  catch (e) { lastErr = e; }
}
if (!browser) {
  try { browser = await chromium.launch({ headless: !process.env.HEADFUL }); }
  catch (e) { console.error(JSON.stringify({ ok: false, error: 'Could not launch Chrome: ' + (lastErr || e).message })); process.exit(1); }
}
const page = await browser.newPage();
for (const b of blocks) {
  const text = b.html.replace(/<[^>]+>/g, '');
  const url = 'https://translate.google.com/?sl=' + source + '&tl=' + target +
    '&text=' + encodeURIComponent(text) + '&op=translate';
  await page.goto(url, { waitUntil: 'domcontentloaded', timeout: 60000 });
  // Translated result container (Google Translate web UI).
  const sel = 'span[jsname="W297wb"], div[jsname="W297wb"], .ryNqvb';
  await page.waitForSelector(sel, { timeout: 30000 });
  await page.waitForTimeout(800);
  b.html = (await page.locator(sel).first().innerText()).trim();
}
await browser.close();
fs.writeFileSync(output, JSON.stringify(blocks, null, 1));
console.log(JSON.stringify({ ok: true, blocks: blocks.length, output }));
