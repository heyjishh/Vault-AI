import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  fallbackStatusLabel, lookupReady, mergePrefill, parseCaseNumberInput,
  receiptLines,
} from './courtPrefill.ts'

const prefill = {
  canonical_key: 'NCLT:-:CP:123:2024',
  title: 'Alpha Ltd vs Beta',
  family: 'tribunal',
  court_code: 'NCLT', court_label: 'National Company Law Tribunal',
  bench_code: null, bench_label: null,
  case_type: 'CP', case_number: 'CP 123/2024', cnr: null,
  status: 'Pending', filing_date: '2024-02-01',
  next_hearing_date: '2027-01-15', last_order_date: '2024-06-01',
  petitioners: ['Alpha Ltd'], respondents: ['Beta'],
  advocates: ['Meera Shah'], judges: [],
  orders_count: 2, provenance_label: 'Corpus records', stub: false,
  field_sources: [
    { field: 'status', label: 'Status', value: 'Pending', source: 'Corpus records', missing: false },
    { field: 'cnr', label: 'CNR', value: null, source: null, missing: true },
  ],
}

test('mergePrefill fills only empty fields, reports applied/skipped', () => {
  const cur = { title: 'My title', case_number: '', cnr: '', stage: '', filing_date: '' }
  const { fields, applied, skipped } = mergePrefill(cur, prefill)
  assert.equal(fields.title, 'My title')
  assert.equal(fields.case_number, 'CP 123/2024')
  assert.equal(fields.stage, 'Pending')
  assert.equal(fields.filing_date, '2024-02-01')
  assert.ok(applied.includes('Case number'))
  assert.ok(skipped.includes('Case title'))
})

test('parseCaseNumberInput + lookupReady (cascade + number/CNR)', () => {
  assert.deepEqual(parseCaseNumberInput('CP 123/2024'), { number: '123', year: 2024 })
  assert.deepEqual(parseCaseNumberInput('123/2024'), { number: '123', year: 2024 })
  assert.deepEqual(parseCaseNumberInput('123'), { number: '123', year: undefined })
  assert.deepEqual(parseCaseNumberInput(''), { number: '', year: undefined })
  const cascade = { family: 'tribunal', court: 'NCLT', bench: '', caseType: 'CP' }
  assert.equal(lookupReady(cascade, '123/2024', ''), true)
  assert.equal(lookupReady(cascade, '123', ''), false)
  assert.equal(lookupReady({ ...cascade, caseType: '' }, '123/2024', ''), false)
  assert.equal(lookupReady({ family: '', court: '', bench: '', caseType: '' },
    '', 'DLHC010012342024'), true)
  assert.equal(lookupReady(cascade, '', 'short'), false)
})

test('fallback + receipt labels are plain', () => {
  assert.equal(fallbackStatusLabel('found'), 'Found')
  assert.equal(fallbackStatusLabel('missing'), 'Not found')
  assert.equal(fallbackStatusLabel('action'), 'Your move')
  const lines = receiptLines({
    status: 'created', stub: true, sync_watch: true,
    imported: ['parties (2)'], skipped: ['CNR (not on record)'],
    needs_confirm: ['next hearing 2027-01-15'],
  })
  assert.ok(lines[0].includes('tracked stub'))
  assert.ok(lines.some((l) => l.startsWith('Imported:')))
  assert.ok(lines.some((l) => l.startsWith('Needs your confirm:')))
  assert.ok(lines.some((l) => l.includes('Sync watch on')))
})
