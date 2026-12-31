/** Client update draft (Phase 4 Task 17): plain text built
 *  from a hearing outcome for the advocate to copy and send
 *  themselves (WhatsApp/email). No client login, nothing is
 *  sent by the app, and no fee/internal data goes in. */

export interface ClientUpdateMatter {
  title: string
  client?: string | null
  case_number?: string | null
  cnr?: string | null
  court?: string | null
  stage?: string | null
}

export interface ClientUpdateHearing {
  hearing_at: string
  outcome?: string | null
  next_date?: string | null
  purpose?: string | null
  court?: string | null
}

const istDate = (iso: string) =>
  new Date(iso).toLocaleDateString('en-IN', {
    timeZone: 'Asia/Kolkata', weekday: 'long',
    day: 'numeric', month: 'short', year: 'numeric',
  })

export function clientUpdateDraft(
  matter: ClientUpdateMatter,
  hearing: ClientUpdateHearing,
): string {
  const refs = [
    matter.case_number && `Case No. ${matter.case_number}`,
    matter.cnr && `CNR ${matter.cnr}`,
  ].filter(Boolean).join(', ')
  const court = hearing.court || matter.court
  const lines = [
    `Dear ${matter.client?.trim() || 'Client'},`,
    '',
    `Update in your case ${matter.title}${refs ? ` (${refs})` : ''}` +
      `${court ? ` before the ${court}` : ''}:`,
    '',
    `The matter was listed on ${istDate(hearing.hearing_at)}` +
      `${hearing.purpose?.trim() ? ` for ${hearing.purpose.trim()}` : ''}.`,
  ]
  if (hearing.outcome?.trim()) lines.push(hearing.outcome.trim())
  if (matter.stage?.trim()) lines.push(`Current stage: ${matter.stage.trim()}.`)
  if (hearing.next_date) {
    lines.push(`Next hearing: ${istDate(hearing.next_date)}.`)
  }
  lines.push('', 'Please contact us if you have any questions.', '', 'Regards')
  return lines.join('\n')
}
