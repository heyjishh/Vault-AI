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
