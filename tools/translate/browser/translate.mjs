#!/usr/bin/env node
// Google Translate Documents automation via Chrome + Playwright.
// One chunk per run. Fresh browser context every run, closed at the end,
// so each chunk is re-initiated clean exactly as designed.
//
// Usage: node browser/translate.mjs <input.pdf> <output.pdf> <source> <target>
// Env:   CHROME_PATH=/path/to/chrome   HEADFUL=1 (visible Chrome window)
import { chromium } from 'playwright-core';
import fs from 'node:fs';
import path from 'node:path';

const [input, output, source = 'auto', target = 'hi'] = process.argv.slice(2);
if (!input || !output) {
  console.error(JSON.stringify({ ok: false, error: 'usage: translate.mjs input.pdf output.pdf source target' }));
  process.exit(2);
}
const log = (step) => console.log(JSON.stringify({ step }));
const chromeCandidates = [
  process.env.CHROME_PATH,
  '/usr/bin/google-chrome', '/usr/bin/chromium', '/usr/bin/chromium-browser',
  undefined, // Playwright bundled Chromium: npx playwright-core install chromium
  '/opt/meta-chromium/chrome',
].filter((p, i, a) => (p === undefined || fs.existsSync(p)) && a.indexOf(p) === i);

let browser;
try {
  let launchError;
  for (const exe of chromeCandidates) {
    try {
      browser = await chromium.launch({
        executablePath: exe,
        headless: process.env.HEADFUL !== '1',
        args: ['--no-sandbox', '--disable-dev-shm-usage'],
      });
      break;
    } catch (e) { launchError = e; }
  }
  if (!browser) throw new Error('Could not launch Chrome. Install Chrome or run: npx playwright-core install chromium. Last error: ' + String(launchError).slice(0, 300));
  const context = await browser.newContext({
    acceptDownloads: true,
    viewport: { width: 1400, height: 900 },
    locale: 'en-US',
  });
  const page = await context.newPage();
  const url = `https://translate.google.com/?sl=${encodeURIComponent(source)}&tl=${encodeURIComponent(target)}&op=docs`;
  log('opening Google Translate Documents');
  await page.goto(url, { waitUntil: 'domcontentloaded', timeout: 60000 });
  await page.waitForTimeout(2500);

  // Consent dialog if Google shows one.
  for (const name of [/accept all/i, /i agree/i, /agree/i]) {
    const btn = page.getByRole('button', { name }).first();
    if (await btn.isVisible().catch(() => false)) { await btn.click().catch(() => {}); break; }
  }

  log('uploading chunk');
  const fileInput = page.locator('input[type="file"]').first();
  await fileInput.waitFor({ state: 'attached', timeout: 30000 });
  await fileInput.setInputFiles(path.resolve(input));
  await page.waitForTimeout(2000);

  // Click Translate (exact button, enabled after upload).
  const translateBtn = page.getByRole('button', { name: /^translate$/i }).first();
  await translateBtn.waitFor({ state: 'visible', timeout: 30000 });
  await page.waitForFunction(() => {
    const btns = [...document.querySelectorAll('button')];
    const b = btns.find((x) => x.textContent.trim().toLowerCase() === 'translate');
    return b && !b.disabled;
  }, { timeout: 30000 });
  log('translating on Google');
  await translateBtn.click();

  // Wait for the download button, then capture the download.
  const downloadBtn = page.getByRole('button', { name: /download translation/i }).first();
  const downloadLink = page.getByRole('link', { name: /download translation/i }).first();
  const deadline = Date.now() + 10 * 60 * 1000;
  let clicked = false;
  const downloadPromise = page.waitForEvent('download', { timeout: 10 * 60 * 1000 }).catch(() => null);
  while (Date.now() < deadline && !clicked) {
    if (await downloadBtn.isVisible().catch(() => false)) { await downloadBtn.click(); clicked = true; break; }
    if (await downloadLink.isVisible().catch(() => false)) { await downloadLink.click(); clicked = true; break; }
    const body = await page.locator('body').innerText().catch(() => '');
    if (/couldn.t translate|error|too large|exceeds/i.test(body) && !/translating/i.test(body)) {
      throw new Error('Google reported an error: ' + body.slice(0, 300).replace(/\s+/g, ' '));
    }
    await page.waitForTimeout(2000);
  }
  if (!clicked) throw new Error('Timed out waiting for Download translation button');
  log('downloading translated chunk');
  const download = await downloadPromise;
  if (!download) throw new Error('Download did not start');
  fs.mkdirSync(path.dirname(path.resolve(output)), { recursive: true });
  await download.saveAs(path.resolve(output));
  const bytes = fs.statSync(output).size;
  if (bytes < 500) throw new Error(`Downloaded file suspiciously small: ${bytes} bytes`);
  await context.close();
  console.log(JSON.stringify({ ok: true, output, bytes }));
} catch (err) {
  try {
    if (browser) {
      const pages = browser.contexts().flatMap((c) => c.pages());
      if (pages[0]) await pages[0].screenshot({ path: output + '.error.png' }).catch(() => {});
    }
  } catch {}
  console.error(JSON.stringify({ ok: false, error: String(err.message || err) }));
  process.exitCode = 1;
} finally {
  if (browser) await browser.close().catch(() => {});
}
