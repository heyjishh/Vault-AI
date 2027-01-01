import { test } from 'node:test'
import assert from 'node:assert/strict'
import { caseLabel, courtCaseSearchParams } from './courtCases.ts'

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
