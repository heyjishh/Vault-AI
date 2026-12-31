/** IST day-boundary tests: `node --test src/lib/caseDates.test.ts`
 *  (Node's type stripping runs the .ts directly; no test harness
 *  dependency). An off-by-one day here is a wrong hearing date. */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import {
  addDaysKey, dueDayLabel, istDayEndIso, istDayKey, istDayStartIso, istToUtc, utcToIstInput,
} from './caseDates.ts'

test('istToUtc reads wall time as IST', () => {
  assert.equal(istToUtc('2027-06-03T10:30'), '2027-06-03T05:00:00.000Z')
  assert.equal(istToUtc('2027-06-03'), '2027-06-02T18:30:00.000Z')
  assert.equal(istToUtc('2027-01-01T00:00'), '2026-12-31T18:30:00.000Z')
})

test('utcToIstInput round-trips istToUtc', () => {
  for (const local of ['2027-06-03T10:30', '2027-01-01T00:00', '2026-12-31T23:59', '2027-02-28T00:01']) {
    assert.equal(utcToIstInput(istToUtc(local)), local, local)
  }
  assert.equal(utcToIstInput('2027-06-02T18:30:00.000Z', true), '2027-06-03')
  // Non-zero seconds survive the edit-form round trip.
  assert.equal(utcToIstInput('2027-06-03T05:00:30.000Z'), '2027-06-03T10:30:30')
  assert.equal(istToUtc('2027-06-03T10:30:30'), '2027-06-03T05:00:30.000Z')
})

test('istDayKey flips at IST midnight, not UTC midnight', () => {
  // 18:29 UTC = 23:59 IST same day; 18:30 UTC = 00:00 IST next day.
  assert.equal(istDayKey('2027-06-03T18:29:00.000Z'), '2027-06-03')
  assert.equal(istDayKey('2027-06-03T18:30:00.000Z'), '2027-06-04')
  assert.equal(istDayKey('2027-06-03T00:00:00.000Z'), '2027-06-03')
})

test('ist day start/end bracket the IST day inclusively', () => {
  assert.equal(istDayStartIso('2027-06-03'), '2027-06-02T18:30:00.000Z')
  assert.equal(istDayEndIso('2027-06-03'), '2027-06-03T18:29:59.999Z')
  assert.equal(istDayKey(istDayStartIso('2027-06-03')), '2027-06-03')
  assert.equal(istDayKey(istDayEndIso('2027-06-03')), '2027-06-03')
})

test('addDaysKey crosses month, leap day and year', () => {
  assert.equal(addDaysKey('2027-01-31', 1), '2027-02-01')
  assert.equal(addDaysKey('2028-02-28', 1), '2028-02-29')
  assert.equal(addDaysKey('2026-12-31', 1), '2027-01-01')
  assert.equal(addDaysKey('2027-03-01', -1), '2027-02-28')
  assert.equal(addDaysKey('2027-06-03', 7), '2027-06-10')
})

test('dueDayLabel names catch-up and overdue days plainly', () => {
  const today = '2027-01-15'
  assert.equal(dueDayLabel('2027-01-12', today), 'Overdue')
  assert.equal(dueDayLabel('2027-01-15', today), 'Today')
  assert.equal(dueDayLabel('2027-01-16', today), 'Tomorrow')
  assert.equal(dueDayLabel('2027-01-18', today), 'In 3 days')
  assert.equal(dueDayLabel('2027-01-22', today), 'In 7 days')
})
