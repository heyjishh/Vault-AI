/** CNR v1 (Phase 4 Task 16, per the CNR source spike): shape
 *  validation + official-portal deep-link + SMS text only.
 *  Nothing here calls eCourts — the human opens the portal and
 *  solves the captcha there. A valid shape never claims the
 *  case exists. District/High Court cases only (not Supreme
 *  Court or tribunals). */

export type CnrCourtLevel = 'district' | 'high_court'

/** Strip spaces/hyphens, uppercase, shape-check
 *  (4 letters + 12 digits); null when the shape is wrong. */
export function normaliseCnr(raw: string): string | null {
  const cnr = raw.replace(/[\s-]/g, '').toUpperCase()
  return /^[A-Z]{4}[0-9]{12}$/.test(cnr) ? cnr : null
}

/** Official eCourts portal for the court level. The portals do
 *  not accept a prefilled CNR via URL — copy the CNR, paste it
 *  into "Search by CNR number" there. */
export function ecourtsUrl(level?: string | null): string {
  return level === 'high_court'
    ? 'https://hcservices.ecourts.gov.in/'
    : 'https://services.ecourts.gov.in/'
}

/** Official SMS channel, shown as reference text only. */
export const smsText = (cnr: string) => `ECOURTS ${cnr}`
export const ECOURTS_SMS_NUMBER = '9766899899'
