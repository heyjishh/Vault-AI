/** Client update draft (Phase 4 Task 17): plain text the
 *  advocate copies and sends themselves — no client login. */
import { test } from 'node:test'
import assert from 'node:assert/strict'
import { clientUpdateDraft } from './clientUpdate.ts'

const matter = {
  title: 'Rao v State', client: 'Rao', case_number: 'CS/123/2027',
  cnr: 'DLHC010012342027', court: 'Delhi High Court', stage: 'Arguments',
}

test('draft carries outcome, next date IST, case refs; no fee/internal data', () => {
  const text = clientUpdateDraft(matter, {
    hearing_at: '2027-06-03T04:30:00Z', // Thu 3 Jun 2027, 10:00 IST
    outcome: 'Arguments heard in part; adjourned.',
    next_date: '2027-06-10T04:30:00Z',
    purpose: 'Arguments', court: null,
  })
  assert.match(text, /Dear Rao,/)
  assert.match(text, /Rao v State/)
  assert.match(text, /CS\/123\/2027/)
  assert.match(text, /DLHC010012342027/)
  assert.match(text, /Delhi High Court/)
  assert.match(text, /3 Jun 2027/)
  assert.match(text, /Arguments heard in part/)
  assert.match(text, /Next hearing: .*10 Jun 2027/)
  assert.doesNotMatch(text, /₹|paise|fee/i)
})

test('draft without outcome/next date/client still reads plainly', () => {
  const text = clientUpdateDraft(
    { ...matter, client: '', case_number: null, cnr: null },
    { hearing_at: '2027-06-03T04:30:00Z', outcome: null, next_date: null, purpose: '', court: null },
  )
  assert.match(text, /Dear Client,/)
  assert.doesNotMatch(text, /Next hearing/)
  assert.doesNotMatch(text, /null|undefined/)
})
