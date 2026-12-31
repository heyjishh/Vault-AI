/** Money + fee-access rules: `node --test src/lib/fees.test.ts`.
 *  Paise are exact integers end to end — formatting/parsing must
 *  never go through float rupees. */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  formatBps, formatPaise, hasFeeAccess, parsePercentToBps, parseRupeesToPaise,
} from './fees.ts'

test('formatPaise: exact ₹ with Indian grouping, always 2dp', () => {
  assert.equal(formatPaise(0), '₹0.00')
  assert.equal(formatPaise(1), '₹0.01')
  assert.equal(formatPaise(99), '₹0.99')
  assert.equal(formatPaise(100), '₹1.00')
  assert.equal(formatPaise(150_000), '₹1,500.00')
  assert.equal(formatPaise(12_345_678), '₹1,23,456.78')
  assert.equal(formatPaise(100_000_000), '₹10,00,000.00')
  assert.equal(formatPaise(-123_456), '-₹1,234.56')
  // Beyond float-rupee precision: string math, not paise / 100.
  assert.equal(formatPaise(123_456_789_012_345), '₹12,34,56,78,90,123.45')
  assert.throws(() => formatPaise(1.5))
})

test('parseRupeesToPaise: exact decimal string to paise, no float', () => {
  assert.equal(parseRupeesToPaise('0'), 0)
  assert.equal(parseRupeesToPaise('0.01'), 1)
  assert.equal(parseRupeesToPaise('1500'), 150_000)
  assert.equal(parseRupeesToPaise('1,23,456.78'), 12_345_678)
  assert.equal(parseRupeesToPaise('₹ 100.5'), 10_050)
  assert.equal(parseRupeesToPaise(' 42.50 '), 4_250)
  // More than 2dp, negatives and junk are refused, never rounded.
  for (const bad of ['', 'abc', '-5', '1.234', '1.2.3', '₹', '1e3', '.5', '5.']) {
    assert.equal(parseRupeesToPaise(bad), null, bad)
  }
})

test('tax percent <-> bps is exact', () => {
  assert.equal(parsePercentToBps('18'), 1800)
  assert.equal(parsePercentToBps('18.5'), 1850)
  assert.equal(parsePercentToBps('0.01'), 1)
  assert.equal(parsePercentToBps('0'), 0)
  assert.equal(parsePercentToBps('18.555'), null)
  assert.equal(parsePercentToBps('-1'), null)
  assert.equal(formatBps(1800), '18%')
  assert.equal(formatBps(1850), '18.5%')
  assert.equal(formatBps(1805), '18.05%')
  assert.equal(formatBps(0), '0%')
})

test('hasFeeAccess: owner, or editor with explicit grant only', () => {
  assert.equal(hasFeeAccess({ role: 'owner' }), true)
  assert.equal(hasFeeAccess({ role: 'editor', fee_access: true }), true)
  assert.equal(hasFeeAccess({ role: 'editor', fee_access: false }), false)
  assert.equal(hasFeeAccess({ role: 'editor' }), false)
  assert.equal(hasFeeAccess({ role: 'viewer', fee_access: true }), false)
  assert.equal(hasFeeAccess(undefined), false)
  assert.equal(hasFeeAccess(null), false)
})

test('money cap: parse refuses over-cap, format never throws on big integers', () => {
  // Server cap 10^13 paise = ₹1,00,00,00,00,000.00
  assert.equal(parseRupeesToPaise('100000000000'), 10_000_000_000_000)
  assert.equal(parseRupeesToPaise('100000000000.01'), null)
  assert.equal(parseRupeesToPaise('99999999999999999999'), null)
  // A legacy/aggregate value beyond JS safe integers must render,
  // not crash the Fees tab.
  assert.equal(formatPaise(9_007_199_254_740_992), '₹9,00,71,99,25,47,409.92')
  assert.throws(() => formatPaise(1.5))
})
