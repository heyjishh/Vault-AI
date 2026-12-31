/** Confirming a hearing proposal (Phase 4). The outcome belongs
 *  to the past hearing / the proposal display only — a future
 *  hearing carrying an outcome is treated as already held by the
 *  practice list, calendar, workload and reminders, so the
 *  confirmed hearing would vanish from "next hearing". */
import type { HearingProposal } from '../api/types'

export function proposalConfirmBody(p: HearingProposal) {
  return {
    hearing_at: p.next_date ?? undefined,
    outcome: null,
    order_document_id: p.source_document_id,
  }
}

/** Edit-prefill outcome: blank, same rule as confirm. */
export function proposalEditOutcome(): string {
  return ''
}
