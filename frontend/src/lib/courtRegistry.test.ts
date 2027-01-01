/** Court registry cascade helpers (Phase A): searchable-dropdown
 *  filtering and the selection summary shown under the selector. */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { filterOptions, selectionSummary } from './courtRegistry.ts'

const courts = [
  { code: 'HC-DELHI', label: 'High Court of Delhi' },
  { code: 'HC-BOMBAY', label: 'Bombay High Court' },
  { code: 'NCLT', label: 'National Company Law Tribunal' },
]

test('filterOptions: case-insensitive match on label and code', () => {
  assert.deepEqual(filterOptions(courts, 'delhi').map((c) => c.code), ['HC-DELHI'])
  assert.deepEqual(filterOptions(courts, 'hc-').map((c) => c.code), ['HC-DELHI', 'HC-BOMBAY'])
  assert.equal(filterOptions(courts, '').length, 3)
  assert.equal(filterOptions(courts, '  ').length, 3)
  assert.deepEqual(filterOptions(courts, 'zzz'), [])
})

test('selectionSummary: only the steps chosen so far, in cascade order', () => {
  assert.equal(selectionSummary({}), '')
  assert.equal(
    selectionSummary({ family: 'High Court', court: 'Bombay High Court' }),
    'High Court → Bombay High Court',
  )
  assert.equal(
    selectionSummary({
      family: 'Tribunal', court: 'National Company Law Tribunal',
      bench: 'Mumbai', caseType: 'CP — Company Petition',
    }),
    'Tribunal → National Company Law Tribunal → Mumbai → CP — Company Petition',
  )
})

import { cascadeNext, matterFieldsFromSelection } from './courtRegistry.ts'

test('cascadeNext: changing a level clears everything below it', () => {
  const sel = { family: 'high_court', court: 'HC-DELHI', bench: 'MAIN', caseType: 'WP' }
  assert.deepEqual(cascadeNext(sel, 'family', 'tribunal'),
    { family: 'tribunal', court: '', bench: '', caseType: '' })
  assert.deepEqual(cascadeNext(sel, 'court', 'HC-BOMBAY'),
    { family: 'high_court', court: 'HC-BOMBAY', bench: '', caseType: '' })
  assert.deepEqual(cascadeNext(sel, 'bench', 'NAGPUR'),
    { ...sel, bench: 'NAGPUR', caseType: '' })
  assert.deepEqual(cascadeNext(sel, 'caseType', 'CS'),
    { ...sel, caseType: 'CS' })
})

test('matterFieldsFromSelection: names auto-fill matter fields, blanks stay blank', () => {
  assert.deepEqual(
    matterFieldsFromSelection({
      court: 'High Court of Delhi', bench: 'Main Bench', caseType: 'W.P.(C) — Writ Petition',
    }),
    { court: 'High Court of Delhi', bench: 'Main Bench', case_type: 'W.P.(C) — Writ Petition' },
  )
  assert.deepEqual(matterFieldsFromSelection({ court: 'Supreme Court of India' }),
    { court: 'Supreme Court of India', bench: '', case_type: '' })
  assert.deepEqual(matterFieldsFromSelection({}),
    { court: '', bench: '', case_type: '' })
})

import { matchRegistryOption } from './courtRegistry.ts'

test('matchRegistryOption: exact, code, word-order and case-type label forms', () => {
  const courts = [
    { code: 'HC-DELHI', label: 'High Court of Delhi' },
    { code: 'NCLT', label: 'National Company Law Tribunal' },
  ]
  assert.equal(matchRegistryOption(courts, 'High Court of Delhi')?.code, 'HC-DELHI')
  assert.equal(matchRegistryOption(courts, 'Delhi High Court')?.code, 'HC-DELHI')
  assert.equal(matchRegistryOption(courts, 'nclt')?.code, 'NCLT')
  assert.equal(matchRegistryOption(courts, 'Court 12'), undefined)
  assert.equal(matchRegistryOption(courts, ''), undefined)
  const types = [{ code: 'WPC', label: 'W.P.(C) — Writ Petition (Civil)' }]
  assert.equal(matchRegistryOption(types, 'W.P.(C) — Writ Petition (Civil)')?.code, 'WPC')
  assert.equal(matchRegistryOption(types, 'W.P.(C)')?.code, 'WPC')
  assert.equal(matchRegistryOption(types, 'Writ Petition (Civil)')?.code, 'WPC')
})
