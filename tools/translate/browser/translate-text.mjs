// Translate OCR blocks JSON via Google Translate text mode in Chrome.
// Usage: node browser/translate-text.mjs blocks.json out.json <source> <target>
// Each block html is replaced with its translation. Used for handwritten /
// scanned pages where Google Translate Documents cannot read the text.
import { chromium } from 'playwright-core';
import fs from 'node:fs';

const [input, output, source = 'en', target = 'hi'] = process.argv.slice(2);
const blocks = JSON.parse(fs.readFileSync(input, 'utf8'));
const candidates = [process.env.CHROME_PATH, '/usr/bin/google-chrome-stable',
  '/usr/bin/google-chrome', '/usr/bin/chromium', '/usr/bin/chromium-browser'].filter(Boolean);
let browser = null, lastErr = null;
for (const exe of candidates) {
  try {
    browser = await chromium.launch({
      executablePath: exe, headless: !process.env.HEADFUL,
      args: ['--no-sandbox', '--disable-dev-shm-usage'],
    });
    break;
  } catch (e) { lastErr = e; }
}
if (!browser) {
  try { browser = await chromium.launch({ headless: !process.env.HEADFUL, args: ['--no-sandbox', '--disable-dev-shm-usage'] }); }
  catch (e) { console.error(JSON.stringify({ ok: false, error: 'Could not launch Chrome: ' + (lastErr || e).message })); process.exit(1); }
}
const context = await browser.newContext({
  locale: 'en-US',
  userAgent: 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36',
});
const page = await context.newPage();

// Google may show a consent wall (consent.google.com) before Translate.
async function dismissConsent() {
  for (const label of ['Accept all', 'I agree', 'Reject all', 'Accept']) {
    try {
      const btn = page.getByRole('button', { name: label, exact: false }).first();
      if (await btn.isVisible({ timeout: 1500 })) { await btn.click(); await page.waitForTimeout(1000); return; }
    } catch {}
  }
}

// Result selectors, newest Google Translate UI first, older fallbacks after.
const SELECTORS = [
  'span[jsname="W297wb"]',
  'div[jsname="W297wb"]',
  '.ryNqvb',
  'c-wiz [lang] span[jsname]',
  '[data-language] .Q4iAWc',
  '.Q4iAWc',
];

async function translateOne(text) {
  const url = 'https://translate.google.com/?sl=' + source + '&tl=' + target +
    '&text=' + encodeURIComponent(text) + '&op=translate';
  let lastError = null;
  for (let attempt = 1; attempt <= 3; attempt++) {
    try {
      await page.goto(url, { waitUntil: 'domcontentloaded', timeout: 60000 });
      await dismissConsent();
      // Wait for any result selector with non-empty text that differs from a
      // loading state; poll instead of a single waitForSelector so a UI
      // variant does not hard-fail the whole job.
      const deadline = Date.now() + 45000;
      while (Date.now() < deadline) {
        for (const sel of SELECTORS) {
          try {
            const loc = page.locator(sel).first();
            if (await loc.isVisible({ timeout: 500 })) {
              const out = (await loc.innerText()).trim();
              if (out) { await page.waitForTimeout(500); return (await loc.innerText()).trim() || out; }
            }
          } catch {}
        }
        // Captcha / unusual-traffic wall: fail fast with a clear message.
        const body = await page.locator('body').innerText().catch(() => '');
        if (/unusual traffic|captcha|not a robot/i.test(body)) {
          throw new Error('Google Translate captcha/unusual-traffic wall — retry later or run HEADFUL=1 to solve manually');
        }
        await page.waitForTimeout(1000);
      }
      throw new Error('Timed out waiting for translation result (UI selectors matched nothing)');
    } catch (e) {
      lastError = e;
      if (/captcha/i.test(e.message)) break;
      await page.waitForTimeout(2000 * attempt);
    }
  }
  // Debug evidence next to the output file.
  try {
    await page.screenshot({ path: output + '.error.png' });
    fs.writeFileSync(output + '.error.html', await page.content());
  } catch {}
  throw lastError;
}

try {
  for (const b of blocks) {
    const text = b.html.replace(/<[^>]+>/g, '').trim();
    if (!text) continue;
    b.html = await translateOne(text);
  }
} catch (e) {
  console.error(JSON.stringify({ ok: false, error: e.message, debug: output + '.error.png' }));
  await browser.close();
  process.exit(1);
}
await browser.close();
fs.writeFileSync(output, JSON.stringify(blocks, null, 1));
console.log(JSON.stringify({ ok: true, blocks: blocks.length, output }));
