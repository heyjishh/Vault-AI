import { test } from 'node:test'
import assert from 'node:assert/strict'
import { proposalConfirmBody, proposalEditOutcome } from './proposal.ts'

test('confirming a proposal creates a future hearing with no outcome', () => {
  // Outcome belongs to the past hearing/proposal only: a future
  // hearing carrying it is treated as already held everywhere
  // (next-hearing list, calendar, reminders).
  const body = proposalConfirmBody({
    outcome: 'Adjourned for arguments',
    next_date: '2027-03-12T05:00:00Z',
    confidence: 0.95,
    source_document_id: 'doc-1',
    source_title: 'order.pdf',
    method: 'deterministic',
  })
  assert.equal(body.hearing_at, '2027-03-12T05:00:00Z')
  assert.equal(body.outcome, null)
  assert.equal(body.order_document_id, 'doc-1')
  assert.equal(proposalEditOutcome(), '')
})
