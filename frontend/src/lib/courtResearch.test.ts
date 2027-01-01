import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  facetLabel, freshnessLabel, nextSelectionIndex, parseIdentifierQuery,
  parseResearchState, provenanceLabel, researchSearchParams, serializeResearchState,
  sortExactFirst, timelineLanes, toggleFacet, UNAVAILABLE_FACETS,
} from './courtResearch.ts'

test('parseIdentifierQuery: CNR, diary, case number, plain text', () => {
  assert.deepEqual(parseIdentifierQuery('dlhc01 001234 2027'),
    { kind: 'cnr', value: 'DLHC010012342027' })
  assert.deepEqual(parseIdentifierQuery('Diary No. 991/2024'),
    { kind: 'diary', value: '991/2024' })
  assert.deepEqual(parseIdentifierQuery('CP 123/2024'),
    { kind: 'case_number', value: 'CP 123/2024' })
  assert.deepEqual(parseIdentifierQuery('123/2024'),
    { kind: 'case_number', value: '123/2024' })
  assert.equal(parseIdentifierQuery('Alpha versus Beta').kind, 'text')
  assert.equal(parseIdentifierQuery('  ').kind, 'text')
})

test('facet toggle + search params (single-select per dimension)', () => {
  let sel = toggleFacet({}, 'court', 'NCLT')
  sel = toggleFacet(sel, 'status', 'Pending')
  sel = toggleFacet(sel, 'court', 'HC-DELHI') // replaces, not stacks
  assert.deepEqual(sel, { court: 'HC-DELHI', status: 'Pending' })
  sel = toggleFacet(sel, 'court', 'HC-DELHI') // same value clears
  assert.deepEqual(sel, { status: 'Pending' })
  assert.deepEqual(
    researchSearchParams(' CP 123/2024 ', {
      court_type: 'tribunal', year: '2024', summary_available: 'available',
      document_type: 'pdf', judge: 'Justice Rao',
    }),
    {
      q: 'CP 123/2024', court_type: 'tribunal', year: 2024,
      summary_available: true, document_type: 'pdf', judge: 'Justice Rao',
      limit: 50,
    },
  )
  assert.deepEqual(researchSearchParams('', {}), { limit: 50 })
})

test('sortExactFirst is a stable partition', () => {
  const rows = [
    { id: 'a', exact: false }, { id: 'b', exact: true },
    { id: 'c', exact: false }, { id: 'd', exact: true },
  ]
  assert.deepEqual(sortExactFirst(rows).map((r) => r.id), ['b', 'd', 'a', 'c'])
})

test('labels: facets, provenance, freshness, unavailable named honestly', () => {
  assert.equal(facetLabel('court_type'), 'Court type')
  assert.equal(facetLabel('summary_available'), 'Summary')
  assert.deepEqual(UNAVAILABLE_FACETS.map((f) => f.key), ['practice_area', 'precedent'])
  assert.match(UNAVAILABLE_FACETS[0].note, /not in our records/)
  assert.equal(provenanceLabel('corpus'), 'Corpus records')
  assert.equal(provenanceLabel('aws-open-data-dattam-labs'), 'Open data (AWS / Dattam Labs)')
  assert.equal(provenanceLabel('cause-list:hc-delhi'), 'Cause list')
  assert.equal(provenanceLabel('official-manual'), 'Official portal (manual import)')
  assert.equal(freshnessLabel({ freshness: 'not_synced', last_synced_at: null, last_order_date: '2024-06-01' }),
    'Not synced · last order 2024-06-01')
  assert.match(freshnessLabel({ freshness: 'fresh', last_synced_at: '2027-01-01T10:00:00Z', last_order_date: null }),
    /Fresh · synced 2027-01-01/)
})

test('timelineLanes: hearings and orders separate, newest first, undated last', () => {
  const lanes = timelineLanes(
    [
      { hearing_date: '2024-03-01', business_date: null, purpose: 'Args', judge: null, cause_list_type: null },
      { hearing_date: null, business_date: null, purpose: null, judge: null, cause_list_type: null },
      { hearing_date: '2024-05-01', business_date: null, purpose: 'Order', judge: null, cause_list_type: null },
    ],
    [
      { order_date: '2024-04-01', title: 'A', content_hash: 'a' },
      { order_date: null, title: 'B', content_hash: 'b' },
      { order_date: '2024-06-01', title: 'C', content_hash: 'c' },
    ],
  )
  assert.deepEqual(lanes.hearings.map((h) => h.hearing_date), ['2024-05-01', '2024-03-01', null])
  assert.deepEqual(lanes.orders.map((o) => o.title), ['C', 'A', 'B'])
})

test('preserved state round-trips and rejects junk; keyboard index clamps', () => {
  const state = { q: 'Alpha', facets: { court: 'NCLT' }, selectedKey: 'K1' }
  assert.deepEqual(parseResearchState(serializeResearchState(state)), state)
  assert.deepEqual(parseResearchState('not json'), { q: '', facets: {}, selectedKey: null })
  assert.deepEqual(parseResearchState('{"q":1,"facets":{"bogus":"x","court":2}}'),
    { q: '', facets: {}, selectedKey: null })
  assert.equal(nextSelectionIndex(0, 1, 3), 1)
  assert.equal(nextSelectionIndex(2, 1, 3), 2)
  assert.equal(nextSelectionIndex(0, -1, 3), 0)
  assert.equal(nextSelectionIndex(-1, 1, 3), 0)
  assert.equal(nextSelectionIndex(0, 1, 0), -1)
})
