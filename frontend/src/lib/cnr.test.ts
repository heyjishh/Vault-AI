/** CNR v1 (Phase 4 Task 16): shape only, official deep-links,
 *  SMS text. No external call is made by any of this. */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { ecourtsUrl, normaliseCnr, smsText } from './cnr.ts'

test('normaliseCnr: strips spaces/hyphens, uppercases, shape-checks', () => {
  assert.equal(normaliseCnr('DLHC010012342027'), 'DLHC010012342027')
  assert.equal(normaliseCnr(' dlhc-0100 1234-2027 '), 'DLHC010012342027')
  for (const bad of ['', 'DLHC01001234202', 'DL1C010012342027',
    'DLHC01001234202A', 'not-a-cnr']) {
    assert.equal(normaliseCnr(bad), null, bad)
  }
})

test('ecourtsUrl: district vs High Court official portals', () => {
  assert.equal(ecourtsUrl('district'), 'https://services.ecourts.gov.in/')
  assert.equal(ecourtsUrl('high_court'), 'https://hcservices.ecourts.gov.in/')
  assert.equal(ecourtsUrl(null), 'https://services.ecourts.gov.in/')
})

test('smsText: ECOURTS <CNR> reference text', () => {
  assert.equal(smsText('DLHC010012342027'), 'ECOURTS DLHC010012342027')
})
