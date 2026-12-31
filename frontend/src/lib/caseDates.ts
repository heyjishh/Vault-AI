/** Pure IST date helpers for case management. Dates are stored as
 *  UTC instants and entered/shown in Asia/Kolkata (fixed +05:30,
 *  no DST). Kept dependency-free so `node --test` can cover the
 *  day-boundary math (caseDates.test.ts). */

/** UTC instant → Asia/Kolkata with weekday, e.g. "Mon, 5 Jan 2027, 10:30 am". */
export function fmtIst(iso: string): string {
  return new Date(iso).toLocaleString('en-IN', {
    timeZone: 'Asia/Kolkata',
    weekday: 'short', day: 'numeric', month: 'short', year: 'numeric',
    hour: 'numeric', minute: '2-digit',
  })
}

const IST_SHIFT_MS = 5.5 * 3_600_000

/** UTC instant → its Asia/Kolkata calendar day, "YYYY-MM-DD". */
export function istDayKey(iso: string): string {
  return new Date(new Date(iso).getTime() + IST_SHIFT_MS).toISOString().slice(0, 10)
}

export function istTodayKey(): string {
  return new Date(Date.now() + IST_SHIFT_MS).toISOString().slice(0, 10)
}

export function addDaysKey(dayKey: string, days: number): string {
  const d = new Date(`${dayKey}T00:00:00Z`)
  d.setUTCDate(d.getUTCDate() + days)
  return d.toISOString().slice(0, 10)
}

/** Start / end of an IST day as UTC instants (calendar range is inclusive). */
export const istDayStartIso = (dayKey: string) => new Date(`${dayKey}T00:00:00+05:30`).toISOString()
export const istDayEndIso = (dayKey: string) =>
  new Date(new Date(`${dayKey}T00:00:00+05:30`).getTime() + 86_400_000 - 1).toISOString()

/** datetime-local / date value read as IST wall time → UTC instant. */
export function istToUtc(local: string): string {
  const v = local.length === 10 ? `${local}T00:00:00` : local.length === 16 ? `${local}:00` : local
  return new Date(`${v}+05:30`).toISOString()
}

/** UTC instant → IST wall time for a datetime-local (or date) input. */
export function utcToIstInput(iso: string, dateOnly = false): string {
  const p = Object.fromEntries(
    new Intl.DateTimeFormat('en-CA', {
      timeZone: 'Asia/Kolkata', year: 'numeric', month: '2-digit', day: '2-digit',
      hour: '2-digit', minute: '2-digit', second: '2-digit', hourCycle: 'h23',
    }).formatToParts(new Date(iso)).map((x) => [x.type, x.value]),
  )
  const date = `${p.year}-${p.month}-${p.day}`
  // Preserve non-zero seconds: dropping them would silently move
  // a hearing when its edit form is saved untouched.
  return dateOnly ? date : `${date}T${p.hour}:${p.minute}${p.second === '00' ? '' : `:${p.second}`}`
}

/** Plain due-day label for a reminder, from IST day keys. */
export function dueDayLabel(dayKey: string, todayKey: string): string {
  const days = Math.round(
    (Date.parse(`${dayKey}T00:00:00Z`) - Date.parse(`${todayKey}T00:00:00Z`)) / 86_400_000,
  )
  if (days < 0) return 'Overdue'
  if (days === 0) return 'Today'
  if (days === 1) return 'Tomorrow'
  return `In ${days} days`
}
