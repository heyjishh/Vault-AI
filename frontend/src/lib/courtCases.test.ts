import { test } from 'node:test'
import assert from 'node:assert/strict'
import { caseLabel, courtCaseSearchParams, courtAlertLabel, aliasLines, courtLookupBody, deepLinkLabel, relationLabel, summaryMethodLabel, syncStateBanner, orderTypeLabel, finalOrderNotice } from './courtCases.ts'

test('courtCaseSearchParams: only set fields, normalised', () => {
  assert.deepEqual(courtCaseSearchParams({}), {})
  assert.deepEqual(
    courtCaseSearchParams({
      court: 'NCLT', bench: 'NCLT:DELHI', caseType: 'CP',
      number: '0123', year: '2024', cnr: 'dlhc01 001234 2027', q: ' abc ',
    }),
    {
      court: 'NCLT', bench: 'NCLT:DELHI', case_type: 'CP',
      number: '123', year: 2024, cnr: 'DLHC010012342027', q: 'abc',
    },
  )
  // Bad year / short CNR are dropped, never sent.
  assert.deepEqual(courtCaseSearchParams({ year: '24', cnr: 'DLHC' }), {})
})

test('caseLabel', () => {
  assert.equal(
    caseLabel({ canonical_key: 'k', case_type: 'CP', case_number: '123', case_year: 2024, cnr: null }),
    'CP 123/2024',
  )
  assert.equal(
    caseLabel({ canonical_key: 'DLHC010012342027', case_type: null, case_number: '1234', case_year: 2027, cnr: 'DLHC010012342027' }),
    'DLHC010012342027',
  )
})

test('courtLookupBody + syncStateBanner', () => {
  assert.deepEqual(
    courtLookupBody({ court: 'GSTAT', caseType: 'APL', number: '07', year: '2026' }),
    { court: 'GSTAT', case_type: 'APL', number: '7', year: 2026 },
  )
  assert.equal(syncStateBanner('fresh'), 'Up to date.')
  assert.match(syncStateBanner('needs_manual', 'captcha wall'), /manual check: captcha wall/)
  assert.match(syncStateBanner('stale'), /stale/)
})

test('courtAlertLabel', () => {
  assert.equal(
    courtAlertLabel({ field: 'next_date', old_value: '2027-01-10', new_value: '2027-02-15', matter_title: 'Rao' }),
    'Rao: Next hearing — 2027-01-10 → 2027-02-15',
  )
  assert.equal(
    courtAlertLabel({ field: 'new_order', old_value: null, new_value: '2027-01-10', matter_title: 'Rao' }),
    'Rao: New order — 2027-01-10',
  )
})

test('summaryMethodLabel', () => {
  assert.equal(
    summaryMethodLabel({ method: 'llm', model: 'm-1', generated_at: '2027-01-01T10:00:00Z', cached: true }),
    'AI summary (m-1) · generated 2027-01-01 · cached',
  )
  assert.match(
    summaryMethodLabel({ method: 'extractive', model: null, generated_at: null, cached: false }),
    /Extractive summary — no AI model used/,
  )
})

test('deepLinkLabel: portal search params unverified', () => {
  assert.match(deepLinkLabel('portal_search_unverified'), /parameters unverified/)
  assert.equal(deepLinkLabel('portal_home'), 'Official portal')
  assert.equal(deepLinkLabel(null), 'Official portal')
})

test('aliasLines + relationLabel', () => {
  assert.deepEqual(
    aliasLines({ ack_number: '1234', gstin: '07X' },
      [{ code: 'ack_number', label: 'Acknowledgement number' }]),
    ['Acknowledgement number: 1234', 'gstin: 07X'],
  )
  assert.equal(relationLabel({ relation: 'appeal_of', case_key: 'K1' }), 'Appeal of K1')
  assert.equal(relationLabel({ relation: 'ia_of', case_key: 'K2' }), 'IA / application in K2')
})

test('orderTypeLabel + finalOrderNotice: interim private, final-not-found', () => {
  assert.equal(orderTypeLabel('final'), 'Final')
  assert.equal(orderTypeLabel('interim'), 'Interim (private)')
  assert.equal(orderTypeLabel('daily'), 'Interim (private)')
  assert.equal(orderTypeLabel('unknown'), 'Interim (private)')
  assert.equal(finalOrderNotice(true, true), null)
  assert.match(finalOrderNotice(false, true), /Final order not found — interim shown only to you/)
  assert.match(finalOrderNotice(false, false), /Final order not found/)
  assert.doesNotMatch(finalOrderNotice(false, false), /shown only to you/)
})
